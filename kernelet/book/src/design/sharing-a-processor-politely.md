# Sharing a processor politely

Linux decides when a carrier runs. The kernelet decides which guest task runs on that carrier. This chapter explains how Linux regains a processor even when the guest stays in kernel code, what happens when Linux preempts a lock holder, and how a waiting virtual CPU can help the lock holder run again.

## Problem 1: a Linux that does not preempt kernel code

<div class="background">

**Linux: preemption models.** Linux's *preemption models* differ in when a task that should give way does so. Linux decides *that* a task should give way by setting a flag on it, `need_resched`, which the scheduler does at a timer tick when the task's slice is used up, or when a task with a better claim wakes; the models differ in when the flag is acted on. A kernel is built with one of several models; one built with the full model and the option `PREEMPT_DYNAMIC`, as this book's is, can be switched at boot to `none`, `voluntary` or `full` with the parameter `preempt=`. Under *full* a task running kernel code can be rescheduled at almost any instruction, on return from an interrupt. Under *voluntary* and *none*, common on servers, a task in kernel mode keeps its processor until it sleeps, returns to user mode, or reaches one of the many places where Linux's own code calls [`cond_resched()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/sched.h#L2063), the voluntary preemption point.

</div>

Under `preempt=none` or `preempt=voluntary`, returning from a timer interrupt can take a carrier straight back to a busy loop in the kernelet. The loop runs in Linux kernel mode and can continue indefinitely without reaching a Linux scheduling point.

The remedy is for the watch timer to do what a call to `cond_resched()` would: give the processor up on the kernelet's behalf when Linux wants it. Under `preempt=full`, Linux reschedules by itself on the way out of the interrupt.

Under `none` and `voluntary`, the endovisor supplies a **yield stub** when Linux has set `need_resched`. The timer points the interrupted frame at the stub by rewriting the frame's instruction pointer, as it does for the upcall.

The stub fits where the upcall does not. The upcall needs 32 KiB left on the stack, 16 KiB for its own frames and 16 KiB reserved for a Linux interrupt on the same stack. The stub needs a few dozen words, the slot it reserves, the sixteen words it pushes and one small C frame, and the reschedule itself runs on the Linux stack. Nothing checks for those few words; running out halts the host on a double fault, as [Two stacks](two-stacks.md#where-the-stacks-come-from) explains.

The watch callback does this after the [upcall decision](virtual-interrupts.md#the-upcall). It saves the upcall's entry address if it redirected the frame, or the interrupted instruction otherwise. The stub can therefore run even when the kernelet masks virtual interrupts.

*Simplified from `endovisor/watch.c`: `klet_watch_fn`.*

```c
	if (need_resched() && !preempt_model_preemptible()) {
		WRITE_ONCE(c->yield_ip, regs->ip);
		regs->ip = (unsigned long)klet_yield_stub;
	}
```

The stub saves every register and the flags on the kernelet stack, as the upcall does, then hops to the Linux stack exactly like a service call and reschedules there:

*Simplified from `endovisor/switch.S` and `endovisor/watch.c`: `klet_yield_stub`, `klet_yield_linux_sp`, `klet_yield_body`.*

```asm
klet_yield_stub:
	leaq	-8(%rsp), %rsp    /* a slot for the return address; lea, not sub, which would change the flags */
	pushfq
	cld
	pushq	%rax ... pushq %r15
	movq	%rsp, %rbp
	andq	$-16, %rsp
	call	klet_yield_linux_sp
	movq	%rax, %rsp
	andq	$-16, %rsp
	call	klet_yield_body   /* 0: the kernelet died meanwhile; else the ip to resume at */
	movq	%rbp, %rsp
	testq	%rax, %rax
	jz	klet_exit_stub
	movq	%rax, 128(%rsp)   /* into the slot */
	popq	%r15 ... popq %rax
	popfq
	ret
```

```c
unsigned long klet_yield_body(void)
{
	struct klet_carrier *c = klet_current_carrier();

	cond_resched();
	if (READ_ONCE(c->inst->dying) || READ_ONCE(c->inst->stopped) ||
	    klet_evict_on_fatal_signal(c))
		return 0;
	return READ_ONCE(c->yield_ip);
}
```

The stub never returns into a kernelet that died while the carrier was away. On a stop or fatal signal, `klet_exit_stub` abandons the kernelet stack and returns to Linux. The timer checks for a reschedule every millisecond while the carrier runs kernelet code. Interrupt delays and time spent in Linux services can extend that interval.

The test `make -C poc yield` shows the remedy working. The test kernel in `poc/kernels/yield/src/lib.rs` computes for seconds under a preemption guard. The test runs it under `none`, `voluntary` and `full`, with a competing host process pinned to the same processor. The competitor prints a progress line about every 250 ms. The test checks that the longest gap is under a second and that only the first two models use the stub.

The test also checks that the interruptions lose no register. A checksum the kernel computes over a long run in ten live variables must equal a user-space reference in all three runs.

## Problem 2: a lock holder loses its processor

If Linux preempts a carrier while the kernelet task on it holds a spin lock, every other virtual CPU that wants that lock spins until Linux runs the first one again, which may be a whole time slice later. This is *lock-holder preemption*. The same delay can affect work waiting for a virtual interrupt handler that Linux has preempted.

Linux schedules one carrier per vCPU. The guest scheduler chooses which guest task runs on that vCPU. Keeping a task on a vCPU is enough to protect a guest CPU-local reference against task migration. It does not require keeping that vCPU on a physical CPU.

| Guest state | Can a virtual IRQ handler run? | Can the guest scheduler switch tasks? | Can Linux preempt the carrier? |
|---|---|---|---|
| Guest user code | Yes, via a return to vOSTD | Before reentering user mode | Yes |
| Ordinary guest kernel code | Yes | Only at explicit scheduling points | Yes |
| Guest preemption guard, including an ordinary spin lock | Yes | No | Yes |
| Local virtual IRQs masked, with or without a preemption guard | No | No | Yes |
| Inside a virtual IRQ handler | No nested handler | No | Yes |

Here “Yes” in the last column means the guest places no restriction on Linux. Under `none` and `voluntary` the stub in Problem 1 supplies the scheduling point when the watch can redirect the carrier.

A timer interrupt can end a user thread's slice even when it never makes a system call. In guest kernel code the same interrupt runs its callbacks and returns to the interrupted task. This follows OSTD's scheduling model. A kernel loop without scheduling points can delay its peers on the same vCPU, even while Linux continues to schedule other carriers.

`make -C poc sched-preempt` queues a peer on the lock holder's vCPU and runs one Linux competitor on each CPU. It checks that Linux takes the carrier off CPU with virtual IRQs masked, inside a deliberately long timer callback and while only the lock is held. The guest peer stays queued through unlock and another timer tick. It runs at the next explicit preemption check.

## The backstop: do not spin on an absent lock holder

A spin lock that keeps failing may be waiting for a lock holder that is off its processor: after Linux preempts its carrier, or while the lock holder's carrier is in a service it called under the lock, asleep or preempted. After a thousand failed attempts the lock says so with the service `vcpu_on_spin`, and keeps spinning.

<div class="background">

**Linux: `yield_to()`.** [`yield_to()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/sched/syscalls.c#L1468) asks the scheduler to run a named runnable task next in place of the caller, a hint the scheduler may decline. With the scheduler's default features it pushes the caller's deadline back, if other tasks share its run queue, and reschedules; it does not make Linux pick the named task. Its second argument says whether to reschedule the named task's processor as well; KVM passes true. So with the argument false, the call only gives up the caller's own turn.

</div>

The endovisor answers the hint with a directed yield in the shape of KVM's, kept cheap. It applies a limit of one call per jiffy, Linux's own scheduler tick (4 ms in this build, HZ=250), per virtual CPU. It picks the first sibling carrier of the same sandbox that is runnable but not running and passes it to `yield_to()` with the second argument false.

*Simplified from `vostd/src/sync/spin.rs`: `acquire_lock`.*

```rust
fn acquire_lock(&self) {
    let mut spins: u32 = 0;
    while !self.try_acquire_lock() {
        core::hint::spin_loop();
        spins += 1;
        if spins == SPINS_BEFORE_ON_SPIN {       // 1000
            spins = 0;
            crate::vcpu::on_spin();              // "my lock holder may not be running"
        }
    }
}
```

The lock is correct without the service: whether or not the endovisor finds a sibling to run, the loop goes on trying. A lock holder asleep in a service is not runnable, so for it the hint finds nothing.

<div class="recap">

**Recap.** On a Linux that does not preempt kernel code, the watch timer gives the processor up for a carrier that Linux wants, through a yield stub that saves everything, reschedules on the Linux stack, and resumes the kernelet exactly where it was. A guest preemption guard delays a guest task switch. Linux can still preempt the carrier. A waiter that spins too long tells the endovisor, which can ask Linux to run a sibling with `yield_to`.

</div>
