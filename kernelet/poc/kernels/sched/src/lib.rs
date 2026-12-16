// SPDX-License-Identifier: MPL-2.0

//! The sched kernel: a kernel proper with **its own task scheduler**.
//!
//! This kernel uses OSTD's scheduler-injection interface. The preemption
//! scenario also samples carrier time through vOSTD's diagnostic API.

//! # The policy
//!
//! Strict priority, round-robin within a priority level with a 5 ms slice,
//! per-vCPU run queues, and wake-ups that go to the waker's vCPU unless the task
//! is pinned. Priority and pinning are carried in the task's data, which is
//! exactly what [`ostd::task::TaskOptions::data`] is for. Linux's fair class
//! would never produce this order.
//!
//! # The scenarios
//!
//! One image serves all of them; which one runs comes from the sandbox's command
//! line (`ostd::boot::boot_info().kernel_cmdline`), as a scenario would come from
//! a kernel command line on a machine.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use align_ext::AlignExt;
use ostd::{
    arch::{
        cpu::context::{FpuContext, UserContext},
        read_tsc,
    },
    boot::{boot_info, smp::register_ap_entry},
    cpu::{num_cpus, CpuId, PinCurrentCpu},
    irq::DisabledLocalIrqGuard,
    mm::{
        CachePolicy, FrameAllocOptions, PageFlags, PageProperty, Vaddr, VmIo, VmSpace, PAGE_SIZE,
    },
    power::{poweroff, ExitCode},
    prelude::*,
    sync::{SpinLock, WaitQueue, Waiter},
    task::{
        disable_preempt,
        scheduler::{
            enable_preemption_on_cpu, info::CommonSchedInfo, inject_scheduler, EnqueueFlags,
            LocalRunQueue, Scheduler, UpdateFlags,
        },
        Task, TaskOptions,
    },
    timer::{Jiffies, TIMER_FREQ},
    user::{ReturnReason, UserContextApi, UserMode, UserModeHooks},
    util::id_set::Id,
};

// ---------------------------------------------------------------------------
// The policy's constants
// ---------------------------------------------------------------------------

/// How many priority levels: 0 is the most urgent.
const NR_LEVELS: usize = 3;
/// The round-robin slice inside a level, in ticks (and a tick is 1 ms).
const SLICE_TICKS: u32 = 5;

const MAP_ADDR: Vaddr = 0x0040_0000;
const ENTRY_POINT: Vaddr = 0x0040_1000;

/// The kernel's own system-call numbers, which the tenant program uses.
const SYS_YIELD: usize = 3000;
const SYS_FPU_OK: usize = 3001;
const SYS_FPU_BAD: usize = 3002;

// ---------------------------------------------------------------------------
// What a task carries
// ---------------------------------------------------------------------------

/// Per-task data: the scheduler reads the first three fields, the kernel proper
/// the rest. OSTD never looks inside.
struct TaskInfo {
    id: u32,
    prio: u8,
    pinned: Option<u32>,
    /// When this task should stop, in milliseconds since the sandbox started. A
    /// scenario staggers these so that every priority level gets a turn: strict
    /// priority means a level only runs when nothing above it is runnable.
    deadline_ms: u64,
    /// The user-mode side of a tenant thread, if it has one.
    user: Option<UserSide>,
}

struct UserSide {
    vm_space: Arc<VmSpace>,
    /// What goes in `rdi` on the first entry to user mode.
    role: u64,
    /// Saved on each return from `UserMode::execute`.
    fpu: SpinLock<FpuContext>,
}

impl UserModeHooks for UserSide {
    fn pre_user_run(&self, guard: &DisabledLocalIrqGuard) {
        // The entry check can switch tasks before this hook runs.
        self.vm_space.activate(guard);
        self.fpu.disable_irq().lock().load();
    }

    fn has_kernel_event(&self) -> bool {
        // Return to the test kernel to save the registers and check the
        // deadline even when a CPU-bound tenant makes no system calls.
        true
    }
}

fn info_of(task: &Task) -> Option<&TaskInfo> {
    task.data().downcast_ref::<TaskInfo>()
}

fn prio_of(task: &Task) -> u8 {
    info_of(task)
        .map(|i| i.prio)
        .unwrap_or((NR_LEVELS - 1) as u8)
}

fn id_of(task: &Task) -> u32 {
    info_of(task).map(|i| i.id).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// The trace
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Switch {
    seq: u32,
    vcpu: u8,
    prev: u32,
    next: u32,
    prio: u8,
    reason: u8,
    ms: u64,
    tsc: u64,
    /// This virtual CPU's own tick count. The slice is five *ticks*, and a virtual
    /// CPU the host has descheduled receives none, so a slice that is five ticks
    /// long can be seven milliseconds of wall clock. Checking it in ticks is
    /// checking the policy; checking it in milliseconds would be measuring the
    /// host's scheduling of the carrier.
    ticks: u64,
}

enum TraceEntry {
    Switch(Switch),
    UrgentWake {
        seq: u32,
        task: u32,
        vcpu: u32,
        ticks: u64,
    },
}

const TRACE_CAP: usize = 16384;
static TRACE: SpinLock<Vec<TraceEntry>> = SpinLock::new(Vec::new());
static TRACE_SEQ: AtomicU32 = AtomicU32::new(0);
static TRACE_LOST: AtomicU32 = AtomicU32::new(0);

fn reason_name(r: u8) -> &'static str {
    match r {
        0 => "tick",
        1 => "wait",
        2 => "yield",
        3 => "exit",
        _ => "pick",
    }
}

fn trace_push(entry: TraceEntry) {
    // With interrupts masked: the upcall's tick handler reaches the scheduler,
    // and the scheduler reaches this.
    let mut t = TRACE.disable_irq().lock();
    if t.len() < TRACE_CAP {
        t.push(entry);
    } else {
        TRACE_LOST.fetch_add(1, Ordering::Relaxed);
    }
}

