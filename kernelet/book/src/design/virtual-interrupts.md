# Virtual interrupts

The kernelet's scheduler needs interrupts, and Linux leaves it none; this chapter gives it virtual ones. A time slice ends because a timer interrupt fires, and a wake-up on another processor is noticed because an interrupt arrives there. But Linux owns the interrupt controller, the vector table and every physical line, and nothing in vOSTD can register a handler for any of them.

## Bits in a record

A virtual interrupt is a bit in the `pending` word of a [virtual CPU's record](tasks-and-virtual-cpus.md#the-virtual-cpu-record). The endovisor sets it from interrupt context or from another processor. The kernelet's handler for it runs as kernelet code on that virtual CPU's carrier, never in Linux's interrupt context, soon after. The endovisor raises the bits below. The LINES bit is reserved for devices.

| bit | meaning | set by |
|---|---|---|
| TICK | this processor's watch period (the watch timer's one-millisecond period, below) expired while this carrier was current; also raised whenever the virtual CPU wakes from `vcpu_idle` | the watch timer, below; `vcpu_idle` on waking |
| KICK | another virtual CPU wants this one to look at its run queue | the `vcpu_kick` service |
| CONSOLE | input is available for the serial TTY on vCPU 0 | the sandbox descriptor when a host process queues console bytes |

Each bit stands in for a hardware interrupt the kernel proper already handles. The kernel proper's *timer callbacks*, functions it registers with OSTD to run on every timer interrupt, run from TICK as they would from a hardware timer interrupt. One of them, registered by OSTD when the kernel proper calls `enable_preemption_on_cpu`, calls the injected run queue's `update_current(Tick)` and sets *need-preempt*, a bit in OSTD's preemption word meaning *switch tasks at the next chance*, if the run queue asks for it. KICK does what a reschedule interrupt does on a machine: it makes the virtual CPU ask its scheduler whether something more urgent has become runnable.

Several watch ticks can arrive while a vCPU has virtual interrupts masked. The endovisor increments `user_ticks` when the watch interrupts guest userspace and `kernel_ticks` for other samples on the carrier. vOSTD drains the two counters when it takes TICK. Asterinas charges each batch to the corresponding CPU clock. An idle wake without a watch sample checks pending deadlines and charges zero CPU time. The first-level handler also wakes the vCPU's softirq daemon when callbacks are pending. The daemon runs those callbacks with virtual interrupts unmasked.

vOSTD computes the kernelet's *jiffies*, its count of ticks since boot, from the cycle counter rather than by counting ticks, because a virtual CPU that Linux has not scheduled gets none.

A virtual interrupt may run while the interrupted task holds a preemption guard. The guard delays the guest task switch that a handler may request. Only the virtual IRQ mask blocks interrupt delivery on an otherwise eligible guest stack. The chapter's closing section lists the paths by which a bit reaches its handler; each path has a section of its own first.

## The watch timer

<div class="background">

