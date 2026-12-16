// SPDX-License-Identifier: MPL-2.0

//! The virtual CPU record and virtual-interrupt upcall.
//!
//! A carrier carries a virtual CPU, not a task. Everything in this module is the
//! part of vOSTD that stands where hardware stands on bare metal: the local
//! interrupt-enable flag, the interrupt entry stub, the reschedule IPI and the
//! idle instruction.
//!
//! # Finding the record without a service call
//!
//! `CpuId::current()` is on the hottest path there is, so it cannot be a service
//! call. The endovisor publishes three numbers in the boot arguments:
//!
//! - the `gs:`-relative offset of the host's current-task pointer,
//! - the offset of the hooks pointer inside the host's task structure,
//! - the offset of the vCPU record from the hooks pointer.
//!
//! Two dependent loads then give the record. The sequence is safe at any
//! instruction boundary: whichever processor the carrier is on, the host's
//! current-task pointer names *this* task, and this task's hooks name this
//! vCPU's record. Linux migration preserves the carrier, and virtual IRQs
//! resume the interrupted kernel task on the same vCPU. Only an explicit
//! guest scheduling point can change which vCPU a task runs on.

use core::{
    arch::{asm, global_asm},
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::abi::{svc, BootArgs, VcpuRec, VIRQ_CONSOLE, VIRQ_KICK, VIRQ_LINES, VIRQ_TICK};

static GS_CURRENT_TASK: AtomicUsize = AtomicUsize::new(0);
static TASK_HOOKS_OFF: AtomicUsize = AtomicUsize::new(0);
static HOOKS_VREC_OFF: AtomicUsize = AtomicUsize::new(0);
static IMAGE_TEXT_LO: AtomicUsize = AtomicUsize::new(0);
static IMAGE_TEXT_HI: AtomicUsize = AtomicUsize::new(0);

/// Records the host offsets. Called once, from `kernelet_entry`.
pub(crate) fn init_host_offsets(boot: &BootArgs) {
    TASK_HOOKS_OFF.store(boot.task_hooks_off as usize, Ordering::Relaxed);
    HOOKS_VREC_OFF.store(boot.hooks_vrec_off as usize, Ordering::Relaxed);
    IMAGE_TEXT_LO.store(boot.image_text_lo as usize, Ordering::Relaxed);
    IMAGE_TEXT_HI.store(boot.image_text_hi as usize, Ordering::Relaxed);
    // Published last: it is what `is_up` tests.
    GS_CURRENT_TASK.store(boot.gs_current_task as usize, Ordering::Release);
}

/// Whether the record can be found yet.
#[inline]
pub(crate) fn is_up() -> bool {
    GS_CURRENT_TASK.load(Ordering::Acquire) != 0
}

/// This vCPU's record.
///
/// # Panics
///
/// Reads nonsense if called before `kernelet_entry`.
#[inline(always)]
pub(crate) fn vrec() -> &'static VcpuRec {
    let off_task = GS_CURRENT_TASK.load(Ordering::Relaxed);
    let task: usize;
    // SAFETY: the offset was published by the host and names its per-processor
    // current-task pointer, which is a valid task pointer at every instruction.
    unsafe {
        asm!(
            "mov {t}, gs:[{o}]",
            t = out(reg) task,
            o = in(reg) off_task,
            options(nostack, readonly, preserves_flags),
        );
    }
    let hooks_slot = task + TASK_HOOKS_OFF.load(Ordering::Relaxed);
    // SAFETY: a carrier's task always has a non-null hooks pointer, and the vCPU
    // record is embedded in the carrier record the hooks belong to.
    let hooks = unsafe { core::ptr::read(hooks_slot as *const usize) };
    // SAFETY: as above.
    unsafe { &*((hooks + HOOKS_VREC_OFF.load(Ordering::Relaxed)) as *const VcpuRec) }
}

/// Tells the endovisor the low bound of the kernelet stack the current OSTD task
/// is on, so that it will not push an upcall frame onto a stack with no room.
#[inline(always)]
pub(crate) fn publish_stack_limit(base: usize) {
    if !is_up() {
        return;
    }
    // SAFETY: the field belongs to this vCPU's record and only vOSTD writes it.
    unsafe { core::ptr::write_volatile(vrec().stack_limit.get(), base as u64) }
}