fn trace_dump() {
    let t = TRACE.disable_irq().lock();
    println!(
        "SCHED-TRACE begin {} entries, {} lost, wake_ticks=1",
        t.len(),
        TRACE_LOST.load(Ordering::Relaxed)
    );
    for entry in t.iter() {
        let s = match entry {
            TraceEntry::Switch(s) => s,
            TraceEntry::UrgentWake {
                seq,
                task,
                vcpu,
                ticks,
            } => {
                println!("SCHED: wake {} t{} v{} k{}", seq, task, vcpu, ticks);
                continue;
            }
        };
        println!(
            "SCHED: sw {} v{} {}->{} p{} r{} @{} c{} k{}",
            s.seq,
            s.vcpu,
            s.prev,
            s.next,
            s.prio,
            reason_name(s.reason),
            s.ms,
            s.tsc,
            s.ticks
        );
    }
    println!("SCHED-TRACE end");
}

/// Events the scheduler cannot see but the reference model needs: when a task
/// went to sleep and when one was woken, and by whom.
fn event(kind: &str, id: u32, vcpu: u32) {
    println!("SCHED-EV {} t{} v{} @{}", kind, id, vcpu, now_ms());
}

fn now_ms() -> u64 {
    Jiffies::elapsed().as_u64() * 1000 / TIMER_FREQ
}

// ---------------------------------------------------------------------------
// The scheduler
// ---------------------------------------------------------------------------

struct PrioScheduler {
    rq: Vec<SpinLock<PrioRunQueue>>,
    test_preempt: bool,
}

struct PrioRunQueue {
    vcpu: u32,
    levels: [Vec<Arc<Task>>; NR_LEVELS],
    current: Option<Arc<Task>>,
    /// Ticks left in the current task's slice.
    slice_left: u32,
    /// Why `update_current` last said yes, for the trace.
    reason: u8,
    /// How many ticks this virtual CPU has taken.
    ticks: u64,
    /// The task `dequeue_current` last took out, for the trace: a sleeping or
    /// exiting task is gone from `current` by the time the next one is picked, and
    /// the reference model has to be able to see which one it was.
    dequeued: u32,
}

impl PrioRunQueue {
    fn new(vcpu: u32) -> Self {
        Self {
            vcpu,
            levels: [Vec::new(), Vec::new(), Vec::new()],
            current: None,
            slice_left: SLICE_TICKS,
            reason: 4,
            ticks: 0,
            dequeued: 0,
        }
    }

    /// The most urgent level with a runnable task, if any.
    fn best_level(&self) -> Option<usize> {
        (0..NR_LEVELS).find(|&l| !self.levels[l].is_empty())
    }
}

impl PrioScheduler {
    fn new(nr_cpus: usize) -> Self {
        let mut rq = Vec::new();
        for i in 0..nr_cpus {
            rq.push(SpinLock::new(PrioRunQueue::new(i as u32)));
        }
        Self {
            rq,
            test_preempt: mode() == "preempt",
        }
    }
}

impl Scheduler<Task> for PrioScheduler {
    fn enqueue(&self, runnable: Arc<Task>, flags: EnqueueFlags) -> Option<CpuId> {
        let prio = prio_of(&runnable) as usize;
        let prio = prio.min(NR_LEVELS - 1);

        // Where should it go? Pinned tasks have no choice; a wake-up follows the
        // waker, and so does a spawn, which keeps a producer and its consumer on
        // one virtual CPU unless the kernel says otherwise.
        let wanted = match info_of(&runnable).and_then(|i| i.pinned) {
            Some(v) => CpuId::new(v.min(num_cpus() as u32 - 1)),
            None => CpuId::current_racy(),
        };

        // OSTD's rule: a task may be in at most one runqueue. `set_if_is_none`
        // is the claim; if someone else already holds it, follow them.
        let (still_queued, target) = match runnable.cpu().set_if_is_none(wanted) {
            Ok(()) => (false, wanted),
            Err(other) => {
                debug_assert!(flags != EnqueueFlags::Spawn);
                (true, other)
            }
        };

        let mut rq = self.rq[target.as_usize()].disable_irq().lock();
        if still_queued && runnable.cpu().set_if_is_none(target).is_err() {
            return None;
        }

        // Does it deserve the processor it landed on?
        //
        // Only if something less urgent is running there. An *idle* virtual CPU
        // needs no preemption — it picks the task up itself — but a remote idle
        // one has to be woken, and that is what returning its id does. Saying yes
        // for the local idle case would be wrong in a way that is easy to miss:
        // the bootstrap context has no current task either, so the first
        // `Task::run` of `main` would switch away and the rest of `main` would
        // never run.
        let preempt = match rq.current.as_ref() {
            None => target != CpuId::current_racy(),
            Some(cur) => (prio as u8) < prio_of(cur),
        };
        if preempt && flags == EnqueueFlags::Wake {
            // The target queue lock orders this sample with its ticks and task picks.
            trace_push(TraceEntry::UrgentWake {
                seq: TRACE_SEQ.fetch_add(1, Ordering::Relaxed),
                task: id_of(&runnable),
                vcpu: rq.vcpu,
                ticks: rq.ticks,
            });
        }
        rq.levels[prio].push(runnable);
        drop(rq);

        if preempt {
            Some(target)
        } else {
            None
        }
    }

    fn local_rq_with(&self, f: &mut dyn FnMut(&dyn LocalRunQueue<Task>)) {
        let preempt_guard = disable_preempt();
        let rq = self.rq[preempt_guard.current_cpu().as_usize()]
            .disable_irq()
            .lock();
        f(&*rq);
    }

