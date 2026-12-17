# 2026-12-15 Carrier scheduling isolation and time slice extensions

- Status: Under review
- Author: Jianfeng Jiang
- Discussion: [PR #70](https://github.com/TongmingLAIC/kernelet/pull/70)
- Affected chapters: [Sharing a processor politely](../sharing-a-processor-politely.md), [Virtual interrupts](../virtual-interrupts.md), [Stopping a kernelet](../stopping-a-kernelet.md) and [Endovisor interfaces](../../endovisor/README.md)
- Implementation: [PR #77](https://github.com/TongmingLAIC/kernelet/pull/77) implements a guest return check. Its policy for deferring preemption differs from the one proposed here.

## Summary

Linux schedules a host thread called a **carrier** for each guest vCPU.
The guest decides which task runs on that vCPU.
This proposal gives Linux one place to make two decisions when a physical interrupt returns to guest kernel code.

1. **Must the carrier give up the CPU?** Linux can enforce a reschedule even if the guest loops forever.
2. **Can the carrier finish a short critical section first?** If Linux would allow an equivalent user thread a time slice extension, the carrier can ask for the same opportunity.

The first rule works with the second disabled.
Neither requires a new guest scheduler or a change to how Linux chooses the next task.

## 1. Scheduling isolation

### Why a guest loop can keep a CPU

A carrier executes guest kernel code in Linux kernel mode.
Suppose the guest takes a spin lock, masks virtual interrupts and spins forever.
A physical timer interrupt arrives and Linux decides to run a competitor.
Whether that decision takes effect depends on where the interrupt returns.

<div class="background">

**Linux: preemption models.**
Linux sets a reschedule flag when the current task should give way.
On return to user space, Linux checks that flag even if the interrupted program never makes a system call.
On return to kernel code, `preempt=full` can act on it when preemption is safe.
Under `preempt=none` or `voluntary`, kernel code can keep running until it reaches a scheduling point.

</div>

The [current watch timer](../sharing-a-processor-politely.md) periodically checks for a pending reschedule
and can redirect the carrier to a yield stub.
Linux already knows about the request on interrupt return.
Acting there removes the need to poll for it or depend on guest cooperation.

### The same scheduling check at two return boundaries

Imagine a physical timer interrupting a busy loop in a user program or in the guest kernel.
With time slice extensions disabled, Linux checks `need_resched` on both return paths
before the loop can execute another instruction.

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

The two paths share a scheduling rule even though the guest kernel resumes in kernel mode.
In both cases Linux chooses the next **host thread**.
If Linux switches out the carrier, the whole vCPU pauses, including any guest task holding a lock.
When Linux selects the carrier again, it rechecks pending work before resuming that vCPU.
This requires no guest task switch.

### Where the interrupt return path changes

Assume Linux 6.16 already has the upstream rseq time slice extension support.
The proposed change to [`irqentry_exit()`](https://github.com/torvalds/linux/blob/v6.16/kernel/entry/common.c#L319-L349)
is one extra test in the branch that returns to kernel code with interrupts enabled.
The user-mode branch and the common interrupt-exit bookkeeping stay intact.

*Proposed pseudocode at the Linux call site.*

```diff
- if (IS_ENABLED(CONFIG_PREEMPTION))
+ if (IS_ENABLED(CONFIG_PREEMPTION) && !kernelet_irq_return(regs))
      irqentry_exit_cond_resched();
```

The hook returns false for an ordinary Linux return, including a carrier interrupted inside a host service.
It returns true only after handling a guest return.
It runs first so that `full` cannot switch the carrier out before the extension decision.
On a dynamic-preemption kernel the hook still runs under `none` and `voluntary`,
even when Linux disables the ordinary kernel preemption check.

*Proposed pseudocode for `kernelet_irq_return(regs)`.*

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

On each pass the endovisor verifies that the current carrier is returning to guest kernel text
outside host services and nested interrupts, with Linux preemption allowed.
It selects the interrupted instruction or an eligible [virtual interrupt upcall](../virtual-interrupts.md#the-upcall).
A masked virtual interrupt stays pending. A stop or fatal signal selects the [exit path](../stopping-a-kernelet.md#eviction).

With extensions disabled, `try_guest_rseq_grant` always fails.
Linux schedules on its own stack and repeats the checks when the carrier runs again.
With extensions enabled, the adapter in [part 2](#2-a-short-extension-when-linux-would-schedule)
uses the backported rseq policy with the guest's request.
A successful grant consumes the pending request and arms the host timer, so the next pass can resume the guest.
The final check retries if host work arrived or the selected target changed in the meantime.

Only the call site is a one-line change.
The [integration work](#integration) includes the carrier hook, the adapter and the vOSTD handback service.

Under the [threat model](../../introduction/threat-model.md), the kernel proper can be hostile.
It can prevent trusted vOSTD from reaching an unlock, but it cannot mask physical interrupts.
A remote request that requires prompt action must interrupt the running CPU.
The design keeps the guest's virtual clock and interrupt sources independent of host scheduling.

## 2. A short extension when Linux would schedule

### Why delay a reschedule?

Suppose a carrier needs another 2 µs to release a lock.
If Linux switches it out now, a waiter on another CPU can spin until the carrier next runs.
A short delay to the host competitor may let the holder unlock and the waiter proceed.
The same tradeoff arises just before a virtual interrupt handler wakes a task.

<div class="background">

**Linux: restartable sequences (rseq).**
Linux 7.1 lets a user thread request a
[time slice extension](https://docs.kernel.org/7.1/userspace-api/rseq.html#scheduler-time-slice-extensions).
If an interrupt would cause a reschedule, Linux can replace the request with a grant.
The thread checks for a grant on leaving the region and calls `rseq_slice_yield()` if it received one.
Any other system call also ends the grant. A host timer covers a thread that never calls back.

</div>

A carrier should have no more latitude to delay scheduling than an eligible user thread on the same host.
Use the Linux rseq admission rule and duration, with vOSTD supplying the request and returning the grant.

| Event | Native Linux rseq | Proposed carrier behavior |
|---|---|---|
| Enter a region | Set `request` | The guard depth or active virtual interrupt dispatch serves as the request. |
| Linux would reschedule | Linux may set `granted` | The host publishes a grant for one region and arms its timer. |
| Leave without a grant | Clear the request | vOSTD updates local state and continues without calling Linux. |
| Leave with a grant | Call `rseq_slice_yield()` | vOSTD returns the grant through a host service. |
| Never leave | Linux's timer requests scheduling | The host requests scheduling regardless of guest state. |

### Which work qualifies?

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

### When may Linux grant the request?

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

### Who ends the extension?

The deadline is the grant time plus the host's [rseq duration](https://github.com/torvalds/linux/blob/v7.1/kernel/rseq.c#L565-L575),
**5 µs by default**. Time already spent in the region does not count against the grant.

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

## Integration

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

## Alternatives and tradeoffs

[Uhlig et al. (VM 2004)](https://www.usenix.org/legacy/publications/library/proceedings/vm04/tech/full_papers/uhlig/uhlig_html/index.html)
let a guest mark a critical section before taking a lock.
The hypervisor flags an actual postponement so that only a guest that received extra time must yield on release.
Conditional handback keeps host calls off the common unlock path.

[eCS (USENIX ATC 2018)](https://www.usenix.org/conference/atc18/presentation/kashyap)
lets a marked vCPU continue once at a scheduling boundary.
Its implementation skips setting the reschedule flag at a scheduler tick,
accounts for runtime and compensates other work locally.
It also tells the guest whether a vCPU was preempted and whether a physical CPU is overloaded.

One extra turn limits the number of postponements.
Its elapsed time depends on when the next scheduling opportunity arrives.
At 250 Hz, periodic ticks are 4 ms apart, and a CPU can run without periodic ticks.
The proposed rseq policy uses one elapsed-time limit at every tick rate
and returns unused time as soon as the region ends.
It leaves Linux's tick decision unchanged.

## Validation and evidence

The return check in [PR #77](https://github.com/TongmingLAIC/kernelet/pull/77) provides a starting point for part 1.
Its fair-tick policy cannot establish the cost or benefit of the rseq protocol.
Compare the same return path with extensions disabled and enabled at the Linux default.

| Question | Test and acceptance criterion |
|---|---|
| Can Linux always regain control? | Pin a competitor beside a carrier that loops with a guard and virtual interrupts masked. Require competitor progress and successful termination under `none`, `voluntary` and `full`, with and without extensions. |
| Can a guest renew a grant? | Hold a guard indefinitely, nest dispatches and race handback with expiry. Require at most one grant per uninterrupted run and no stale callback affecting a later grant. |
| Does a short extension help? | Measure contended acquisition and virtual interrupt completion tails alongside host wake-to-run latency. Separate cases by remaining work at preemption and report grants, early returns and expiries. |
| What does the common path cost? | Compare uncontended lock pairs and interrupt dispatch with no pending reschedule. Require zero return services and extension timers on this path. |

## Decision and follow-up

Pending review. The main performance question is how often the remaining work fits within the Linux duration
after paying for timer setup and handback.
Measure that tradeoff before enabling extensions by default.
