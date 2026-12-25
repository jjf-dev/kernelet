# Carrier hooks and patch overview

Left alone, Linux answers a tenant's system calls itself. A kernelet's user program runs in user mode on a real processor. When it executes `syscall`, the processor jumps into whatever the hardware's system-call entry register points at, and on a Linux machine that is Linux's entry code. Linux would then look the call number up in its own table and run `write`. Nothing in the hundred-line kernel would ever hear of it.

So the design needs a way to **hand a system call to a kernelet before Linux handles it**. It also needs, for reasons this chapter builds up to, a way to **run kernelet code just before one of its tasks enters user mode**, whatever brought the task into the kernel. A third case arises when an interrupt hits the guest kernel itself. Linux must be able to schedule another task even if the guest never returns to user mode.

To Linux, a carrier is a task with one new field: a pointer to its **carrier event hooks**, a table of four functions. A **carrier** is a Linux task that carries one of a sandbox's virtual CPUs: it runs the kernelet's code and enters user mode for it (see [the introductory word table](../introduction/why-a-kernel-of-your-own.md#the-words) and [how the runtime creates a carrier](the-endovisor-uapi.md#the-holder-runtime)).

The endovisor implements all four hooks.
It embeds the table in the carrier record and finds the record from the table's address when Linux calls a hook.
The syscall, user fault and resume hooks concern user mode. The [guest return check](../endovisor/carrier-scheduling.md#our-approach-add-a-scheduling-point-on-interrupt-return)
covers a different case, when a physical interrupt returns directly to guest kernel code.

## Where Linux can be hooked

<div class="background">

**Linux: tasks and the entry path.** Linux's unit of execution is the **task** ([`struct task_struct`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/sched.h#L778)); a thread is a task, a single-threaded process is a task.

While a task is in the kernel, its user registers sit in `pt_regs`. When a task enters the kernel from user mode, the entry code saves the user registers at the top of the task's kernel stack in a structure called [`pt_regs`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/ptrace.h#L103), and restores them from there on the way back. To change what a task does when it returns to user mode, change its `pt_regs`.

On x86-64, the architecture-specific syscall entry code passes control to Linux's **generic entry layer**. In the Linux 6.16 tree with the rseq backport, `kernel/entry/syscall-common.c` handles syscall entry. When a task has pending *syscall work* beyond the carrier bit, `syscall_trace_enter()` runs Syscall User Dispatch, `ptrace` and `seccomp` in order. Any of them can intercept the call before Linux dispatches it. On return to user mode, `kernel/entry/common.c` processes work such as signals and rescheduling before restoring `pt_regs`.

</div>

Linux thus already has three stages that can intercept a system call. All three are controlled from user space, and none lets kernel code *answer* a call. The syscall hook is a fourth stage that does, and the resume hook is its counterpart on the way out.

## System calls and returns to user mode

**On the way in.** The hook answers the question the chapter opened with: the tenant made a system call, so give it to the kernelet. It runs last among the interceptors, and if the kernelet answers the call, Linux's table is skipped.

```mermaid
flowchart TB
    u["user program<br/>executes syscall"] --> e["entry assembly<br/>saves pt_regs"]
    e --> w{"any syscall<br/>work bit set?"}
    w -- no --> t["Linux's<br/>system-call table"]
    w -- yes --> only{"only the<br/>KERNELET bit?"}
    only -- yes --> h{"on_syscall handled<br/>the call?"}
    only -- no --> s["syscall_trace_enter:<br/>dispatch, ptrace, seccomp"]
    s --> g{"the KERNELET<br/>bit set?"}
    g -- no --> t
    g -- yes --> h
    h -- no --> a["finish entry and audit"] --> t
    h -- yes --> x["Linux's system-call<br/>table is skipped"]
```

**On the way out.** A system call is the only reason a tenant *asks* for its kernel, but it is not the only reason the kernel must run before the tenant does. Three more appear in later chapters:

- *A carrier has just been created.* It is a fresh Linux task heading for user mode, and nothing of the kernelet has run on it yet. The kernelet must boot, build the tenant's address space and choose the registers the task will enter user mode with, all before that first entry, and there has been no system call to hook.
- *The tenant has faulted.* It executed an instruction it may not, or touched a page that is not mapped. Linux handles the exception and, as for every process, turns it into a signal to deliver on the way back to user mode. The kernelet must take that exception for itself before Linux delivers the signal.
- *Someone else wants the kernelet.* A timer fired, or another virtual CPU has a task for this one, while the carrier is in user mode. It must be brought into the kernel and then into kernelet code before it continues.

In every case the task is inside the kernel, on its way back to user mode, and someone has set a flag saying there is work to do before it gets there. Linux already has exactly that moment: the exit loop, which runs whenever a task with pending work is about to return to user mode. The way-out hook is placed at its top. The job it gives the kernelet is the same every time: *the tenant is about to run; find out why you were called, and run kernelet code first if there is any to run.*

```mermaid
flowchart TB
    p{"work pending?<br/>(a signal, a flag,<br/>a reschedule)"} -- no --> back["restore pt_regs,<br/>return to user mode"]
    p -- yes --> loop[exit_to_user_mode_loop]
    loop --> r{"a carrier?<br/>(current->carrier_hooks)"}
    r -- yes --> h["the task's hooks:<br/>on_resume(regs)"]
    h --> sig[signals, reschedule]
    r -- no --> sig
    sig --> p
```

## The patch, hunk by hunk

**A table of hooks and a pointer per task.** The header defines four function pointers. Each `task_struct` points to its table or stores a null pointer to skip the callbacks. Linux handles its native rseq requests independently of these hooks.

*Simplified from the Linux patches in `linux/patches/` — `carrier_event_hooks`.*

```c
/* include/linux/kernelet.h (new) */
struct carrier_event_hooks {
	// Record a delegated user fault for the resume hook.
	bool (*on_user_fault)(unsigned long address, unsigned long error_code);

	/* Called on syscall entry, after any seccomp checks, for a system call
	 * issued by a carrier's user mode; regs hold the number and the
	 * arguments. Returns true if the kernelet serviced the call: regs then
	 * hold what the task returns to user mode with, return value included,
	 * and Linux's own dispatch is skipped. Returns false to let Linux
	 * dispatch the call as for any other task. */
	bool (*on_syscall)(struct pt_regs *regs);

	/* Called from exit_to_user_mode_loop(), after the TIF_NOTIFY_RESUME
	 * work and before signals are delivered, whenever a carrier is about
	 * to return to user mode with exit work pending: for a reason of the
	 * kernelet's own (a carrier's first entry, a tenant's fault, a virtual
	 * interrupt) or for one of Linux's (a reschedule, a signal). No reason
	 * is passed, and several may be pending at once: whoever requested the
	 * call recorded why in the endovisor's record for the task, and the
	 * hook reads it there. The loop may call it more than once on one
	 * return.
	 *
	 * Runs in process context with no lock held; it may sleep, and may run
	 * kernelet code for as long as it likes. It may rewrite regs, which are
	 * what the task returns to user mode with, and must leave them alone
	 * when it has nothing to do. */
	void (*on_resume)(struct pt_regs *regs);
	// Check the interrupted frame with hardware interrupts disabled.
	enum kernelet_irq_action (*on_kernel_return)(struct pt_regs *regs, unsigned long deny_mask);
};

/* include/linux/sched.h, inside struct task_struct */
	struct carrier_event_hooks	*carrier_hooks;	/* NULL for every ordinary task */
```

**One bit of syscall work.** A carrier sets `SYSCALL_WORK_KERNELET`. When it is the only bit set, `syscall_enter_from_user_mode_work()` calls `on_syscall()` directly. A handled call returns `-1` to the Linux dispatcher. If the hook declines the call, Linux passes a zero work mask to `syscall_trace_enter()` so it can reread the syscall number and run audit without invoking the hook again. See `linux/patches/kernelet/0005-carrier-only-entry.patch`.

**The syscall hook with other work pending.** If any other bit is set, Linux passes the original work mask to `syscall_trace_enter()`. The hook runs there after seccomp.

*Simplified from `linux/patches/kernelet/0001-carrier-hooks.patch`: `SYSCALL_WORK_KERNELET`.*

```c
// kernel/entry/syscall-common.c, syscall_trace_enter()
	if (work & SYSCALL_WORK_KERNELET) {
		if (current->carrier_hooks->on_syscall(regs))
			return -1L;
	}
```

Returning `-1` from this function is Linux's existing convention for "an earlier stage has answered this call; do not dispatch it", and [`do_syscall_64()`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/entry/common.c#L76) then skips the table.

**Seccomp comes first.** Because the hook is placed *after* seccomp, the filter a sandbox was started with runs on every one of the tenant's system calls *before* the kernelet sees them. That is a tool for the [kernelet runtime](the-endovisor-uapi.md#the-holder-runtime), the host program that creates sandboxes, with a sharp edge. A filter that allows a call lets the kernelet serve it. One that returns an error answers the call in Linux, and the kernelet never hears of it. One that kills ends a carrier, and with it, by the endovisor's rule that a lost carrier kills its sandbox, the whole sandbox. A filter for a sandbox therefore bounds what the tenant may ask of its *kernelet*, and must be written for that, not copied from a host process.

The holder installs a filter only in one boot of `make -C poc probe`, which checks that a killing filter ends the sandbox.

**The resume hook.** The patch's second call is on the way out. A task reaches `exit_to_user_mode_loop()` only when it has exit work pending, and the hook sits at the top of that loop, after interrupts are enabled and before Linux delivers signals. The loop, and the flag that most often sends a task into it, are Linux's own:

<div class="background">

**Linux: the exit work flags and `TIF_NOTIFY_RESUME`.** A task carries a word of *thread flags*, and a few of them mean "do something before this task next returns to user mode": `TIF_SIGPENDING` (a signal to deliver), `TIF_NEED_RESCHED` (the scheduler wants the processor back), and [`TIF_NOTIFY_RESUME`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/include/asm/thread_info.h#L87), the general-purpose one, which stands for any other deferred work. The entry layer tests the whole set at once ([`EXIT_TO_USER_MODE_WORK`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/entry-common.h#L65)) and enters `exit_to_user_mode_loop()` only if one of them is set.

`TIF_NOTIFY_RESUME` stands for deferred work, run by `resume_user_mode_work()`, which clears the flag first. It is set by [`set_notify_resume()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/resume_user_mode.h#L21), and by [`task_work_add()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/task_work.c#L54), which queues a function for a task to run on its own way out to user mode. The flag's work, [`resume_user_mode_work()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/resume_user_mode.h#L41), clears the flag, runs the queued task work, reclaims memory for a control group over its high limit, throttles block I/O if the task owes some, and tells a restartable sequence that it was interrupted. That it clears the flag *first* is what the excerpt below depends on.

</div>

The hook, with Linux's own work for that flag placed before it:

*Simplified from `linux/patches/kernelet/0001-carrier-hooks.patch`: `resume_user_mode_work`.*

```c
/* kernel/entry/common.c, exit_to_user_mode_loop() */
		if (unlikely(current->carrier_hooks)) {
			if (ti_work & _TIF_NOTIFY_RESUME) {          /* Linux's own notify-resume work first, since it clears the flag: */
				resume_user_mode_work(regs);             /* a flag set while the hook runs then survives to the loop's */
				ti_work &= ~_TIF_NOTIFY_RESUME;          /* next look at the flags, and the hook runs again */
			}
			current->carrier_hooks->on_resume(regs);
		}
```

Linux's own notify-resume work goes first because its first act is to clear the flag that requested it. Run after the hook, it would clear a request the endovisor made from another processor while the hook was looking elsewhere, and the carrier would enter user mode with that request pending.

The hook runs before signal delivery so that the kernelet can take a tenant's exceptions away from Linux, when the round trip into user mode is built.

**The interrupt return hook.** After the outermost hardware interrupt, `irqentry_exit()` in `kernel/entry/common.c` calls `on_kernel_return` with local interrupts disabled when the interrupted frame had interrupts enabled and the preemption count is zero. The hook cannot sleep. It returns `KERNELET_IRQ_HOST` for an ordinary Linux frame or after redirecting a terminating carrier to its exit stub. For a guest frame it uses Linux's `deny_mask` to identify work that prevents a time slice extension. If a reschedule remains pending, the hook retires any grant and returns `KERNELET_IRQ_SCHEDULE`. Linux calls `preempt_schedule_irq()` and checks the frame again, even if it selected the same carrier. Otherwise `KERNELET_IRQ_RESUME` resumes guest execution. See [carrier scheduling](../endovisor/carrier-scheduling.md) for the eligibility and handback rules.

**The user fault hook.** The x86 fault path offers a [delegated user fault](tenant-memory-on-linux-page-tables.md#faults) to `on_user_fault` before looking up a VMA. The endovisor records it for the resume hook. Tenant forks create guest tasks. Linux rejects `copy_mm` on a delegated mm, including attempts to share the address space.

**Address-space helpers.** `kernelet_mm_alloc` creates an empty address space with a chosen owner. `kernelet_switch_mm` makes the calling task run in a different address space. The [memory chapter](tenant-memory-on-linux-page-tables.md) describes how Linux maintains the two page table roots.

**Additional exports.** The endovisor checks `kernelet_delegation_supported` before accepting images and calls `flush_tlb_mm_range` for synchronous invalidation. The [image loader](the-kernelet-abi.md) uses `set_memory_rox`, `set_memory_ro`, `set_memory_rw` and `modules_disabled`. Linux still exports `kernel_clone` for the earlier carrier implementation.

**A configuration option.** `CONFIG_KERNELET` enables the carrier hooks on x86-64 with generic entry and preemption support. It selects `CONFIG_PREEMPT_NOTIFIERS` so the endovisor can track actual carrier switches. The supplied kernel also enables the rseq extension timer.

**A precondition.** The kernel must be built without the legacy *vsyscall* page (`CONFIG_X86_VSYSCALL_EMULATION` unset). A program that jumps to that page's fixed address gets three system calls answered by Linux's own page-fault handler, without ever reaching the entry path, so the syscall hook would never see them. The module refuses to load on a kernel built with it.

## What the patch does not do

The carrier hooks leave task selection to Linux. An ordinary task has a null `carrier_hooks` pointer and follows Linux's normal entry and return paths. The upstream rseq backport also supplies Linux's native user interface. Kernelet uses its own service for guest handback. This avoids exposing a guest pointer to Linux's user-space rseq code.

<div class="recap">

**Recap.** Linux calls `on_syscall` after seccomp and `on_resume` before returning to user mode with pending work. `on_kernel_return` checks for termination, scheduling and virtual interrupts before resuming guest kernel code. `on_user_fault` records a tenant page fault for delivery through `on_resume`.

</div>