    fn mut_local_rq_with(&self, f: &mut dyn FnMut(&mut dyn LocalRunQueue<Task>)) {
        let preempt_guard = disable_preempt();
        let cpu = preempt_guard.current_cpu().as_usize();
        let test_pick = self.test_preempt && ostd::irq::InterruptLevel::current().is_task_context();
        if !test_pick {
            f(&mut *self.rq[cpu].disable_irq().lock());
            return;
        }

        // The test controls when IRQs are restored around the real queue lock.
        let irq = ostd::irq::disable_local();
        scheduling_tests::before_pick(cpu);
        let mut rq = self.rq[cpu].disable_irq().lock();
        f(&mut *rq);
        if cpu == 1 && rq.current.is_none() {
            drop(rq);
            scheduling_tests::after_empty_pick(irq);
        }
    }
}

impl LocalRunQueue<Task> for PrioRunQueue {
    fn current(&self) -> Option<&Arc<Task>> {
        self.current.as_ref()
    }

    fn update_current(&mut self, flags: UpdateFlags) -> bool {
        match flags {
            UpdateFlags::Tick => {
                self.reason = 0;
                self.ticks += 1;
                let Some(cur) = self.current.as_ref() else {
                    return self.best_level().is_some();
                };
                let cur_prio = prio_of(cur) as usize;

                // Strict priority: anything more urgent takes the processor now.
                if let Some(best) = self.best_level() {
                    if best < cur_prio {
                        return true;
                    }
                }

                // Round robin inside the level, on a 5 ms slice.
                if self.slice_left > 0 {
                    self.slice_left -= 1;
                }
                self.slice_left == 0 && !self.levels[cur_prio].is_empty()
            }
            UpdateFlags::Wait => {
                self.reason = 1;
                self.best_level().is_some()
            }
            UpdateFlags::Yield => {
                self.reason = 2;
                self.best_level().is_some()
            }
            UpdateFlags::Exit => {
                self.reason = 3;
                self.best_level().is_some()
            }
        }
    }

    fn try_pick_next(&mut self) -> Option<&Arc<Task>> {
        let level = self.best_level()?;
        // A delayed KICK can refer to the task we already picked.
        // An explicit yield goes through `pick_next` directly.
        if let Some(current) = &self.current {
            let priority = prio_of(current) as usize;
            if level > priority || (level == priority && self.slice_left != 0) {
                return None;
            }
        }
        Some(self.take_next(level))
    }

    fn pick_next(&mut self) -> &Arc<Task> {
        self.take_next(self.best_level().unwrap())
    }

    fn dequeue_current(&mut self) -> Option<Arc<Task>> {
        let out = self.current.take().inspect(|task| task.cpu().set_to_none());
        if let Some(t) = out.as_ref() {
            self.dequeued = id_of(t);
        }
        out
    }
}

impl PrioRunQueue {
    fn take_next(&mut self, level: usize) -> &Arc<Task> {
        let next = self.levels[level].remove(0);
        let next_id = id_of(&next);
        let prev_id = self
            .current
            .as_ref()
            .map(|t| id_of(t))
            .unwrap_or(self.dequeued);
        self.dequeued = 0;

        if let Some(prev) = self.current.replace(next) {
            // Still runnable, so back it goes — at the *tail* of its level, which
            // is what makes the level round robin.
            let p = (prio_of(&prev) as usize).min(NR_LEVELS - 1);
            self.levels[p].push(prev);
        }
        self.slice_left = SLICE_TICKS;

        trace_push(TraceEntry::Switch(Switch {
            seq: TRACE_SEQ.fetch_add(1, Ordering::Relaxed),
            vcpu: self.vcpu as u8,
            prev: prev_id,
            next: next_id,
            prio: level as u8,
            reason: self.reason,
            ms: now_ms(),
            tsc: read_tsc(),
            ticks: self.ticks,
        }));
        self.reason = 4;

        self.current.as_ref().unwrap()
    }
}

// ---------------------------------------------------------------------------
// The command line
// ---------------------------------------------------------------------------

fn arg(key: &str) -> Option<&'static str> {
    let line: &'static str = &boot_info().kernel_cmdline;
    for token in line.split_whitespace() {
        if let Some(rest) = token.strip_prefix(key) {
            if let Some(value) = rest.strip_prefix('=') {
                return Some(value);
            }
        }
    }
    None
}

fn arg_u64(key: &str, default: u64) -> u64 {
    arg(key)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn mode() -> &'static str {
    arg("mode").unwrap_or("policy")
}

// ---------------------------------------------------------------------------
// Shared run state
// ---------------------------------------------------------------------------

static DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU32 = AtomicU32::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

fn past_deadline() -> bool {
    STOP.load(Ordering::Relaxed) || now_ms() >= DEADLINE_MS.load(Ordering::Relaxed)
}