/// This vCPU's index.
#[inline(always)]
pub(crate) fn current_id() -> u32 {
    if !is_up() {
        return 0;
    }
    vrec().vcpu_id
}

// ---------------------------------------------------------------------------
// Virtual interrupts
// ---------------------------------------------------------------------------

/// Whether any virtual interrupt is waiting for this vCPU.
#[inline(always)]
pub(crate) fn has_pending() -> bool {
    is_up() && vrec().pending.load(Ordering::Relaxed) != 0
}

// The assembly upcall stub. Never called: the endovisor points an interrupted
// instruction pointer at it.
//
// It is entered by the host interrupt's own `iret`, on the current OSTD task's
// kernelet stack, at an arbitrary instruction boundary, so it must put every
// general register and RFLAGS back. The interrupted instruction pointer is a
// slot reserved *before* the flags are pushed, so that the last two
// instructions can be `popfq; ret` and touch nothing the interrupted code can
// see. The slot is reserved with `lea`, not `sub`: `sub` writes the arithmetic
// flags, and the `pushfq` after it would then save the flags of the `sub`
// rather than the interrupted code's. An upcall that lands between a compare
// and the instruction that consumes its result (a `setne` or a `jz`) would
// silently change what that code decided. Kernel code has no red zone, so
// pushing below the interrupted `rsp` is safe, and its alignment is unknown,
// so `rsp` is realigned for the call out of `rbp` (already saved).
//
// Stack, with S the `rsp` the interrupt returned with:
//
// ```text
//   S-8                 the interrupted instruction pointer
//   S-16                RFLAGS
//   S-24 .. S-136       rax rcx rdx rbx rbp rsi rdi r8 .. r15
// ```
global_asm!(
    // A dedicated section lets the PIE linker retain this entry stub with
    // the code that references it. The loader takes executable bounds from
    // the final `PT_LOAD` segment, which includes this section.
    ".pushsection .text.klet_virq_entry, \"ax\", @progbits",
    ".code64",
    "",
    ".global klet_virq_entry",
    ".type klet_virq_entry, @function",
    "klet_virq_entry:",
    "  lea rsp, [rsp - 8]",
    "  pushfq",
    // The interrupted instruction may be a backward string copy. Rust requires DF clear.
    "  cld",
    "  push rax",
    "  push rcx",
    "  push rdx",
    "  push rbx",
    "  push rbp",
    "  push rsi",
    "  push rdi",
    "  push r8",
    "  push r9",
    "  push r10",
    "  push r11",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  mov rbp, rsp",
    "  and rsp, -16",
    "  call klet_virq_body",
    "  mov rsp, rbp",
    "  mov [rsp + 128], rax",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop r11",
    "  pop r10",
    "  pop r9",
    "  pop r8",
    "  pop rdi",
    "  pop rsi",
    "  pop rbp",
    "  pop rbx",
    "  pop rdx",
    "  pop rcx",
    "  pop rax",
    "  popfq",
    "  ret",
    ".size klet_virq_entry, .-klet_virq_entry",
    ".popsection",
);

extern "C" {
    /// The address the endovisor redirects to. Never called as a function.
    pub(crate) fn klet_virq_entry();
}

/// The Rust half of the upcall. Returns the instruction pointer to resume at.
///
/// The host masks virtual IRQs before redirecting execution. Handlers may
/// request rescheduling, but we always resume the interrupted kernel code.
#[no_mangle]
extern "C" fn klet_virq_body() -> u64 {
    let rec = vrec();
    let ip = unsafe { core::ptr::read_volatile(rec.virq_ip.get()) } as usize;

    // The endovisor gave us this address; check it before ever returning to it.
    let lo = IMAGE_TEXT_LO.load(Ordering::Relaxed);
    let hi = IMAGE_TEXT_HI.load(Ordering::Relaxed);
    if lo != 0 && (ip < lo || ip >= hi) {
        panic!("the host tried to resume kernelet code at {:#x}", ip);
    }

    run_handlers(rec, crate::cpu::PrivilegeLevel::Kernel);

    // Keep the saved IP local. Once we unmask, another upcall may reuse the slot.
    crate::task::preempt::cpu_local::unmask_without_delivery();
    ip as u64
}

