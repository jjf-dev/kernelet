# 2026-12-15 Carrier scheduling isolation and time slice extensions

- Status: Under review
- Author: Jianfeng Jiang
- Discussion: [PR #70](https://github.com/TongmingLAIC/kernelet/pull/70)

## What if Linux interrupts a lock holder?

Imagine a sandbox with two virtual CPUs (vCPUs).
A task on the first vCPU holds a spin lock. A task on the second is waiting for it.
A physical timer interrupt arrives on the first CPU, and Linux wants to run a thread from another sandbox.

The lock holder might be **2 µs away from unlocking**.
Switch it out now and the waiter could spin until Linux runs the holder again.
Or the holder might **never unlock**.
Wait for it and the other sandbox could lose access to the CPU indefinitely.

At the instant of the interrupt, both holders look the same to Linux.
How can we give the first holder a chance to finish without trusting the second one to stop?

## 1. Scheduling isolation

Start with the holder that never unlocks.
Linux runs each vCPU on a host thread called a **carrier**.
The guest scheduler chooses which guest task runs on that CPU.
Linux can pause the whole vCPU by switching out its carrier, even while the guest task holds a lock.

So what could stop Linux from doing that?

<div class="background">

**Linux: preemption models.**
When Linux wants the current thread to give way, it sets a flag called `need_resched`.
Linux checks that flag before returning to user space.
When returning to kernel code, `preempt=full` can act on it where preemption is safe.
Under `preempt=none` or `voluntary`, kernel code can keep running until it reaches a scheduling point.

</div>

A carrier runs guest kernel code in **Linux kernel mode**.
Under `none` or `voluntary`, the timer can set the flag and return straight to the guest loop.
Our [threat model](../../introduction/threat-model.md) allows a hostile guest kernel.
It can mask virtual interrupts and spin forever without calling the trusted guest runtime (vOSTD) again.

The [current watch timer](../sharing-a-processor-politely.md) polls for the flag
and can redirect the carrier to a stub that gives Linux a chance to schedule.
But the request was already visible at the end of the original interrupt.
Why wait for a second timer to notice it?

### The same scheduling check at two return boundaries

Move the same infinite loop into a user program.
Linux can run the other sandbox before returning to that program, even if it never makes a system call.
We propose giving Linux the same opportunity **before it returns to guest kernel code**.
First consider scheduling with extensions disabled.

```mermaid
flowchart TB
    subgraph guest["Kernelet carrier (proposed)"]
        direction TB
        G["Guest kernel code"] -->|Physical interrupt| GI["Linux handles the interrupt"]
        GI --> GC{"Reschedule<br/>pending?"}
        GC -->|Yes| GS["Linux schedules"]
        GS -->|Carrier runs again| GC
        GC -->|No| GR["Resume in kernel mode"]
    end
    subgraph user["Linux user thread"]
        direction TB
        U["User code"] -->|Physical interrupt| UI["Linux handles the interrupt"]
        UI --> UC{"Reschedule<br/>pending?"}
        UC -->|Yes| US["Linux schedules"]
        US -->|Thread runs again| UC
        UC -->|No| UR["Resume in user mode"]
    end
```

Follow the “Yes” arrow in either column. Linux chooses the next host thread.
If it switches out the carrier, the guest task stays on its vCPU with the lock held.
When Linux selects the carrier again, it checks for pending work before resuming the guest.
The guest scheduler never has to switch tasks.

### Where the interrupt return path changes

How can Linux tell when it is handing control back to the guest?
The same carrier can be spinning in guest code or running a Linux service on the guest's behalf.
Both execute in kernel mode. The difference is **whose instruction would run next**.
If the interrupt caught a Linux service, the ordinary Linux rules apply.
If it caught the guest loop, the endovisor checks for termination and scheduling before the loop resumes.

This pseudocode assumes Linux 6.16 already has the rseq support described in part 2.
For now, follow the path where `try_guest_rseq_grant` returns false.
The hook returns true when it handles a guest return and false to leave Linux's usual path in place.

```c
while (safe_guest_return(current, regs)) {
    if (must_exit(current)) {
        redirect_to_exit(regs);
        return true;
    }

    target = guest_resume_target(regs);
    if (resched_pending()) {
        if (!try_guest_rseq_grant(target))
            schedule_from_irq_exit();
        continue;
    }
    if (commit_return_if_ready(regs, target))
        return true;
}
return false;
```

In our example, masking virtual interrupts did nothing to stop the physical timer.
Linux wants to run the other sandbox, so `resched_pending()` is true.
Linux schedules on its own stack.
When the carrier runs again, `continue` takes us back to the top.
If the sandbox was stopped while the carrier was away, the host can terminate the carrier
before it executes another guest instruction.

**Linux can reclaim the CPU without waiting for an unlock.**

## 2. A short extension when Linux would schedule

Now go back to the holder with 2 µs of work left.
We just gave Linux a reliable way to interrupt it at exactly the wrong moment.
Can Linux let it finish without giving up control?

<div class="background">

**Linux: restartable sequences (rseq).**
Linux 7.1 already gives user threads a way to request a
[short time slice extension](https://docs.kernel.org/7.1/userspace-api/rseq.html#scheduler-time-slice-extensions).
Linux decides whether to grant it when it would otherwise schedule.
The thread can give unused time back. A host timer enforces the deadline if it never does.

</div>

How does the guest ask for that opportunity?
vOSTD already keeps a preemption guard while a task holds an ordinary spin lock.
The guard keeps the task on its vCPU. We can also use it as a request to finish the critical section.
An active virtual interrupt handler can make the same request, for example just before waking a task.

Now follow the branch where `try_guest_rseq_grant` succeeds.
Linux grants extra time only if it would allow an equivalent user thread to delay scheduling.
The host consumes the pending reschedule request and arms a timer.
On the next pass the carrier can resume, provided no new work intervenes.

The host uses Linux's [rseq duration](https://github.com/torvalds/linux/blob/v7.1/kernel/rseq.c#L565-L575),
**5 µs by default**, measured from the grant.
Here is how the two versions of our example play out with the same policy.

| After Linux grants 5 µs | What happens to the waiter? | When does Linux reconsider scheduling? |
|---|---|---|
| The holder unlocks and drops its last guard after 2 µs. | It can compete for the lock as soon as it is released. | vOSTD returns the grant then, with 3 µs unused. |
| The holder loops forever. | It keeps waiting for the lock. | The host timer requests scheduling at expiry, even with virtual interrupts masked. |

These times illustrate the protocol. Interrupt and handback costs still affect when another thread actually runs.
The host limits a carrier to one grant until it has switched out and back in.
Even if the guard stays active, the carrier cannot renew its grant at expiry.

The guard is an imperfect hint. vOSTD takes it **before** trying the lock,
so the waiter can ask for time even when only the holder can make progress.
Without a pending reschedule, Linux arms no extension timer.
On unlock, vOSTD checks for a grant locally and calls the host only if it has time to give back.

### Why use a deadline instead of one more turn?

[eCS (USENIX ATC 2018)](https://www.usenix.org/conference/atc18/presentation/kashyap)
lets a vCPU in a critical section continue once at a scheduling boundary.
One extra turn sounds small, but how long is a turn?
At 250 Hz, periodic ticks are 4 ms apart. Some CPUs run without periodic ticks.
The rseq deadline gives Linux the same limit at every tick rate,
and the holder can give time back as soon as it finishes.

## What should we adopt?

We propose making the return check mandatory and keeping extensions optional.
Both decisions belong to Linux. The guest can identify a critical section, but it cannot veto a switch.

The open question is how much the second sandbox pays.
Linux still charges the carrier for all the time it runs.
Even so, on ordinary Linux kernels a grant can briefly delay a real-time wakeup or enforcement of a CPU quota.
We do not yet know how often the waiter benefits enough to justify that delay.

Before enabling extensions by default, measure both sides of the original example together.
**How often does the waiter get the lock sooner, and how much longer does the other sandbox wait to run?**
Linux retains control even if we leave extensions off.

## Further details

<details>
<summary>Which interrupt returns can the hook handle?</summary>

Assume the upstream rseq scheduling support has been backported to Linux 6.16.
On a dynamic-preemption kernel, call the hook from
[`irqentry_exit()`](https://github.com/torvalds/linux/blob/v6.16/kernel/entry/common.c#L319-L349)
before the ordinary kernel preemption check.
Under `full` this lets Linux consider a grant before switching out the carrier.
Under `none` and `voluntary` it supplies the scheduling point that Linux would otherwise skip.

The hook returns `false` to leave ordinary Linux handling in place.
It returns `true` after handling a guest return.
The endovisor checks that the saved instruction belongs to the current carrier's guest image
and that no host service is active.
For instance, an interrupt inside `vcpu_on_spin` must return to the host service first.
The check applies only to the outermost interrupt return, with physical interrupts enabled
in the saved frame and Linux in a context where it can schedule safely.

A fatal signal or sandbox stop selects the [exit path](../stopping-a-kernelet.md#eviction).
Otherwise the target is the interrupted instruction or an eligible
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

The host considers a request only at the scheduling check in part 1.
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

The carrier is running kernel code, so it cannot use a user thread's rseq registration.
For Linux 6.16, backport the upstream scheduling support and reuse its eligibility, duration and timer logic.
Use the upstream default if the backport lacks a configurable duration.
Add no Kernelet user-space control.
If the host cannot enforce the policy, disable extensions and keep part 1.

The host must [consume the reschedule request](https://github.com/torvalds/linux/blob/v7.1/include/linux/rseq_entry.h#L128-L226)
with local interrupts disabled while updating both the task flag and the CPU's preemption state.
A concurrent remote request can coalesce with that request.
The [host timer](https://github.com/torvalds/linux/blob/v7.1/kernel/rseq.c#L577-L629) covers this race.
Arm it before resuming the guest. If arming fails or the deadline has passed, restore the request immediately.

Image ABI 10 lacks the grant indication and return service.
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