/// Burns roughly `us` microseconds of kernelet time without ever giving the
/// processor up voluntarily.
fn burn_us(us: u64) {
    let khz_guess = 1_000_000u64; // one iteration ~ 1 ns on any modern machine
    let end = read_tsc() + us * (khz_guess / 1000) * 3;
    while read_tsc() < end {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

#[ostd::main]
pub fn main() {
    inject_scheduler(Box::leak(Box::new(PrioScheduler::new(num_cpus()))) as &dyn Scheduler<Task>);
    TRACE.disable_irq().lock().reserve(TRACE_CAP);

    let m = mode();
    let dur = arg_u64("dur", 3000);
    DEADLINE_MS.store(now_ms() + dur, Ordering::Relaxed);
    println!(
        "SCHED-CONF mode={} dur={} vcpus={} levels={} slice_ticks={}",
        m,
        dur,
        num_cpus(),
        NR_LEVELS,
        SLICE_TICKS
    );

    // The other virtual CPUs. Registering the entry point is what starts them,
    // and it must happen after the scheduler is injected.
    register_ap_entry(ap_main);

    match m {
        "policy" => scenario_policy(),
        "preempt" => scenario_preempt(),
        "fair" => scenario_fair(arg_u64("tasks", 1) as usize, arg_u64("over", 0) != 0),
        "perf" => scenario_perf(),
        "fpu" => scenario_fpu(),
        other => {
            println!("SCHED: unknown mode {}", other);
            poweroff(ExitCode::Failure);
        }
    }

    enable_preemption_on_cpu();
}

fn ap_main() {
    enable_preemption_on_cpu();
}

// ---------------------------------------------------------------------------
// Building tasks
// ---------------------------------------------------------------------------

fn kernel_task<F>(id: u32, prio: u8, pinned: Option<u32>, func: F) -> Arc<Task>
where
    F: FnOnce() + Send + 'static,
{
    println!(
        "SCHED-TASK t{} prio={} pin={} kind=kernel",
        id,
        prio,
        pinned.map(|v| v as i64).unwrap_or(-1)
    );
    LIVE.fetch_add(1, Ordering::Relaxed);
    Arc::new(
        TaskOptions::new(move || {
            func();
            LIVE.fetch_sub(1, Ordering::Release);
        })
        .data(TaskInfo {
            id,
            prio,
            pinned,
            deadline_ms: u64::MAX,
            user: None,
        })
        .build()
        .unwrap(),
    )
}

/// One tenant address space with the program mapped into it, plus one page of
/// zeroed data the program may use.
fn new_vm_space(program: &[u8]) -> Arc<VmSpace> {
    let nbytes = program.len().align_up(PAGE_SIZE);
    let pages = {
        let segment = FrameAllocOptions::new()
            .alloc_segment(nbytes / PAGE_SIZE)
            .unwrap();
        segment.write_bytes(0, program).unwrap();
        segment
    };

    let vm_space = VmSpace::new();
    let preempt_guard = disable_preempt();
    let mut cursor = vm_space
        .cursor_mut(&preempt_guard, &(MAP_ADDR..MAP_ADDR + nbytes))
        .unwrap();
    let prop = PageProperty::new_user(PageFlags::RWX, CachePolicy::Writeback);
    for frame in pages {
        cursor.map(frame.into(), prop);
    }
    drop(cursor);
    drop(preempt_guard);
    Arc::new(vm_space)
}

fn user_task(
    id: u32,
    prio: u8,
    pinned: Option<u32>,
    vm_space: Arc<VmSpace>,
    role: u64,
    deadline_ms: u64,
) -> Arc<Task> {
    println!(
        "SCHED-TASK t{} prio={} pin={} kind=user role={}",
        id,
        prio,
        pinned.map(|v| v as i64).unwrap_or(-1),
        role
    );
    LIVE.fetch_add(1, Ordering::Relaxed);
    Arc::new(
        TaskOptions::new(move || {
            run_user_thread();
            LIVE.fetch_sub(1, Ordering::Release);
        })
        .data(TaskInfo {
            id,
            prio,
            pinned,
            deadline_ms,
            user: Some(UserSide {
                vm_space,
                role,
                fpu: SpinLock::new(FpuContext::new()),
            }),
        })
        .build()
        .unwrap(),
    )
}

/// Saves the tenant's registers before the next scheduling point.
fn run_user_thread() {
    let current = Task::current().unwrap();
    let info = info_of(&current).unwrap();
    let user = info.user.as_ref().unwrap();

    let mut user_mode = {
        let mut ctx = UserContext::default();
        ctx.set_instruction_pointer(ENTRY_POINT);
        ctx.set_rdi(user.role as usize);
        UserMode::new(ctx)
    };

    loop {
        let reason = user_mode.execute(user);
        user.fpu.disable_irq().lock().save();
        let ctx = user_mode.context_mut();
        match reason {
            ReturnReason::UserSyscall => {
                if handle_syscall(info, ctx) {
                    return;
                }
            }
            ReturnReason::UserException => {
                println!("SCHED: t{} unexpected exception, giving up", info.id);
                poweroff(ExitCode::Failure);
            }
            ReturnReason::KernelEvent => {
                if past_deadline() || now_ms() >= info.deadline_ms {
                    return;
                }
            }
        }
    }
}

static FPU_CHECKINS: AtomicU64 = AtomicU64::new(0);
static FPU_FAILED: AtomicBool = AtomicBool::new(false);
static USER_SWITCH_LAST: SpinLock<[(u32, u64); 8]> = SpinLock::new([(0, 0); 8]);
static USER_SWITCH_SAMPLES: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());

/// Returns true if the thread should exit.
fn handle_syscall(info: &TaskInfo, ctx: &mut UserContext) -> bool {
    match ctx.rax() {
        SYS_YIELD => {
            // For the switch measurement (tenant role 2): rsi is this thread's
            // last yield as it timed it in user mode. It is a round trip through
            // the other tenant thread, and a sample, only if the other thread
            // was the last to yield on this virtual CPU, i.e. it ran in between:
            // the same rule as the native measurement's `turn` flag.
            let guard = disable_preempt();
            let v = guard.current_cpu().as_usize();
            {
                let mut last = USER_SWITCH_LAST.disable_irq().lock();
                let (last_id, _) = last[v];
                let sample = ctx.rsi() as u64;
                if info.user.as_ref().is_some_and(|u| u.role == ROLE_PINGPONG)
                    && last_id != 0
                    && last_id != info.id
                    && sample != 0
                {
                    let mut s = USER_SWITCH_SAMPLES.disable_irq().lock();
                    if s.len() < 8192 {
                        s.push(sample);
                    }
                }
                last[v] = (info.id, read_tsc());
            }
            drop(guard);
            ctx.set_rax(0);
            Task::yield_now();
            past_deadline() || now_ms() >= info.deadline_ms
        }
        SYS_FPU_OK => {
            FPU_CHECKINS.fetch_add(1, Ordering::Relaxed);
            ctx.set_rax(0);
            Task::yield_now();
            past_deadline() || now_ms() >= info.deadline_ms
        }
        SYS_FPU_BAD => {
            FPU_FAILED.store(true, Ordering::Relaxed);
            println!("SCHED-FPU t{} FAILED: an xmm register changed", info.id);
            true
        }
        other => {
            println!("SCHED: t{} unimplemented syscall {}", info.id, other);
            poweroff(ExitCode::Failure);
        }
    }
}

// ---------------------------------------------------------------------------
// Scenario 1: the policy is obeyed, and it preempts
// ---------------------------------------------------------------------------

static SLEEPER: WaitQueue = WaitQueue::new();
static SLEEPER_READY: AtomicBool = AtomicBool::new(false);
static SLEEPER_STOP: AtomicBool = AtomicBool::new(false);
static WAKE_STAMP_P: AtomicU64 = AtomicU64::new(0);
static WAKES: AtomicU64 = AtomicU64::new(0);
static WAKE_LATENCY_MAX: AtomicU64 = AtomicU64::new(0);

/// Several kernel tasks and three tenant threads at three priority levels, some
/// CPU-bound, one asleep and being woken from the *other* virtual CPU.
///
/// The level-1 tasks stop half way through, because strict priority means level 2
/// never runs while a level-1 task is runnable; that is the policy, and the trace
/// has to show both halves for the reference model to have anything to check about
/// the lower level.
fn scenario_policy() {
    let program = include_bytes!("../sched");
    let vm = new_vm_space(program);
    let dur = arg_u64("dur", 3000);
    let half = now_ms() + dur / 2;

    println!(
        "SCHED-PHASE half={} end={}",
        half,
        DEADLINE_MS.load(Ordering::Relaxed)
    );

    // Level 0 on vCPU 0: asleep, and urgent the moment it is woken.
    kernel_task(1, 0, Some(0), || loop {
        let woken = SLEEPER.wait_until(|| {
            if SLEEPER_READY.swap(false, Ordering::Acquire) {
                Some(true)
            } else if SLEEPER_STOP.load(Ordering::Acquire) || past_deadline() {
                Some(false)
            } else {
                None
            }
        });
        if !woken {
            break;
        }
        let stamp = WAKE_STAMP_P.load(Ordering::Acquire);
        if stamp != 0 {
            let dt = read_tsc().wrapping_sub(stamp);
            WAKE_LATENCY_MAX.fetch_max(dt, Ordering::Relaxed);
        }
        event("run", 1, u32::from(CpuId::current_racy()));
        burn_us(1000);
    })
    .start();

    // Two equal-priority tenants spin entirely in user mode. Only a tick
    // or an urgent wake can end a slice before the deadline.
    user_task(2, 1, Some(0), vm.clone(), 0, half).start();
    user_task(6, 1, Some(0), vm.clone(), 0, half).start();

    // Level 1 on the other virtual CPU, and the one that wakes the urgent task —
    // from across, so the wake goes through the endovisor's kick.
    kernel_task(3, 1, Some(1), move || {
        let mut next = now_ms() + 30;
        while !past_deadline() && now_ms() < half {
            burn_us(200);
            ostd::task::scheduler::might_preempt();
            if now_ms() >= next {
                next = now_ms() + 30;
                WAKE_STAMP_P.store(read_tsc(), Ordering::Release);
                SLEEPER_READY.store(true, Ordering::Release);
                event("wake", 1, u32::from(CpuId::current_racy()));
                WAKES.fetch_add(1, Ordering::Relaxed);
                SLEEPER.wake_all();
            }
        }
        // Let the sleeper go too, or it would wait for a wake that never comes.
        SLEEPER_STOP.store(true, Ordering::Release);
        SLEEPER.wake_all();
    })
    .start();

    // Level 2: CPU-bound to the end. They only get a processor once level 1 is
    // gone, which is what the trace has to show.
    kernel_task(4, 2, Some(0), || {
        while !past_deadline() {
            burn_us(200);
            ostd::task::scheduler::might_preempt();
        }
    })
    .start();
    kernel_task(5, 2, Some(1), || {
        while !past_deadline() {
            burn_us(200);
            ostd::task::scheduler::might_preempt();
        }
    })
    .start();

    // Share the second vCPU with a kernel task in the second half.
    user_task(7, 2, Some(1), vm.clone(), 0, u64::MAX).start();

    reaper(|| {
        trace_dump();
        println!(
            "SCHED-RESULT policy wakes={} max_wake_latency_cycles={}",
            WAKES.load(Ordering::Relaxed),
            WAKE_LATENCY_MAX.load(Ordering::Relaxed)
        );
    });
}

// ---------------------------------------------------------------------------
// Scenario 2: host preemption, guest scheduling and virtual interrupts
// ---------------------------------------------------------------------------

/// Control the ordering of remote enqueues, queue decisions and IRQ delivery.
/// Only the preemption test installs these hooks.
mod scheduling_tests {
    use super::*;

    const PATHS: [&str; 2] = ["bootstrap", "retry"];
    static PICKS_READY: AtomicU64 = AtomicU64::new(0);
    static ENQUEUES_DONE: AtomicU64 = AtomicU64::new(0);

    const DELAYED_PICK: u64 = PATHS.len() as u64 + 1;
    static CANCEL_PARK: WaitQueue = WaitQueue::new();
    static DELAY_KICK: AtomicBool = AtomicBool::new(false);
    static LOW_RAN: AtomicBool = AtomicBool::new(false);

    pub(super) fn check_completion() {
        assert!(LOW_RAN.load(Ordering::Relaxed));
    }

    // A user tick wakes a worker on the same vCPU, just as a process
    // timer wakes the worker that queues a signal in Asterinas.
    pub(super) fn check_user_interrupt() {
        use ostd::{cpu::PrivilegeLevel, irq::InterruptLevel};

        static WORK: WaitQueue = WaitQueue::new();
        static TICKED: AtomicBool = AtomicBool::new(false);
        static PENDING: AtomicBool = AtomicBool::new(false);

        struct Hooks;
        impl UserModeHooks for Hooks {
            fn pre_user_run(&self, _guard: &DisabledLocalIrqGuard) {
                assert!(!PENDING.load(Ordering::Relaxed), "missed kernel event");
                assert!(!past_deadline(), "no user timer event");
            }

            fn on_user_interrupt(&self) {
                ostd::task::scheduler::might_preempt();
            }

            fn has_kernel_event(&self) -> bool {
                PENDING.load(Ordering::Relaxed)
            }
        }

        kernel_task(12, 0, Some(0), || {
            WORK.wait_until(|| TICKED.load(Ordering::Relaxed).then_some(()));
            PENDING.store(true, Ordering::Relaxed);
        })
        .start();
        ostd::timer::register_callback_on_cpu(|| {
            if InterruptLevel::current() == InterruptLevel::L1(PrivilegeLevel::User) {
                TICKED.store(true, Ordering::Relaxed);
                WORK.wake_one();
            }
        });

        let space = new_vm_space(include_bytes!("../sched"));
        space.activate(&ostd::irq::disable_local());
        let mut ctx = UserContext::default();
        ctx.set_instruction_pointer(ENTRY_POINT);
        ctx.set_rdi(0);
        assert_eq!(
            UserMode::new(ctx).execute(&Hooks),
            ReturnReason::KernelEvent
        );
        println!("SCHED-EVENT handled before user reentry");
    }

    pub(super) fn before_pick(cpu: usize) {
        if cpu == 0 {
            // Wake the waiter between entering park and checking its predicate.
            CANCEL_PARK.wake_one();
        } else if DELAY_KICK.swap(false, Ordering::Relaxed) {
            // Hold the IRQ mask across both remote enqueues and the pick.
            // The KICK for the high-priority task arrives only after we pick it.
            PICKS_READY.store(DELAYED_PICK, Ordering::Release);
            wait_for(&ENQUEUES_DONE, DELAYED_PICK);
        }
    }

    pub(super) fn cancel_park() {
        let (waiter, waker) = Waiter::new_pair();
        CANCEL_PARK.enqueue(waker);
        waiter.wait();
        assert!(Task::need_yield());
    }

    fn wait_for(counter: &AtomicU64, expected: u64) {
        while counter.load(Ordering::Acquire) < expected {
            assert!(!past_deadline(), "timed out coordinating remote enqueues");
            core::hint::spin_loop();
        }
    }

    pub(super) fn after_empty_pick(irq: DisabledLocalIrqGuard) {
        let sent = ENQUEUES_DONE.load(Ordering::Acquire);
        if sent >= PATHS.len() as u64 || ostd::klet::idle_calls() != sent {
            return;
        }
        PICKS_READY.store(sent + 1, Ordering::Release);
        wait_for(&ENQUEUES_DONE, sent + 1);
        drop(irq);
        assert!(Task::need_yield());
    }

    pub(super) fn run() {
        for (round, path) in PATHS.into_iter().enumerate() {
            let expected_calls = round as u64;
            let peer = kernel_task(20 + round as u32, 1, Some(1), move || {
                assert_eq!(ostd::klet::idle_calls(), expected_calls);
                println!("SCHED-IDLE {} ok calls={}", path, expected_calls);
                if round + 1 == PATHS.len() {
                    DELAY_KICK.store(true, Ordering::Relaxed);
                }
            });
            wait_for(&PICKS_READY, expected_calls + 1);
            peer.start();
            ENQUEUES_DONE.store(expected_calls + 1, Ordering::Release);
        }

        let high = kernel_task(22, 0, Some(1), || {
            assert!(Task::need_yield());
            ostd::task::scheduler::might_preempt();
            assert!(!LOW_RAN.load(Ordering::Relaxed));
            println!("SCHED-KICK high priority ran first");
        });
        let low = kernel_task(23, 2, Some(1), || LOW_RAN.store(true, Ordering::Relaxed));
        wait_for(&PICKS_READY, DELAYED_PICK);
        high.start();
        low.start();
        ENQUEUES_DONE.store(DELAYED_PICK, Ordering::Release);
    }
}

fn scenario_preempt() {
    static TICKS: AtomicU64 = AtomicU64::new(0);
    static TEST_HANDLER: AtomicBool = AtomicBool::new(false);
    static HANDLER_STOLEN_NS: AtomicU64 = AtomicU64::new(0);
    static PEER_RAN: AtomicBool = AtomicBool::new(false);
    static LOCK: SpinLock<()> = SpinLock::new(());

    scheduling_tests::run();

    kernel_task(10, 1, Some(0), || {
        ostd::timer::register_callback_on_cpu(|| {
            TICKS.fetch_add(1, Ordering::Relaxed);
            if TEST_HANDLER.swap(false, Ordering::Relaxed) {
                let start_ns = ostd::klet::stolen_ns();
                burn_us(100_000);
                HANDLER_STOLEN_NS.store(ostd::klet::stolen_ns() - start_ns, Ordering::Relaxed);
            }
        });
        let peer = kernel_task(11, 1, Some(0), || {
            PEER_RAN.store(true, Ordering::Relaxed);
        });
        // Queue the peer under the lock so it cannot win an earlier slice.
        let lock = LOCK.lock();
        peer.start();
        println!("SCHED-CONTENTION begin");

        let irq = ostd::irq::disable_local();
        let ticks_before_mask = TICKS.load(Ordering::Relaxed);
        let start_ns = ostd::klet::stolen_ns();
        burn_us(100_000);
        let masked_stolen_ns = ostd::klet::stolen_ns() - start_ns;
        assert_eq!(TICKS.load(Ordering::Relaxed), ticks_before_mask);
        // Stretch one pending callback to observe Linux switching the
        // carrier out inside the handler as well as under each guard.
        TEST_HANDLER.store(true, Ordering::Relaxed);
        drop(irq);
        let handler_stolen_ns = HANDLER_STOLEN_NS.load(Ordering::Relaxed);
        assert!(handler_stolen_ns > 0);
        let ticks_at_unmask = TICKS.load(Ordering::Relaxed);
        assert!(ticks_at_unmask > ticks_before_mask);

        let start_ns = ostd::klet::stolen_ns();
        burn_us(200_000);
        let lock_stolen_ns = ostd::klet::stolen_ns() - start_ns;
        let ticks = TICKS.load(Ordering::Relaxed) - ticks_at_unmask;
        println!("SCHED-CONTENTION end");
        assert!(masked_stolen_ns > 0 && lock_stolen_ns > 0);
        assert!(ticks >= SLICE_TICKS as u64);
        assert!(!PEER_RAN.load(Ordering::Relaxed));
        assert!(Task::need_yield());
        ostd::task::scheduler::might_preempt();
        assert!(!PEER_RAN.load(Ordering::Relaxed));
        drop(lock);

        // Even without a guard, a kernel IRQ must return to this task.
        let ticks_after_unlock = TICKS.load(Ordering::Relaxed);
        while TICKS.load(Ordering::Relaxed) == ticks_after_unlock {
            assert!(!past_deadline(), "no unguarded kernel tick");
            core::hint::spin_loop();
        }
        assert!(Task::need_yield());
        scheduling_tests::cancel_park();
        assert!(!PEER_RAN.load(Ordering::Relaxed));
        ostd::task::scheduler::might_preempt();
        assert!(PEER_RAN.load(Ordering::Relaxed));
        scheduling_tests::check_user_interrupt();
        println!(
            "SCHED-RESULT preempt masked_stolen_ns={} lock_stolen_ns={} handler_stolen_ns={} ticks={}",
            masked_stolen_ns, lock_stolen_ns, handler_stolen_ns, ticks
        );
    })
    .start();

    reaper(scheduling_tests::check_completion);
}

// ---------------------------------------------------------------------------
// Scenario 3: fair — how much of the processor the sandbox takes
// ---------------------------------------------------------------------------

fn scenario_fair(tasks: usize, overstayer: bool) {
    for i in 0..tasks as u32 {
        let prio = (i % NR_LEVELS as u32) as u8;
        let vcpu = i % (num_cpus() as u32);
        kernel_task(100 + i, prio, Some(vcpu), || {
            while !past_deadline() {
                burn_us(500);
                ostd::task::scheduler::might_preempt();
            }
        })
        .start();
    }

    if overstayer {
        kernel_task(200, 0, Some(0), || {
            while !past_deadline() {
                let guard = disable_preempt();
                burn_us(10_000);
                drop(guard);
                ostd::task::scheduler::might_preempt();
            }
        })
        .start();
    }

    reaper(move || {
        println!(
            "SCHED-RESULT fair tasks={} overstayer={}",
            tasks, overstayer
        );
    });
}

// ---------------------------------------------------------------------------
// Scenario 4: efficient — what a switch and a wake-up cost
// ---------------------------------------------------------------------------

static PING: AtomicU64 = AtomicU64::new(0);
static YIELD_SAMPLES: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());
static WAKE_SAMPLES_LOCAL: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());
static WAKE_SAMPLES_REMOTE: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());
static WAKE_Q: WaitQueue = WaitQueue::new();
static WAKE_READY: AtomicBool = AtomicBool::new(false);
static WAKE_STAMP: AtomicU64 = AtomicU64::new(0);
static PERF_PHASE: AtomicU32 = AtomicU32::new(0);
/// The tenant program's switch-measurement mode (`sched.S`).
const ROLE_PINGPONG: u64 = 2;
/// Where the remote waker sleeps until the local half of (b) is over, so that
/// vCPU 1 is quiet while vCPU 0 is being measured.
static PHASE2_Q: WaitQueue = WaitQueue::new();

