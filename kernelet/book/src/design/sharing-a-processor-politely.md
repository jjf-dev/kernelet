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

## Why defer a host preemption?

Suppose a lock holder needs another 12 µs to unlock. Switching it out now can leave a waiter on another CPU spinning for milliseconds. Letting it finish can release the waiter before Linux runs a competing task. The competing task pays those 12 µs plus the cost of handing the CPU back.

A [completion window](../endovisor/completion-windows.md) gives Linux that choice when it is about to preempt the carrier. This optional policy applies only while the carrier still has the CPU. The kernel in this checkout uses the ordinary scheduling path described above. The experiments below use a separate implementation.

**Why decide on interrupt return?** A lock acquisition usually has no competing host task to delay. Updating Linux's preemption count on every outermost guest guard would charge every critical section. At interrupt return, Linux already knows whether it wants to schedule. The endovisor can also see when it has just redirected a [virtual interrupt](virtual-interrupts.md#the-upcall). Linux can preempt the carrier before the first upcall instruction, so waiting for the callback to mark itself active would leave a gap.

**Why use the guard count?** vOSTD takes a preemption guard before trying to acquire an ordinary spin lock. A task can hold lock A while waiting for lock B, or use a guard to protect CPU-local data without acquiring any lock. The guard count covers holders, waiters and CPU-local accesses alike. Using it lets the host recognize a critical section without tracking the owner of each lock or requiring each synchronization primitive to describe itself to Linux.

**What if the carrier is spinning?** If the holder is running on another CPU, the waiter may soon acquire the lock and finish. If the holder is off CPU, more spinning can delay competing work and spend the sandbox's budget. With two 50 µs grants available, two waiters could consume both before the holder needs one. Under the window policy, entering the existing `vcpu_on_spin` service ends an active grant and can help a descheduled sibling run. Returning early still consumes the full reservation.

**Why return early?** Suppose the outermost guard drops 12 µs into a 50 µs window. Keeping the remaining 38 µs could delay a Linux task and let the carrier take a new lock just before expiry. Returning the window lets Linux reconsider its pending request. One guard can span several locks, so this handoff can come later than the unlock that freed a waiter. If an upcall and a guard overlap, the same window covers both until the last one ends or the host revokes it. Linux can suspend and resume the carrier on its existing stack.

**Why enforce two limits?** The [threat model](../introduction/threat-model.md) allows the kernel proper to take a lock and loop forever in safe Rust. Even a correct vOSTD would never reach the release check. The host therefore needs its own deadline. A deadline alone would let four vCPUs each defer scheduling by 50 µs in the same millisecond. One budget shared by the sandbox bounds the sum even if the sandbox adds vCPUs. Linux's CPU controller accounts for CPU time, but a group can respect its share and still delay a competing task repeatedly as it wakes.

**Why can urgent work still get through?** Linux can skip sending a remote reschedule interrupt when it sees `need_resched` already set. A window deliberately leaves that flag set. The prototype publishes the active window under the run queue lock so that a CPU waking a higher scheduling class can still send the interrupt.

## Related work and design rationale

Suppose A holds a lock and B spins on it. While A runs, a few more microseconds may let it unlock. Once A loses its CPU, extending B's time cannot make A run. If B is next in a strict queue, preempting B can also stall everyone behind it after A unlocks. These three cases call for different decisions.

### Can the holder finish before a switch?

In *Towards Scalable Multiprocessor Virtual Machines* (VM 2004, §3), Uhlig et al. let the guest mark a critical section **before** attempting the lock. On a pending preemption the hypervisor sets a flag and allows a bounded delay. On release the guest yields if the flag is set. The hypervisor can force a switch and reduce future CPU time if the guest fails to yield. Their alternative infers safe points from user mode and idle execution. A Kernelet carrier can spend a long time in guest kernel code without holding any lock. The guard gives a narrower hint, with the same ambiguity between trying and holding.