/// Takes every pending virtual interrupt of `rec` and runs what it means.
fn run_handlers(rec: &VcpuRec, interrupted: crate::cpu::PrivilegeLevel) {
    use crate::cpu::PrivilegeLevel;
    loop {
        let pending = rec.pending.swap(0, Ordering::AcqRel);
        if pending == 0 {
            break;
        }
        if pending & VIRQ_TICK != 0 {
            let user = rec.user_ticks.swap(0, Ordering::AcqRel);
            let kernel = rec.kernel_ticks.swap(0, Ordering::AcqRel);
            let deliver_fn = |samples, privilege| {
                crate::irq::enter(
                    || {
                        crate::timer::call_timer_callback_functions(samples);
                        crate::irq::finish_tick();
                    },
                    privilege,
                );
            };
            if user != 0 {
                deliver_fn(user, PrivilegeLevel::User);
            }
            if kernel != 0 {
                deliver_fn(kernel, PrivilegeLevel::Kernel);
            }
            if user == 0 && kernel == 0 {
                // An idle wake services timer deadlines without charging CPU time.
                deliver_fn(0, interrupted);
            }
        }
        if pending & VIRQ_CONSOLE != 0 {
            crate::irq::enter(crate::console::notify_input, interrupted);
        }
        if pending & (VIRQ_KICK | VIRQ_LINES) != 0 {
            // What a reschedule IPI means: look again at who should run.
            crate::task::preempt::cpu_local::set_need_preempt();
        }
    }
}

/// Drains pending interrupts without changing the caller's IRQ mask or
/// switching tasks. Callers include the scheduler and the user return path.
pub(crate) fn deliver_no_switch(privilege: crate::cpu::PrivilegeLevel) {
    if !is_up() {
        return;
    }
    crate::task::preempt::cpu_local::with_irqs_masked(|| run_handlers(vrec(), privilege));
}

/// Delivers pending virtual interrupts in guest kernel context.
#[inline]
pub(crate) fn deliver_pending_no_switch() {
    if has_pending() {
        deliver_no_switch(crate::cpu::PrivilegeLevel::Kernel);
    }
}

// ---------------------------------------------------------------------------
// Services
// ---------------------------------------------------------------------------

/// Makes virtual CPU `id` take a KICK as soon as it can. What a reschedule IPI
/// is on bare metal.
pub(crate) fn kick(id: u32) {
    // SAFETY: the service only touches the named vCPU's record and carrier.
    unsafe { (svc().vcpu_kick)(id as u64) }
}

/// Starts virtual CPU `id`.
pub fn boot(id: u32) {
    // SAFETY: as above.
    unsafe { (svc().vcpu_boot)(id as u64) }
}

/// Sleeps only if the vCPU still has no scheduling request.
pub(crate) fn idle(deadline_ns: u64) {
    use crate::task::preempt::cpu_local;

    if !is_up() || cpu_local::need_preempt() {
        return;
    }
    // vcpu_idle counts as a sleeping service, and is a drain point for
    // dropped address spaces when the caller holds no guard.
    crate::sync::r2::assert_no_spin_lock("vcpu_idle");
    crate::sync::r2::assert_irqs_enabled("vcpu_idle");
    crate::mm::vm_space::retire::drain_if_safe();

    // An IRQ can consume a KICK and set need_preempt even during the
    // retire drain. Mask delivery from the final check through host entry.
    // Later kicks stay pending, so the host sees them or wakes the carrier.
    cpu_local::with_irqs_masked(|| {
        if cpu_local::need_preempt() {
            return;
        }
        #[cfg(feature = "track-idle-calls")]
        crate::klet::IDLE_CALLS.store(crate::klet::idle_calls() + 1);
        // SAFETY: the host checks pending events independently of the mask.
        unsafe { (svc().vcpu_idle)(deadline_ns) }
    });
    // An idle return raises a timer interrupt, including when a pending kick
    // prevented sleep. Service it before the idle task tests for preemption.
    deliver_pending_no_switch();
}

/// Tells the host that this vCPU has been spinning on a lock whose holder may
/// be a vCPU the host has descheduled.
pub(crate) fn on_spin() {
    if !is_up() {
        return;
    }
    // SAFETY: as above.
    unsafe { (svc().vcpu_on_spin)() }
}