const PERF_ROUNDS: usize = 1500;

fn percentiles(name: &str, samples: &mut [u64]) {
    if samples.is_empty() {
        println!("SCHED-PERF {} n=0", name);
        return;
    }
    samples.sort_unstable();
    let n = samples.len();
    let median = samples[n / 2];
    let p99 = samples[(n * 99) / 100];
    println!(
        "SCHED-PERF {} n={} median={} p99={} min={}",
        name, n, median, p99, samples[0]
    );
}

fn scenario_perf() {
    let program = include_bytes!("../sched");

    // (a) Time a rotation on vCPU 0. While phase 0 lasts, task 33
    // also yields at priority 1, so the usual order is 30 -> 31 -> 33 -> 30.
    kernel_task(30, 1, Some(0), || {
        let mut n = 0usize;
        while n < PERF_ROUNDS {
            let t0 = read_tsc();
            Task::yield_now();
            let dt = read_tsc() - t0;
            if PING.load(Ordering::Relaxed) > 0 {
                YIELD_SAMPLES.disable_irq().lock().push(dt);
                n += 1;
            }
        }
        PERF_PHASE.store(1, Ordering::Release);
    })
    .start();
    kernel_task(31, 1, Some(0), || {
        while PERF_PHASE.load(Ordering::Acquire) == 0 {
            PING.fetch_add(1, Ordering::Relaxed);
            Task::yield_now();
        }
    })
    .start();

    // (b) Task 32 blocks until a waker posts a timestamp. The remote
    // waker can overwrite it if several notifications arrive before 32 runs.
    kernel_task(32, 0, Some(0), || {
        let mut n = 0usize;
        while n < 2 * PERF_ROUNDS && !past_deadline() {
            WAKE_Q.wait_until(|| {
                (WAKE_READY.swap(false, Ordering::Acquire) || past_deadline()).then_some(())
            });
            let stamp = WAKE_STAMP.load(Ordering::Acquire);
            if stamp != 0 {
                let dt = read_tsc() - stamp;
                if PERF_PHASE.load(Ordering::Relaxed) >= 2 {
                    WAKE_SAMPLES_REMOTE.disable_irq().lock().push(dt);
                } else {
                    WAKE_SAMPLES_LOCAL.disable_irq().lock().push(dt);
                }
                n += 1;
            }
        }
    })
    .start();

    // The waker: first from the same virtual CPU, then from the other one.
    kernel_task(33, 1, Some(0), || {
        while PERF_PHASE.load(Ordering::Acquire) == 0 && !past_deadline() {
            Task::yield_now();
        }
        for _ in 0..PERF_ROUNDS {
            if past_deadline() {
                break;
            }
            WAKE_STAMP.store(read_tsc(), Ordering::Release);
            WAKE_READY.store(true, Ordering::Release);
            WAKE_Q.wake_all();
            Task::yield_now();
        }
        PERF_PHASE.store(2, Ordering::Release);
        WAKE_Q.wake_all();
        PHASE2_Q.wake_all();
    })
    .start();
    // (c), below, runs on vCPU 1 too, at level 0, where it would keep this
    // level-1 waker from ever running; so the waker starts (c) when it is done.
    let program_c = program;
    kernel_task(34, 1, Some(1), move || {
        PHASE2_Q.wait_until(|| {
            (PERF_PHASE.load(Ordering::Acquire) >= 2 || past_deadline()).then_some(())
        });
        for _ in 0..PERF_ROUNDS {
            if past_deadline() {
                break;
            }
            WAKE_STAMP.store(read_tsc(), Ordering::Release);
            WAKE_READY.store(true, Ordering::Release);
            WAKE_Q.wake_all();
            burn_us(20);
        }
        PERF_PHASE.store(3, Ordering::Release);

        // (c) two tenant threads of two different address spaces, alternating
        //     on virtual CPU 1 through a yield system call.
        let vm_a = new_vm_space(program_c);
        let vm_b = new_vm_space(program_c);
        user_task(40, 0, Some(1), vm_a, ROLE_PINGPONG, u64::MAX).start();
        user_task(41, 0, Some(1), vm_b, ROLE_PINGPONG, u64::MAX).start();
    })
    .start();

    reaper(move || {
        percentiles(
            "kernelet_yield_roundtrip_cycles",
            &mut YIELD_SAMPLES.disable_irq().lock(),
        );
        percentiles(
            "kernelet_wake_same_vcpu_cycles",
            &mut WAKE_SAMPLES_LOCAL.disable_irq().lock(),
        );
        percentiles(
            "kernelet_wake_other_vcpu_cycles",
            &mut WAKE_SAMPLES_REMOTE.disable_irq().lock(),
        );
        percentiles(
            "kernelet_user_switch_other_mm_cycles",
            &mut USER_SWITCH_SAMPLES.disable_irq().lock(),
        );
    });
}

