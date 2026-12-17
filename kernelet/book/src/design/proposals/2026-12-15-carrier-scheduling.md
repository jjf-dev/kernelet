# 2026-12-15 Carrier scheduling isolation and time slice extensions

- Status: Under review
- Author: Jianfeng Jiang
- Discussion: [PR #70](https://github.com/TongmingLAIC/kernelet/pull/70)

## 1. Scheduling isolation

**For scheduling, treat the guest kernel like a user program even though it runs in kernel mode.**

What stops a malicious guest from disabling interrupts, disabling preemption and looping forever?
Our [threat model](../../introduction/threat-model.md#who-has-to-be-trusted) allows the untrusted **kernel proper**
to do all three in safe Rust. The key is what the first two operations mean.
The trusted guest runtime, **vOSTD**, defines which controls the kernel proper can use.

- Masking interrupts tells vOSTD to defer **virtual interrupts** on the current virtual CPU (vCPU).
  The kernel proper cannot directly enable or disable the CPU's hardware interrupts.
  A physical timer interrupt still reaches Linux.
- Taking a preemption guard prevents the **guest scheduler** from switching tasks on this vCPU.
  vOSTD updates a guest counter. The kernel proper cannot change Linux's `preempt_count`.

For a user program, CPU privilege checks enforce this boundary.
For the kernel proper, safe Rust and vOSTD enforce it.
**Both can refuse to yield. Neither can turn off host preemption.**

### Without kernel preemption, Linux cannot reclaim the CPU from a malicious guest kernel

So why can the loop still keep the CPU?
Suppose a thread from another sandbox is ready to run.
Compare what happens when a physical timer interrupt catches the very same loop in two places.

**In a user program**, Linux sets `need_resched` when another thread should run.
Before returning to user space, Linux checks that flag and can switch threads.
The program never has to make a system call.

**In the guest kernel**, the loop runs on a Linux thread called a **carrier**. Each vCPU has one.
The timer still interrupts the carrier, and Linux can still set `need_resched`.
But the saved instruction is in kernel mode, so Linux takes its ordinary kernel return path.

<div class="background">

**Linux: kernel preemption.**
With `preempt=full`, Linux can switch threads on return to kernel code when preemption is safe.
With `preempt=none` or `preempt=voluntary`, the ordinary kernel return path skips that check.
Both modes rely on kernel code reaching a scheduling point, such as a call to `cond_resched()`.

</div>

A malicious guest can avoid every such call.
Under `none` or `voluntary`, each timer interrupt can end with Linux resuming the same loop,
even though `need_resched` has been set the entire time.
**Linux can interrupt the guest over and over without ever switching out its carrier.**

Kernelet currently closes this gap with a [watch timer](../sharing-a-processor-politely.md).
It polls for a pending reschedule and can redirect the carrier to a stub that yields on the guest's behalf.

### Our approach: Add a scheduling point on interrupt return

Think back to the application stuck in an infinite loop.
The timer interrupt gives Linux control.
The scheduling point **before returning to user space** lets Linux run another thread.

We add a scheduling point **before returning to the guest kernel** for exactly the same reason.
If Linux has already set `need_resched`, it can act on that request immediately,
without waiting for the watch timer or for the guest to yield.

```mermaid
flowchart TB
    U["User program interrupted<br/>(user mode)"] --> Q
    G["Kernelet guest interrupted<br/>(kernel mode)"] --> Q
    Q{"Does Linux need<br/>to reschedule?"}
    Q -->|Yes| S["Linux schedules"]
    S -->|On resumption| Q
    Q -->|No| R["Resume interrupted code"]
    style Q fill:#dcecff,stroke:#2463a6,stroke-width:2px,color:#122b48
```

Follow either arrow into the diamond. Linux asks the same question in both cases.
For a user program, Linux can switch out the interrupted thread.
For Kernelet, it can switch out the carrier, pausing the entire vCPU without a guest task switch.

**Where does the new scheduling point go in Linux?**
The first branch of [`irqentry_exit()`](https://github.com/torvalds/linux/blob/v6.16/kernel/entry/common.c#L319-L349)
already handles a return to user space.
The proposed middle branch handles a return to the guest kernel.
Both guest code and Linux services run in kernel mode, so Kernelet's host module, the endovisor,
checks the saved instruction pointer and whether a host service is active.

In the pseudocode below, the `klet_` helpers belong to the endovisor.
The call to [`preempt_schedule_irq()`](https://github.com/torvalds/linux/blob/v6.16/kernel/sched/core.c#L7091-L7115)
is the new scheduling point. The function itself already exists in Linux.

```c
// Linux, kernel/entry/common.c, after handling a physical interrupt.
void irqentry_exit(regs, state) {
    if (user_mode(regs)) {
        irqentry_exit_to_user_mode(regs);       // Existing user path
    } else if (klet_safe_guest_return(current, regs, state)) {
        // Returning to the Kernelet guest on this carrier.
        for (;;) {
            if (klet_must_exit(current)) {
                klet_redirect_to_exit(regs);
                break;
            }
            if (need_resched()) {
                preempt_schedule_irq();         // New scheduling point
                continue;                       // Recheck guest work
            }
            if (klet_prepare_guest_return(regs))
                break;                          // Guest or virtual IRQ
        }
    } else {
        normal_kernel_irq_exit(regs, state);    // Existing kernel path
    }
}
```

Follow the looping carrier into `preempt_schedule_irq()`.
If Linux picks the other sandbox, the carrier pauses **inside that call**.
When Linux selects the carrier again, the call returns and `continue` takes us back to the stop check.
If the sandbox was stopped in the meantime, the carrier exits before executing another guest instruction.
Even a guest that masks virtual interrupts and never calls the host cannot veto that decision.

## 2. Lock-holder preemption

### Switching out one vCPU can stall another

Suppose a task on vCPU 0 holds a spin lock. A task on vCPU 1 is spinning on that lock.
At the scheduling point we just added, Linux switches out the carrier for vCPU 0
to run a thread from another sandbox.

Suppose the holder needed only **2 µs** to unlock.
Now the waiter on vCPU 1 may spin until Linux runs the holder again.
Linux has made one physical CPU available to the other sandbox while the second CPU spins.
The same delay can occur if Linux interrupts a virtual interrupt handler just before it wakes a task.

Why not let the holder finish first?
Because Linux cannot tell whether the guest is 2 µs from unlocking or about to loop forever.
Waiting unconditionally for an unlock would undo the isolation we just established.

### How Linux lets a user thread finish a critical section

Move the lock into a user program. If Linux switches out the thread holding it,
another thread can waste its own CPU time spinning.
Linux lets the holder ask for a little more time while keeping control of the scheduling decision.

<div class="background">

**Linux: restartable sequences (rseq).**
Linux 7.1 supports [time slice extensions](https://docs.kernel.org/7.1/userspace-api/rseq.html#scheduler-time-slice-extensions)
through rseq. An eligible thread sets a request bit when it enters a critical section.
Linux considers the request only if it would otherwise schedule on interrupt return.

</div>

If Linux grants the request, it arms a one-shot timer and resumes the thread.
The [default duration is 5 µs](https://github.com/torvalds/linux/blob/v7.1/kernel/rseq.c#L565-L575),
starting when Linux grants the request.
On leaving the critical section, the thread checks for a grant.
If it has one, it calls `rseq_slice_yield()` to give back the unused time.
If it never calls back, the timer requests scheduling.

### Our approach: Apply the rseq rule at guest return

**When Linux is about to preempt a carrier in a guest critical section,
give it the same chance to finish as an eligible user thread.**
Linux decides whether to grant extra time and enforces the same deadline.

How does the host know that the guest is in a critical section?
Recall the guest preemption guard from part 1. vOSTD takes it before trying an ordinary spin lock
and drops it after unlocking. The host treats that guard or an active virtual interrupt dispatch
as the guest's request. Neither requires a host call on entry.

Assume the upstream rseq support has been backported to Linux 6.16.
Return to the [scheduling point in part 1](#our-approach-add-a-scheduling-point-on-interrupt-return).
Only the decision immediately before `preempt_schedule_irq()` changes.

```c
// Inside irqentry_exit(), in the Kernelet guest return loop.
if (need_resched()) {
    target = klet_guest_resume_target(regs);
    if (!try_guest_rseq_grant(target))
        preempt_schedule_irq();         // Same scheduling point as part 1
    continue;                           // Recheck after grant or schedule
}
```

If Linux declines, it schedules as in part 1.
If it grants the request, it clears the pending reschedule flag and arms the host timer.
The loop checks for new host work before resuming the guest.
When the last guard drops or the selected interrupt dispatch ends,
vOSTD checks for a matching grant and calls the host only if it has one.

Now replay the original example with a 5 µs grant.

| What happens on vCPU 0? | What changes for vCPU 1? | When does Linux reconsider scheduling? |
|---|---|---|
| The holder unlocks and drops its last guard after 2 µs. | The waiter can acquire the lock. | vOSTD returns the grant with 3 µs unused. |
| The holder loops forever. | The waiter remains stuck. | The host timer requests scheduling at expiry, even with virtual interrupts masked. |

In the second case the guest can stall its own waiter, but Linux can still run the other sandbox.
A carrier must switch out and back in before it can receive another grant.
Otherwise the same guard could trigger a new grant at every expiry.

The timer here serves a different purpose from the watch timer in part 1.
The watch timer polls to discover **whether Linux wants to schedule**.
The one-shot timer enforces **how long Linux agreed to wait** after it decided to schedule.
The example illustrates the policy. Interrupt latency and handback costs still affect when another thread runs.

### Why use a deadline instead of one more turn?

[eCS (USENIX ATC 2018)](https://www.usenix.org/conference/atc18/presentation/kashyap)
lets a vCPU in a critical section continue once at a scheduling boundary.
That limits how often the host postpones a switch. How long the guest can run depends on the next scheduling opportunity.
At 250 Hz, periodic ticks are 4 ms apart. Some CPUs run without periodic ticks.
The rseq deadline gives Linux the same time limit at every tick rate.

## What should we adopt?

**Make the guest return check mandatory. Keep the extra time optional.**
The first decision lets another sandbox run even when the guest loops forever.
The second can help a waiting vCPU at the expense of that other sandbox.
The guard is an imperfect hint. Since vOSTD takes it before trying the lock,
Linux could give the extra time to the spinning waiter instead of the holder.

Linux charges the carrier for all the time it runs.
Even so, on ordinary Linux kernels a grant can briefly delay a real-time wakeup or enforcement of a CPU quota.
Before enabling extensions by default, we need to measure both outcomes on the same workload.
**How much sooner does the waiter acquire the lock, and how much longer does the other sandbox wait to run?**

## Further details

<details>
<summary>Which interrupt returns can the hook handle?</summary>

On a dynamic-preemption kernel, call the hook from
[`irqentry_exit()`](https://github.com/torvalds/linux/blob/v6.16/kernel/entry/common.c#L319-L349)
before the ordinary kernel preemption check.
Under `full` this lets Linux consider a grant before switching out the carrier.
Under `none` and `voluntary` it supplies the scheduling point that Linux would otherwise skip.

In the pseudocode, `klet_safe_guest_return` checks that the saved instruction belongs to the current carrier's guest image
and that no host service is active.
For instance, an interrupt inside `vcpu_on_spin` must return to the host service first.
The check applies only to the outermost interrupt return, with physical interrupts enabled
in the saved frame and Linux in a context where it can schedule safely.

Linux calls [`preempt_schedule_irq()` on IRQ exit](https://github.com/torvalds/linux/blob/v6.16/kernel/entry/common.c#L294-L304)
with local interrupts disabled and a zero host preemption count.
The saved interrupt flag describes the interrupted code. The CPU still has interrupts disabled at the call site.
The function rechecks `need_resched()` internally. The outer loop also checks for termination and virtual interrupts.
The pseudocode shows the ordinary reschedule flag for `none`, `voluntary` and `full`.
A host with lazy rescheduling must also account for the lazy flag in its return-work test.

A fatal signal or sandbox stop selects the [exit path](../stopping-a-kernelet.md#eviction).
Otherwise `klet_prepare_guest_return` checks for new work and prepares the interrupted instruction or an eligible
[virtual interrupt upcall](../virtual-interrupts.md#the-upcall).
Masked virtual interrupts stay pending.
The host rechecks work and the return target after scheduling or a grant, since the carrier may have migrated
or a new request may have arrived.
A remote wakeup or stop that needs prompt attention must still interrupt the running CPU.

</details>

<details>
<summary>How do guest guards and interrupt handlers map to rseq?</summary>

| Event | Native Linux rseq | Proposed carrier behavior |
|---|---|---|
| Enter a region | Set `request` | The guard depth or active virtual interrupt dispatch serves as the request. |
| Linux would reschedule | Linux may set `granted` | The host publishes a grant for one region and arms its timer. |
| Leave without a grant | Clear the request | vOSTD updates local state and continues without calling Linux. |
| Leave with a grant | Call `rseq_slice_yield()` | vOSTD returns the grant through a host service. |
| Never leave | Linux's timer requests scheduling | The host requests scheduling regardless of guest state. |

**Which work qualifies?**

- **A guest preemption guard** qualifies from the first guard until the last guard drops.
  vOSTD takes a guard before trying an ordinary spin lock.
  A holder, a waiter and code accessing CPU-local data can all qualify.
  The host needs no lock owner or prediction of lock duration.
- **One virtual interrupt dispatch** qualifies from redirection to the upcall or the start of synchronous dispatch
  until its callbacks finish, before the next event is drained.
  Starting at redirection covers a carrier preempted before its first upcall instruction.

A pending interrupt or a virtual interrupt mask alone makes no request.
A lock that only masks virtual interrupts therefore has no guard-based coverage.
If both regions qualify, the host selects the dispatch.
A grant stays with its original region. Nesting cannot transfer the grant or move its deadline.

**When may Linux grant the request?**

The host considers a request only at the [guest return scheduling point](#our-approach-add-a-scheduling-point-on-interrupt-return).
With no pending reschedule, it starts no extension timer.
With a reschedule, the host applies the [Linux return-work test](https://github.com/torvalds/linux/blob/v7.1/kernel/entry/common.c#L20-L55).
Any other work that would block a native grant also blocks a carrier grant.

Linux distinguishes ordinary and less urgent *lazy* reschedule requests.
Without `CONFIG_PREEMPT_RT`, either can qualify.
On a real-time kernel only a lazy request qualifies, and an ordinary request vetoes the grant.
The flag alone cannot tell us whether a slice expired, a task woke or a CPU quota ran out.
On ordinary kernels even a real-time wakeup or quota enforcement can therefore be delayed.
Linux continues to charge all runtime to the carrier.

Kernelet adds one restriction. A carrier gets at most one grant between actual switches.
If Linux selects the same carrier again without switching it out, it remains ineligible.
Otherwise a guest that never drops a guard could keep presenting the same request at expiry.

</details>

<details>
<summary>How are grants returned, revoked and retired?</summary>

- **Early completion.** vOSTD publishes the end of the region, then checks the host's grant indication.
  With a matching grant it calls the host at the first safe point on the same carrier.
  In the 2 µs example Linux can reconsider scheduling then, without waiting out the remaining 3 µs.
  Entering any other host service, including the spin waiter's `vcpu_on_spin`, also ends the grant,
  just as [a system call ends a native grant](https://github.com/torvalds/linux/blob/v7.1/kernel/rseq.c#L689-L743).
- **Expiry.** A pinned high-resolution host timer requests scheduling.
  Even a guest that masks virtual interrupts and loops inside a guard cannot renew the grant.
  If 20 µs of work remain, Linux can still switch the holder out before it unlocks.
- **Revocation.** A new visible reschedule request, conflicting return work, a switch away, migration or exit ends the grant.
  An unrelated interrupt with no new work leaves the original deadline intact.

On handback or expiry the host restores the deferred request and schedules at the next legal point.
Linux may select the same carrier again.
The deadline bounds the authorized delay per grant.
Interrupt latency can delay the actual switch, and several carriers can receive grants concurrently.

**Linux integration.** The carrier runs kernel code, so Linux cannot use a user thread's rseq registration.
The proposed Linux 6.16 backport would supply the eligibility rules, duration and timer logic.
If the backport lacks a configurable duration, use the upstream default.
Kernelet adds no user-space control. A host that cannot enforce the policy must decline all grants.

The host must [consume the reschedule request](https://github.com/torvalds/linux/blob/v7.1/include/linux/rseq_entry.h#L128-L226)
with local interrupts disabled while updating both the task flag and the CPU's preemption state.
A concurrent remote request can coalesce with that request.
The [host timer](https://github.com/torvalds/linux/blob/v7.1/kernel/rseq.c#L577-L629) covers this race.
Arm it before resuming the guest. If arming fails or the deadline has passed, restore the request immediately.

**Host and guest interface.** Image ABI 10 lacks the grant indication and return service.
The [Endovisor specification](../../endovisor/README.md) would need to define both before enabling extensions.

- The host records the carrier, CPU, region, grant identifier and absolute deadline.
  vOSTD reads the region and identifier from the grant indication.
  It cannot use Linux's reschedule flag to detect a grant because Linux has consumed that flag.
- The return service takes the identifier from the current carrier.
  It can deschedule the carrier on the Linux stack and returns no scheduling decision to vOSTD.
  A stale identifier has no effect.
- The host retires a grant once, clears the indication and disarms the timer.
  It checks callback identity against the live grant and drains callbacks before freeing carrier state.
  Images without the interface run without extensions.

</details>

<details>
<summary>How do other virtual machine schedulers handle this problem?</summary>

[Uhlig et al. (VM 2004)](https://www.usenix.org/legacy/publications/library/proceedings/vm04/tech/full_papers/uhlig/uhlig_html/index.html)
let a guest mark a critical section before taking a lock.
The hypervisor flags an actual postponement so that only a guest that received extra time must yield on release.
Conditional handback keeps host calls off the common unlock path.

[eCS (USENIX ATC 2018)](https://www.usenix.org/conference/atc18/presentation/kashyap)
lets a marked vCPU continue once at a scheduling boundary.
Its implementation skips setting the reschedule flag at a scheduler tick,
accounts for runtime and compensates other work locally.
It also tells the guest whether a vCPU was preempted and whether a physical CPU is overloaded.

</details>

<details>
<summary>What would validate the proposal?</summary>

The return check in [PR #77](https://github.com/TongmingLAIC/kernelet/pull/77) provides a starting point for part 1.
Its fair-tick policy cannot establish the cost or benefit of the rseq protocol.
Compare the same return path with extensions disabled and enabled at the Linux default.

| Question | Test and acceptance criterion |
|---|---|
| Can Linux always regain control? | Pin a competitor beside a carrier that loops with a guard and virtual interrupts masked. Require competitor progress and successful termination under `none`, `voluntary` and `full`, with and without extensions. |
| Can a guest renew a grant? | Hold a guard indefinitely, nest dispatches and race handback with expiry. Require at most one grant per uninterrupted run and no stale callback affecting a later grant. |
| Does a short extension help? | Measure contended acquisition and virtual interrupt completion tails alongside host wake-to-run latency. Separate cases by remaining work at preemption and report grants, early returns and expiries. |
| What does the common path cost? | Compare uncontended lock pairs and interrupt dispatch with no pending reschedule. Require zero return services and extension timers on this path. |

- Affected chapters: [Sharing a processor politely](../sharing-a-processor-politely.md), [Virtual interrupts](../virtual-interrupts.md), [Stopping a kernelet](../stopping-a-kernelet.md) and [Endovisor interfaces](../../endovisor/README.md)

</details>