**Linux: high-resolution timers and preemption notifiers.** An [`hrtimer`](https://elixir.bootlin.com/linux/v6.12/source/kernel/time/hrtimer.c) is a timer whose callback runs in interrupt context, normally on the processor that armed it. A *pinned* timer is guaranteed to stay there. A *hard* one runs in the interrupt itself even on a real-time kernel, a kernel built to run most interrupt work in threads. A callback returns `HRTIMER_RESTART` to run again, after moving its expiry forward by whole periods past now with `hrtimer_forward_now()`, or `HRTIMER_NORESTART` to stop. `hrtimer_active()` says whether a timer is queued or its callback is running, `hrtimer_cb_get_time()` gives the time a callback runs at, and `hrtimer_set_expires()` sets the next expiry directly.

A timer callback can make the interrupted code resume somewhere else. The timer interrupt publishes the registers of whatever it interrupted, and a callback reads them with [`get_irq_regs()`](https://elixir.bootlin.com/linux/v6.12/source/include/asm-generic/irq_regs.h), which is how Linux's profiler samples programs; a callback that changes the saved instruction pointer makes the interrupt return somewhere else.

A **preemption notifier** ([`preempt_notifier_register()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/sched/core.c#L4866)) is a pair of callbacks Linux runs for one task every time it switches that task out of a processor and in to one; KVM, Linux's own hypervisor, uses it to load a virtual CPU's state onto the processor it is switched in on and to save it when it is switched out. Notifiers are compiled in only if another configuration option requires them (`CONFIG_PREEMPT_NOTIFIERS` cannot be turned on by itself); the patch's `CONFIG_KERNELET` requires it.

</div>

The **watch timer**, a pinned, hard, one-millisecond `hrtimer` on each processor, is armed while the task running there is the carrier of a virtual CPU, and for at most one more period after it leaves. When a carrier attaches, the endovisor registers a preemption notifier and arms the current CPU's timer while the carrier is pinned. The notifier's switch-in callback covers every subsequent CPU, including migration during a host service. The timer's own callback re-arms itself if it interrupted the carrier of a virtual CPU of a live sandbox, and stops otherwise. So a carrier that Linux migrates is watched wherever it lands, and a processor that has no carrier is soon unwatched.

*Simplified from `endovisor/watch.c` and `endovisor/sched.c`: `klet_watch_arm`, `klet_sched_in`.*

```c
static void klet_sched_in(struct preempt_notifier *pn, int cpu)   /* Linux just put this carrier on a processor */
{
	klet_watch_arm();
}

void klet_watch_arm(void)
{
	struct hrtimer *timer = this_cpu_ptr(&klet_watch_timer);
	if (!hrtimer_active(timer))
		hrtimer_start(timer, ns_to_ktime(KLET_WATCH_INTERVAL_NS), HRTIMER_MODE_REL_PINNED_HARD);
}
```

Every time a period expires, the callback raises TICK and then decides how to deliver whatever is pending:

*Simplified from `endovisor/watch.c`: `klet_watch_fn`.*

```c
static enum hrtimer_restart klet_watch_fn(struct hrtimer *timer)
{
	struct pt_regs *regs = get_irq_regs();      /* the interrupted registers; NULL if whatever ran this callback did not publish them */
	struct klet_carrier *c;
	bool tick = true;

	if (this_cpu_read(klet_watch_requested)) {  /* a kick asked for this firing (below): it counts as a tick only if the period it cut short has run out */
		this_cpu_write(klet_watch_requested, false);
		tick = !ktime_before(hrtimer_cb_get_time(timer), this_cpu_read(klet_watch_period_end));
	}

	if (!current->carrier_hooks)                     /* not a carrier any more: stop */
		return HRTIMER_NORESTART;
	c = klet_current_carrier();

	if (tick)
		klet_virq_raise(c, KLET_VIRQ_TICK);     /* 1. the tick */

	if (regs && !user_mode(regs) && klet_in_image_text(c->inst, regs->ip) &&
	    klet_in_kernelet(c) && !klet_irq_off(c))
		klet_virq_redirect(c, regs);

	if (!tick) {                                /* a requested firing goes back to its period's own expiry */
		hrtimer_set_expires(timer, this_cpu_read(klet_watch_period_end));
		return HRTIMER_RESTART;
	}
	hrtimer_forward_now(timer, ns_to_ktime(KLET_WATCH_INTERVAL_NS));
	return HRTIMER_RESTART;
}
```

The excerpt shows virtual IRQ delivery. The same callback can also [insert a host scheduling point](sharing-a-processor-politely.md) before the selected guest return address, even when virtual IRQs are masked.

The callback's two tests keep it from redirecting anything but kernelet code. `klet_in_image_text` asks whether the interrupted instruction lies in the kernelet image's code; Linux's code and the endovisor's never do. `klet_in_kernelet` asks whether the carrier is running kernelet code and not a service: state `RUNNING`, depth 0, not asleep in `vcpu_idle`, and not *evicted*, that is, not already being forced out of kernelet code by the endovisor, as happens when the sandbox is being stopped. A carrier inside a service call is never redirected, because it may hold Linux's locks.

`klet_virq_raise` sets the bit and does the two cheap things that get it noticed. It wakes the carrier if it is asleep in `vcpu_idle`. It flags the carrier if it is in state `KLET_USER`, so that the resume hook checks for pending events. The return value of `user_run` depends on whether the tenant has entered user mode.

When the carrier is in kernelet code with virtual IRQs enabled and enough stack space, the endovisor redirects the saved instruction pointer.

*Simplified from `endovisor/watch.c`: `klet_virq_redirect`.*

```c
static bool klet_virq_redirect(struct klet_carrier *c, struct pt_regs *regs)
{
	u64 limit;

	limit = READ_ONCE(c->vrec.stack_limit);
	if (!limit || regs->sp < limit || regs->sp - limit < KLET_UPCALL_HEADROOM)
		return false;                            /* no limit published, or not enough stack for the handler */

	WRITE_ONCE(c->vrec.virq_ip, regs->ip);       /* where we interrupted the kernelet */
	WRITE_ONCE(c->vrec.irq_off, 1);              /* mask, as hardware clears IF when it takes an interrupt */
	regs->ip = (unsigned long)c->inst->entry->virq_entry;   /* return there instead */
	return true;
}
```

The redirect is refused when interrupts are masked or when the task's kernelet stack has too little room. vOSTD publishes each task's stack limit at every task switch. The endovisor requires 32 KiB below the interrupted stack pointer (`KLET_UPCALL_HEADROOM`): 16 KiB for the upcall and the callbacks it runs, and 16 KiB reserved for Linux, which runs on whatever stack it interrupts until it switches to its interrupt stack, runs its scheduler there when it preempts the carrier on the way out of an interrupt, and runs the whole handler of a kernel-mode exception there.

## The upcall

When the endovisor redirects a virtual interrupt, the carrier resumes kernelet code at the **upcall** stub. If Linux also wants the processor, the [host yield stub](sharing-a-processor-politely.md) can run first.

The stub, in vOSTD's assembly, saves everything on the *current task's* kernelet stack, calls a Rust function, and returns to the interrupted instruction. It is assembly because it is entered between two arbitrary instructions and must put every general register and the flags back exactly.

Two build settings keep the stub short. The kernelet is built without vector instructions, so there is no vector state to save. The kernelet, like Linux, is compiled without a red zone, the 128 bytes below the stack pointer that user-mode code may use without moving it, so the stub may push below the interrupted `rsp`.

The excerpt is in Intel syntax, destination first, as Rust's `global_asm!` has it; the [stack switch](two-stacks.md#the-switch) was in AT&T syntax, the GNU assembler's default, source first.

*Simplified from `vostd/src/vcpu.rs`: `klet_virq_entry`, `klet_virq_body`.*

```asm
klet_virq_entry:
    lea rsp, [rsp - 8]       ; a slot for the interrupted instruction pointer (lea, not sub: sub would change the flags)
    pushfq                   ; the flags, exactly as the interrupted code left them
    cld                      ; Rust requires the direction flag clear
    push rax ... push r15    ; every general register but rsp
    mov rbp, rsp
    and rsp, -16             ; align for the call
    call klet_virq_body      ; returns the instruction pointer to resume at
    mov rsp, rbp
    mov [rsp + 128], rax     ; into the slot: 15 registers and the flags (128 bytes) above rsp
    pop r15 ... pop rax
    popfq
    ret                      ; to the interrupted instruction
```

```rust
extern "C" fn klet_virq_body() -> u64 {
    let rec = vrec();
    let ip = unsafe { read_volatile(rec.virq_ip.get()) } as usize;   // copied to this frame first: the record's field may be reused
    assert!(IMAGE_TEXT_LO <= ip && ip < IMAGE_TEXT_HI);   // never resume at an address the host made up

    run_handlers(rec, PrivilegeLevel::Kernel);

    crate::task::preempt::cpu_local::unmask_without_delivery();
    ip as u64
}

fn run_handlers(rec: &VcpuRec, interrupted: PrivilegeLevel) {
    loop {
        let pending = rec.pending.swap(0, Ordering::AcqRel);
        if pending == 0 { break; }
        if pending & VIRQ_TICK != 0 {
            let user = rec.user_ticks.swap(0, Ordering::AcqRel);
            let kernel = rec.kernel_ticks.swap(0, Ordering::AcqRel);
            // Each batch runs the timer callbacks in its interrupted mode.
            let deliver = |samples, mode| crate::irq::enter(|| {
                crate::timer::call_timer_callback_functions(samples);
                crate::irq::finish_tick();
            }, mode);
            if user != 0 { deliver(user, PrivilegeLevel::User); }
            if kernel != 0 { deliver(kernel, PrivilegeLevel::Kernel); }
            if user == 0 && kernel == 0 { deliver(0, interrupted); }
        }
        if pending & VIRQ_CONSOLE != 0 { crate::irq::enter(crate::console::notify_input, interrupted); }
        if pending & (VIRQ_KICK | VIRQ_LINES) != 0 { cpu_local::set_need_preempt(); }
    }
}
```

The check against the image's text range catches a bug in the endovisor's bookkeeping, so that a wrong address stops the kernelet instead of being jumped to. The host is trusted, so this is not a defense against it.

## Guest scheduling points

A timer handler can request a task switch, but the upcall always returns to the interrupted kernel instruction. Even if a tick arrives between looking up the vCPU record and incrementing its guard count, the increment still applies to that vCPU. Linux can move the carrier to a different physical CPU without changing the record.

Like OSTD, vOSTD checks for preemption before entering user mode and at explicit scheduling points in guest kernel code. A long kernel loop must provide such a point if it wants other tasks on the same vCPU to run. A timer can still run callbacks during the loop.

The scheduler drains pending interrupts before inspecting the run queue. It clears `need_preempt` under the queue lock once it has considered the runnable tasks. If a wakeup cancels a park before that decision, the request stays set. A KICK delivered after the queue unlock can set the bit again. The vCPU [checks it before sleeping](tasks-and-virtual-cpus.md#idling).

## Interrupts off, and guards

Two separate fields in the record stand for the two ways a kernel defers work. As on a machine, masking interrupts holds off the handler, and a preemption guard holds off only the task switch.
See [vCPU-local state](../vostd/vcpu-local-state.md#how-do-the-two-guest-guards-work) for how image ABI 11 represents nested IRQ guards and explicit masking in one word.

- `irq_off` is the virtual interrupt flag, inverted. vOSTD sets it where OSTD's interrupts-off guard, `irq::disable_local()`, would clear the processor's flag, and clears it when the guard drops; the endovisor sets it when it redirects into the upcall, and the upcall clears it at the end. While it is set, the endovisor cannot redirect another upcall.
- The **guard count**, the low bits of `preempt_info`, is how many preemption guards are held, counting spin locks that disable preemption; a lock that disables interrupts sets `irq_off` instead. What a guard *means* is that no task switch happens on this virtual CPU while it is held. An explicit `might_preempt` check sees the guard count and leaves the request pending. Dropping the guard does not schedule.

`irq_off` has two writers, both on the same virtual CPU. The endovisor writes a 1 only when it finds a 0, only from an interrupt on the carrier's own processor, so the two writers never run at once, and the upcall it diverts into always clears that 1 again before the interrupted code resumes.

The guard word is updated only by its own virtual CPU, with single read-modify-write instructions (`add`, `sub`, `and`, `or`), because the guard count shares its word with the need-preempt bit, which the upcall's handlers set. If a guard's increment compiled to a load, an add and a store, an upcall could land between the load and the store, and the store would erase the need-preempt bit the upcall had just set; a single `add` to memory cannot be split by an interrupt.

For example, an ordinary spin lock keeps the current task on this vCPU, but its timer callback can still run. If both use the same lock, the interrupted task cannot unlock until the callback returns, and the callback cannot return until the task unlocks. Use `lock.disable_irq().lock()` on the interrupted path for data shared with a local interrupt handler. vOSTD also masks IRQs around multi-instruction CPU-local copies to avoid torn reads.

## Delivery when interrupts are unmasked

When the outermost interrupts-off guard drops, vOSTD runs the handlers for pending bits before clearing the mask, even if a preemption guard is still held. Only the upcall checks the stack's headroom. This path runs the same handlers as a function call on whatever stack the task is on. A bit raised after the last check stays pending for the next delivery opportunity.

*Simplified from `vostd/src/task/preempt/cpu_local.rs`: `irq_unmask`.*

```rust
pub(crate) fn irq_unmask() {
    vcpu::deliver_pending_no_switch();
    unmask_without_delivery();
}
```

## Delivery on the return from user mode

When the watch interrupts guest userspace, the endovisor saves the tenant's registers and returns `KLET_RUN_USER_EVENT` from `user_run`. If it finds an event before the tenant enters userspace, it returns `KLET_RUN_KERNEL_EVENT`. In both cases vOSTD drains the pending events before releasing the guard that protects the saved user context.

With virtual interrupts unmasked, vOSTD calls `on_user_interrupt` before `has_kernel_event`. Asterinas can schedule a worker here to queue a timer signal. When the interrupted thread resumes, it checks for that signal before running another user instruction. Kernels that save user registers only after `execute` returns can leave this hook empty.

Before [entering user mode again](into-user-mode-and-back.md), vOSTD checks `might_preempt` with virtual interrupts enabled. A CPU-bound application can therefore lose its time slice even if it never issues a system call. The check precedes `pre_user_run`, where the scheduler test kernel loads the selected thread's floating-point state.

Neither the flag nor the bit can be lost in a race. The [exit loop](carrier-hooks.md#the-patch-hunk-by-hunk) preserves a flag set while the hook is already running. `user_run` publishes `KLET_USER` and then reads `pending`, while `klet_virq_raise` sets the bit and then reads the state; as with idling, one of the two always sees the other, so a bit raised just as the carrier leaves is never stranded.

## The kick's interrupt

A kick to kernelet code on another processor makes that processor's watch timer fire at once, through an inter-processor interrupt, instead of waiting up to a millisecond for its next tick. The endovisor sends it with [`smp_call_function_single()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/smp.c), which runs a function on a named processor, in interrupt context there, through an inter-processor interrupt; the last argument, 0, means the caller does not wait. The function it runs there cannot redirect anything itself, because that kind of interrupt does not publish the interrupted registers; what it can do is restart the watch timer with zero delay (`klet_watch_fire_now`), so that the timer interrupt, whose callback does see the registers, arrives as soon as the cross-processor call returns, and delivers the kick:

*Simplified from `endovisor/sched.c`: `klet_kick_remote`, `klet_kick_ipi`.*

```c
void klet_kick_remote(struct klet_carrier *c)
{
	if (c->state != KLET_RUNNING || c->depth != 0 || !klet_task_on_cpu(c->task))
		return;                                 /* not in kernelet code on a processor: the bit will be found */
	smp_call_function_single(task_cpu(c->task), klet_kick_ipi, c, 0);
}

static void klet_kick_ipi(void *arg)            /* runs in interrupt context on that processor */
{
	struct klet_carrier *c = arg;
	if (current->carrier_hooks == &c->hooks)          /* still the same carrier there? */
		klet_watch_fire_now();                  /* then make the watch timer fire, and it will redirect */
}
```

A requested firing is not a tick, unless the period it cut short has already run out: the callback raises no TICK for it, and puts the timer back on the expiry of the period it cut short, so a kick neither raises an extra tick nor delays the next one.

A kick whose bit is already set does nothing at all, so a thousand kicks before the bit is taken cost one delivery.

## When a bit is delivered

vOSTD handles pending bits in an upcall, when it unmasks virtual interrupts, on return from user mode or `vcpu_idle`, and at the start of a scheduling decision. The first of these paths to run takes the bit. Even when a pending KICK prevents sleep, `vcpu_idle` returns with a TICK so that timer callbacks can check their deadlines.

The watch period is a polling interval. Linux can delay the timer interrupt or keep the carrier off the processor, so the period gives no upper bound on delivery time.

```mermaid
flowchart TB
    t["watch timer fires<br/>(interrupt context)"] --> raise["set TICK in the record<br/>(unless a kick's firing);<br/>flag the carrier if in user mode"]
    raise --> where{"what was interrupted?"}
    where -- "user mode" --> flag["resume hook saves user context,<br/>vOSTD handles events,<br/>vOSTD checks before user entry"]
    where -- "kernelet code, virtual IRQs enabled,<br/>stack to spare" --> redir["saved ip := virq_entry<br/>irq_off := 1"]
    where -- "virtual IRQs masked, too little stack,<br/>a service, Linux, or no registers" --> pend["leave the bit pending"]
    redir --> stub["virq_entry: push all,<br/>klet_virq_body"]
    stub --> h["TICK: timer callbacks;<br/>KICK: set need-preempt"]
    h --> ret["irq_off := 0<br/>restore registers and resume the same kernel task"]
    pend --> later["delivered at unmask,<br/>return from user mode or idle,<br/>the next decision or firing"]
```

<div class="recap">

**Recap.** The watch timer raises TICK and `vcpu_kick` raises KICK. The endovisor can redirect guest kernel code to an upcall when virtual interrupts are enabled and the stack has room. The upcall runs the handlers and resumes the interrupted task. A request to switch tasks waits for a guest scheduling point, including the next entry into user mode. Linux schedules the carrier independently.

</div>