// ---------------------------------------------------------------------------
// Scenario 5: the floating-point swap
// ---------------------------------------------------------------------------

fn scenario_fpu() {
    let program = include_bytes!("../sched");
    let vm_a = new_vm_space(program);
    let vm_b = new_vm_space(program);

    // Two tenant threads on the *same* virtual CPU, in two different address
    // spaces, each keeping four distinct values in xmm0..xmm3 across every trip
    // through the kernel. Each tenant must recover its own floating-point state.
    user_task(50, 1, Some(0), vm_a, 0x1122_3344_5566_7788, u64::MAX).start();
    user_task(51, 1, Some(0), vm_b, 0x99aa_bbcc_ddee_ff00, u64::MAX).start();

    reaper(|| {
        let checkins = FPU_CHECKINS.load(Ordering::Relaxed);
        if FPU_FAILED.load(Ordering::Relaxed) {
            println!("SCHED-RESULT fpu FAILED checkins={}", checkins);
        } else {
            println!("SCHED-RESULT fpu OK checkins={}", checkins);
        }
    });
}

// ---------------------------------------------------------------------------
// The reaper: the last task standing
// ---------------------------------------------------------------------------

/// Runs at the least urgent level, so it only gets the processor when every
/// other task of the scenario has finished. Then it reports and powers off.
fn reaper<F>(report: F)
where
    F: FnOnce() + Send + 'static,
{
    kernel_task(999, (NR_LEVELS - 1) as u8, Some(0), move || {
        while LIVE.load(Ordering::Acquire) > 1 {
            if now_ms() > DEADLINE_MS.load(Ordering::Relaxed) + 4000 {
                println!(
                    "SCHED: the reaper gave up waiting; {} task(s) still live",
                    LIVE.load(Ordering::Relaxed) - 1
                );
                poweroff(ExitCode::Failure);
            }
            Task::yield_now();
        }
        STOP.store(true, Ordering::Relaxed);
        println!("SCHED-ELAPSED {}", now_ms());
        report();
        println!("SCHED-DONE");
        poweroff(ExitCode::Success);
    })
    .start();

    // The bootstrap context has nothing more to do: fall into the task context,
    // exactly as returning from `#[ostd::main]` does on bare metal.
    let _ = Duration::from_millis(0);
}