In *Scaling Guest OS Critical Sections with eCS* (USENIX ATC 2018, §§3–5), Kashyap et al. include interrupt handlers and read-side critical sections as well as locks. The guest tracks sections that can survive a guest task switch separately, saving and restoring their count with the task. The hypervisor can give a marked vCPU an extra turn, then compensate other tasks locally. Kernelet can cover guards and redirected interrupts with vCPU state alone. Extending that scheme to a sleeping mutex holder would risk giving its replacement the extra time.

Local compensation deals with CPU share. It cannot undo a wakeup delay already paid on another CPU. With eight independent CPUs, one 50 µs grant per CPU could authorize 400 µs of aggregate delay at once. The [sandbox budget](../endovisor/completion-windows.md#budget-per-sandbox) bounds this sum at the cost of cross-CPU coordination. A separate decision on each CPU still determines whether a particular Linux wakeup can wait.

The Linux 7.0-rc7 documentation for restartable sequences describes how a user thread can request a slice extension. The kernel distinguishes a request from an actual grant, enforces a timer and revokes the grant on system call entry. Linux resumes a carrier in guest kernel code without returning to user space. Kernelet needs the analogous checks at interrupt return and host service entry. Merely cancelling the timer on service entry can leave a pending reschedule unattended.

### What can a waiter do after a switch?

eCS also sends information in the other direction. A guest can use physical CPU load to decide whether to keep spinning. KVM exposes a preempted-vCPU indication through `MSR_KVM_STEAL_TIME` and tries a directed yield through `kvm_vcpu_on_spin` when it observes spinning. In *APLE: Addressing Lock Holder Preemption Problem with High Efficiency*, Shan et al. adjust how long to spin by weighing wasted spinning against unnecessary vCPU switches. In Kernelet a short wait can end before a host call would return. A prolonged wait can justify the existing `vcpu_on_spin` call. The threshold for making that call need not determine when a waiter stops qualifying for extra CPU time.

In *Preemptable Ticket Spinlocks* (VEE 2013), Ouyang and Lange allow a waiter to acquire out of ticket order after a timeout related to its position. This addresses a different stall. If B is the designated successor and gets preempted, C cannot use a free lock. Kernelet's ordinary spin lock has no designated successor. C can already win the next compare-and-exchange. B can still suffer starvation, so aggregate throughput alone can hide a regression.

### Which work merits a delay?

Consider a window of length *W* and a holder with *R* of uninterrupted work left. In a simple model with no other interruptions, if *R ≤ W*, the lock can become available one host scheduling delay earlier at a cost of about *R* to the competing host task. If *R > W*, the competitor waits *W* and the holder can still lose the CPU with the lock held. A random preemption is more likely to land in a long section than in a short one. For example, 99 sections of 1 µs and one of 100 µs put 100 of 199 busy microseconds in the long section. For a preemption uniformly distributed over those 199 µs, a 10 µs window suffices throughout the 99 short sections and only in the last 10 µs of the long one. The chance of finishing is about 55%.

For section lengths *Lᵢ* under that sampling assumption, the fraction that can finish is *Σ min(Lᵢ, W) / Σ Lᵢ*. Linux wakeups can be correlated with guest work, so that sampling assumption needs checking. A useful trace samples the time remaining **when Linux wants the CPU**, including unsuccessful grants. Measuring only successful early returns would omit every section cut short by the timer. Sizing it from the 99th percentile of complete sections would hide this effect.

The budget introduces a second choice. Suppose two 50 µs grants remain and seven waiters and one holder all face preemption in a random order. If all eight qualify, the holder gets one of the two grants with probability 2/8. Limiting waiters to the first grant leaves room for the holder in this example. The guarantee disappears as soon as a second holder or an interrupt competes for the same budget. A waiter may also acquire before its grant ends. The [experiments below](#what-if-every-worker-can-become-the-holder) compare these policies without assuming random order.

## Completion window measurements

The first experiments compare three policies on the same instrumented Linux 6.16 kernel under QEMU/KVM with `preempt=full`. All three use Kernelet `f2f3f76` with independent guest and host scheduling. The measurements isolate the effect of changing window policy. They do not measure the cost of adding the Linux hook itself.

| Policy | When the prototype can grant a window | Where it checks for early return |
|---|---|---|
| Disabled | Never | No release check |
| Fixed holder | In lock tests, a guard on vCPU 0, the designated holder. In IRQ tests, a redirected upcall. | After the selected unlock or at the upcall tail |
| Generic | Any vCPU with a guard or an active redirected upcall, including a spinning waiter | At guard drops and the upcall tail, returning the grant once both conditions clear |

Each grant reserves 50 µs from a shared budget of 100 µs per sandbox per fixed millisecond. Each carrier is pinned to its own Linux CPU. The competitors run in a sibling CPU cgroup with the same weight and no quota. Separate VMs ran on disjoint host CPU sets. The tests rotated policy order across boots.

The first set of tables reports the median of the per-boot percentiles. Counts in that set sum all boots for a configuration. Each policy ran in three independent boots per workload, except for the nine-boot tests marked below. The experimental patches, drivers and logs are separate from this checkout and unpublished. The base revision identifies the starting code only.

### How long does a second guest thread wait for a spin lock?

The holder on vCPU 0 competes with a busy Linux task and a sleeper that wakes every 997 µs. The waiter on vCPU 1 has no dedicated competitor. The waiter tries the lock, confirms that it failed and signals the holder to start the indicated work. The holder subtracts time spent off CPU in guest mode when estimating that work.

Each boot measures 2,048 waits from the waiter's first attempt through successful acquisition, including time lost to host scheduling.

| Holder work after contention | Waiter latency | Disabled | Fixed holder | Generic |
|---|---:|---:|---:|---:|
| 20 µs | P99 | 21.50 µs | 20.26 µs | 20.31 µs |
| 20 µs | P99.9 | 8.99 ms | 23.56 µs | 23.68 µs |
| 50 µs | P99 | 5.88 ms | 50.26 µs | 50.58 µs |
| 200 µs | P99 | 10.10 ms | 9.15 ms | 9.06 ms |
| 1 ms | P99 | 11.66 ms | 11.66 ms | 11.65 ms |

With windows disabled, 33 of 6,144 waits reached 1 ms in the 20 µs test. P99 misses these stalls. Another 91 waits reached 1 ms in the 50 µs test. Neither enabled policy had a wait that long in the two short tests. With 1 ms of holder work, P99 stayed near 11.7 ms under all three policies.

### Who spends the budget under contention?

One holder and one, three or seven waiters share a lock. The holder starts 20 µs of work once every waiter has failed its first attempt. Each waiter acquires the lock once per round. An early waiter therefore also waits for the last contender to reach the test barrier. The wait includes that synchronization time and any time Linux switches out the waiter itself.

With host competition confined to the holder's CPU, waiter P99.9 fell from 20.99 ms to 24.30 µs with four vCPUs and from 41.27 ms to 29.94 µs with eight vCPUs under Generic. These tests ran 1,024 rounds per boot.

The next tests place a competing Linux task on **every** carrier CPU. Each task either wakes every 997 µs and spins for 200 µs, or runs continuously. Each row covers nine boots of 1,024 rounds per policy. The last column shows how many Generic grants in the measurement interval went to waiters between a failed attempt and acquisition, including redirected interrupts during that time. The benchmark records the role after the host decides whether to grant a window.

| Host competition | vCPUs | Wait P99, disabled | Fixed holder | Generic | Generic grants during waits |
|---|---:|---:|---:|---:|---:|
| Periodic | 2 | 223.70 µs | 216.77 µs | 23.58 µs | 261 / 556 (46.9%) |
| Periodic | 4 | 224.40 µs | 221.08 µs | 222.89 µs | 576 / 843 (68.3%) |
| Periodic | 8 | 247.75 µs | 226.52 µs | 228.15 µs | 1,000 / 1,095 (91.3%) |
| Continuous | 2 | 21.73 µs | 21.59 µs | 20.26 µs | 71 / 149 (47.7%) |
| Continuous | 4 | 8.02 ms | 8.00 ms | 4.02 ms | 1,089 / 1,968 (55.3%) |
| Continuous | 8 | 12.00 ms | 8.02 ms | 8.02 ms | 7,054 / 8,050 (87.6%) |

With periodic competition on eight CPUs, waiters received 1,000 of 1,095 grants. Of those 1,000, 43 came through the IRQ path. Together the waiters reserved 50 ms across nine runs and held grants for 11.63 ms in total. That elapsed time includes any late timer delivery and does not directly measure the delay to competing Linux tasks. Waiter grants exhausted the budget in 445 fixed periods. The host rejected 272 reservation attempts for lack of budget while vCPU 0 was marked as holding the lock. Retries can produce several rejections during one hold. These counts show that waiters can exhaust the budget, but they do not show how many waits a different allocation would have prevented.

No policy won every comparison. Under periodic competition on eight CPUs, Generic reduced median boot P99 from 247.75 to 228.15 µs while P99.9 rose from 299.30 to 382.53 µs. Results varied across boots. With continuous competition on four CPUs, Generic P99 ranged from 25.25 µs to 8.89 ms. The large improvement with a single pressured holder does not carry over uniformly when every waiter competes for CPU time.

### What does waiting for the outermost guard cost?

Two tests keep an outer preemption guard or a second spin lock for 20 µs after releasing the contended inner lock. The waiter can acquire the inner lock while the outer scope remains active. For grants that the holder returned early, we timed the interval from just before the inner unlock until the endovisor began ending the grant.

| Outer scope | Waiter P99.9, disabled | Fixed holder | Generic | Median time to return, fixed holder | Generic |
|---|---:|---:|---:|---:|---:|
| Preemption guard | 9.38 ms | 24.07 µs | 24.86 µs | 0.07 µs | 20.13 µs |
| Second spin lock | 9.02 ms | 24.03 µs | 24.47 µs | 0.07 µs | 20.15 µs |

Generic preserved most of the waiter's benefit while keeping the CPU through the extra work. This is a cost to competing Linux tasks even when the inner lock is already free.

### What does the check cost when nobody waits?

One guest thread increments a counter under a spin lock or a bare preemption guard. Each distinct path ran nine boots of 512 batches, each with 2,048 operations. No grant was issued. The table gives the median cost per operation in timestamp-counter ticks. The bare guard has no selected unlock, so the fixed-holder policy uses the disabled path.

| Operation | Disabled | Fixed holder | Generic |
|---|---:|---:|---:|
| Lock, increment, unlock | 52.73 | 55.18 | 53.88 |
| Take guard, increment, drop guard | 7.10 | Same as disabled | 8.70 |

The Generic check adds about 1.15 ticks per lock operation and 1.60 ticks per bare guard operation in these loops. These differences amount to about 2.2% and 22.5% respectively. Application cost depends on the frequency of guard drops. The prototype reads the grant flag even on nested drops and checks the remaining depth only for an active grant.

For the 20 µs and 50 µs single-waiter workloads, the median host interval for admitting and arming a Generic grant was 0.89 µs and 0.94 µs respectively. Early cancellation took 0.89 µs and 0.95 µs. These intervals exclude rejected requests, service transitions and scheduling.

### Who waits when a virtual interrupt and a Linux task compete?

The endovisor redirects a single carrier to a timer upcall and sends a queued signal to a fair-class task on the same CPU. The signal carries the redirection timestamp. The task records the time immediately after `sigwaitinfo()` returns to user space, then spins for 60 µs. If Linux schedules that task first, the guest callback waits behind the spin.

Each boot matched 512 callbacks to 512 host observations. Both intervals start at redirection. The fixed-holder column uses only the prototype's IRQ path in this test.

| Callback work | Time from redirection to | Disabled | Fixed holder | Generic |
|---|---|---:|---:|---:|
| 20 µs | Guest callback work complete, P99 | 83.63 µs | 23.59 µs | 23.06 µs |
| 20 µs | Linux task back in user space, P50 | 1.81 µs | 23.90 µs | 23.89 µs |
| 200 µs | Guest callback work complete, P99 | 263.50 µs | 266.81 µs | 266.36 µs |
| 200 µs | Linux task back in user space, P50 | 1.80 µs | 53.39 µs | 53.51 µs |

With 20 µs of work, Generic lets the callback finish sooner at a median cost of about 22 µs to the Linux task. With 200 µs of work the task pays about 52 µs and guest P99 barely changes. These results depend on the deliberately aligned wakeup and the competitor's runtime. The host median gives no assurance about worst-case latency.

### What if every worker can become the holder?

The round barrier in the first experiment makes the designated holder wait for the slowest contender. In a second experiment each pinned worker independently takes the same lock, increments a shared counter, does a fixed amount of work under the lock, releases it and works for 20 µs outside it. After one common start, no worker waits for a round to begin. Any worker can acquire twice in succession.

The workers start operations for 250 ms. We count increments that reach the point just before unlock within that interval. Wait time runs from the first attempt to just after acquisition, including operations that finish after the cutoff. Hold time runs from that timestamp to just before unlock. Each cell below is the median of ten boots. Each workload rotates policy order and uses the same guest binary even with admission disabled. This experiment isolates policy choices, so it cannot measure the cost of adding the instrumentation.

**Does reserving the last grant help?** Each of eight CPUs has a periodic Linux competitor as above. Each holder does 20 µs of work. The test marks a waiter from a failed `try_lock` until the following `lock` returns. Only guard-based admission consults this mark. A redirected IRQ can still qualify. The mark belongs to this single-lock experiment and costs an extra acquisition attempt on contention.

| Guard admission | Increments/s | Wait P99 | Hold P99 |
|---|---:|---:|---:|
| Disabled | 38,972 | 1,391 µs | 221 µs |
| Generic, 50 µs | 39,362 | 1,263 µs | 221 µs |
| Generic, 25 µs | 39,686 | 1,391 µs | 221 µs |
| Waiters may use only the first 50 µs grant | 43,370 | 1,068 µs | 213 µs |
| Skip marked waiters, 50 µs | 45,952 | 1,056 µs | 23 µs |

Halving the window doubled the number of possible grants but left holders exposed. Skipping marked waiters reduced the median number of operations with measured off-CPU time during the holder's work from 221 to 45.5 per boot compared with Generic at 50 µs. The host also saw longer delays in this experiment. The periodic task's P99 lateness went from 57 µs with windows disabled to 1,044 µs with waiters skipped.

**Should Linux defer a wakeup?** A separate comparison takes two additional precautions in the filtered policies. When a host service retires a grant, it checks for a pending reschedule at a legal scheduling point. Linux also refreshes its run queue clock on the next scheduling decision. Linux can skip a clock read after a wakeup (`RQCF_REQ_SKIP` in Linux 6.16) because it expects to schedule immediately. A window separates those two events. These precautions preserve the intended handoff and accounting. The comparison with Generic changes several things together.

The filtered policies below skip marked waiters for guard-based admission. *Tick only* additionally requires the scheduler tick to have raised the pending request. A subsequent wakeup check cancels that permission. All policies retain the same 100 µs sandbox limit per fixed millisecond. Four 25 µs grants fit in that budget. The host column measures lateness relative to the scheduled wake time of each periodic Linux task, pooled across CPUs within a boot. Missed periods are skipped. This includes ordinary Linux and VM scheduling delays.

| Eight workers, 20 µs under lock | Periodic, increments/s | Periodic, wait P99 | Host wakes ≥1 ms late | Continuous, increments/s | Continuous, wait P99 |
|---|---:|---:|---:|---:|---:|
| Disabled | 38,800 | 1,378 µs | 1.07% | 24,516 | 4,435 µs |
| Generic, 50 µs | 39,438 | 1,342 µs | 2.29% | 35,432 | 4,106 µs |
| Filtered, 50 µs | 45,114 | 1,025 µs | 0.78% | 45,740 | 3,644 µs |
| Filtered, 25 µs | 47,770 | 931 µs | 0.97% | 45,950 | 3,069 µs |
| Filtered, 25 µs, tick only | 38,716 | 1,462 µs | 0.92% | 43,178 | 4,029 µs |

Under continuous competition the tick often asks a carrier to give way. Under periodic competition a wakeup usually gets there first. Restricting admission to the tick reduced the median grant count from 411.5 to 1.5 per boot under periodic load. The host's P99 lateness varied widely. It ranged from 56 µs to 3.40 ms with admission disabled and from 75 µs to 2.96 ms with filtered 25 µs grants. These measurements cannot establish a host latency bound.

**How far does the result generalize?** With eight periodic competitors and 5 µs under the lock, filtered 25 µs grants brought wait P99 from 348 to 210 µs. At 50 µs of locked work, waiter P99 was 2.32 ms disabled, 2.53 ms with filtered 25 µs grants and 1.80 ms with filtered 50 µs grants. At 200 µs it was 17.85, 19.74 and 15.64 ms respectively, with large variation. Even at 20 µs, the least productive worker's median share of completions fell from 8.81% disabled to 8.21% with filtered 25 µs grants. Faster aggregate progress need not benefit every waiter.

## Choosing a scheduling policy

A guest guard identifies where a delay might help. Linux can distinguish a tick from a wakeup at the point where it asks for the CPU. By interrupt return, `need_resched` alone has lost that distinction. The endovisor knows how much delay the sandbox can still impose. Keeping these decisions separate lets each side decline an extension without changing lock correctness.

1. **Let Linux decide which requests may wait.** For a host that protects wakeups, start with tick-driven requests. This still helps continuously competing carriers. Allowing ordinary fair wakeups to wait buys more short-lock completions at the risk of delaying interactive work. In the tick-only experiment Linux records the transition to a pending request under the run queue lock, invalidates it on a wakeup check and clears it on scheduling, even if the same task wins again. A remote wakeup must be able to interrupt a running grant. An IRQ inside the guest never overrides that decision.
2. **Spend the budget on work that can finish.** The most promising refinement for short locks is to suppress new guard-only grants while vOSTD knows it is waiting for a lock. Publish this hint on the contended path and clear it on acquisition or abandonment. Keep IRQ eligibility independent. A task can hold A while waiting for B, and an IRQ can interrupt either state. Preserve the outer wait across nesting. A single unconditional clear on the inner return would lose it. These requirements go beyond the benchmark marker.
3. **Help an absent holder separately.** If a task holding lock A spins on lock B whose holder is off CPU, extending the spinning task cannot release B. Use the existing rate-limited yield as a fallback. An exact directed yield would require a stable owner identity and a check that the target remains runnable. The ordinary lock records only a Boolean. Whether better targeting justifies changing that representation remains open.
4. **Keep the limit independent of the hints.** A guest can hold a real guard forever. The host timer, one grant per switch-in and the aggregate reservation must still apply when the hint is wrong. A short return releases the CPU. It cannot authorize repeated grants to the same carrier.

For the measured 5–20 µs sections, a filtered 25 µs window is a useful starting point when the host accepts some wakeup delay. A fixed 25 µs default for every workload would ignore the 50 µs result. A host can apply these stricter admission rules within the [endovisor contract](../endovisor/completion-windows.md). The filtered experiments do not validate nested locking, IRQ latency under shared budget pressure or a production implementation of the waiter hint.

<div class="recap">

**Recap.** On a Linux that does not preempt kernel code, the watch timer gives the processor up for a carrier that Linux wants, through a yield stub that saves everything, reschedules on the Linux stack, and resumes the kernelet exactly where it was. A guest preemption guard delays a guest task switch. Linux can still preempt the carrier. A waiter that spins too long tells the endovisor, which can ask Linux to run a sibling with `yield_to`. A completion window can help before the carrier loses its CPU, at the cost of delaying competing Linux work.

</div>
