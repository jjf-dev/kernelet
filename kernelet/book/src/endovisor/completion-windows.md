# Completion windows

A **completion window** gives a running carrier a short opportunity to finish a guest critical section when Linux would otherwise preempt it. The endovisor looks at the vCPU's guest preemption guards and virtual interrupt delivery state. It needs no knowledge of the locks the guest uses or which task holds them. Linux retains the scheduling decision. Guest code must remain correct if Linux preempts the carrier at any point.

This chapter defines the host scheduling contract for systems that support windows. The current image ABI (version 10) has no completion service. The kernel in this checkout uses ordinary Linux scheduling. The [prototype measurements](../design/sharing-a-processor-politely.md#completion-window-measurements) use a separate experimental build.

## When the host can defer preemption

The endovisor can grant a window only at a hardware interrupt return where Linux would act on `need_resched`. Acquiring a guest lock, disabling guest preemption or masking virtual interrupts never requests a grant.

<div class="background">

**Linux: scheduling classes.** Linux normally schedules a carrier and ordinary processes in its fair class. Real-time tasks, deadline tasks and the kernel's CPU stopper tasks take precedence. The run queue on each CPU records which tasks can run there. Linux uses its lock to serialize scheduling decisions with wakeups from other CPUs.

</div>

All of the following conditions must hold at admission.

- Linux runs with `preempt=full`, the host preemption count is zero and a reschedule is pending.
- The current task is a live carrier returning to guest kernel text. No fatal signal or sandbox stop is pending.
- The carrier belongs to the fair class and no CPU stopper, deadline or real-time task is runnable on this CPU. Neither the carrier's cgroup nor any ancestor has a finite CPU quota.
- The vCPU is in a [guest critical section](#what-counts-as-a-guest-critical-section) as defined below.
- The carrier has received no window since it was last switched in, and the sandbox can reserve the entire grant.

Linux checks competing work and publishes an active window under the run queue lock. The endovisor must arm a host timer before resuming the carrier. If admission fails, Linux follows its ordinary scheduling path. The guest receives no error and makes no retry. Under `preempt=none` or `preempt=voluntary` the existing watch timer and yield stub continue to provide the host scheduling point.

## What counts as a guest critical section?

For this policy a vCPU is in a critical section while **either** of the following conditions holds.

| Condition | When it starts | When it ends |
|---|---|---|
| The guest preemption guard count is nonzero. | vOSTD takes the first guard. | vOSTD drops the last guard. |
| A redirected virtual interrupt is in progress. | The endovisor redirects the saved instruction pointer to the upcall. | vOSTD finishes the handlers and leaves the upcall. |

The low 31 bits of `VcpuRec.preempt_info` give the guard count. The guest's pending scheduling request is separate. A spinning waiter, a lock holder and a task protecting CPU-local data all qualify while they hold a guard. This state is a hint. It neither guarantees progress nor entitles the carrier to a window.

Redirection qualifies the carrier even before the first upcall instruction. A pending interrupt bit or a set `irq_off` flag alone does not qualify it. This excludes locks that only mask virtual interrupts, such as `LocalIrqDisabled` locks and `WriteIrqDisabled` writers. Synchronous delivery on unmask and delivery through a return from guest user mode do not count as redirected upcalls. The guard condition applies independently in all these cases.

Taking a nested guard or entering an upcall during a window leaves the original grant in effect. For example, if a redirected upcall interrupts a guarded task, the upcall can return while the interrupted task still holds its guard. The critical section ends when that last guard drops. Conversely, dropping the last guard inside an active upcall leaves the upcall to finish. Neither transition restarts the timer or reserves more time.

## Grant lifetime and early return

The endovisor owns the grant, its absolute deadline and the sandbox's accounting state. A grant is valid only for its carrier on the CPU that issued it. Linux leaves `need_resched` set, and hardware interrupts remain enabled while the carrier runs guest code. On subsequent interrupt returns the host rechecks the carrier, competing work and the original deadline. Continuing the same grant consumes no further budget and cannot move the deadline.

vOSTD checks for early return when the guard count reaches zero and at the tail of a redirected upcall. It first publishes the updated state so the host cannot issue a new grant for a section that has ended. If either condition still holds or this vCPU has no active grant, no completion call is needed.

When both conditions clear, vOSTD reports the active grant at the first point where it can safely enter the host. The endovisor rechecks the grant and the pending host reschedule on the Linux stack. Linux may deschedule the carrier or let it continue. Completion does not request a guest task switch.

The first of these events ends the grant.

- vOSTD reports completion of the active grant, or the carrier enters another host service, including `vcpu_on_spin`.
- The deadline expires or the host withdraws eligibility, including for higher-priority work, a fatal signal or a sandbox stop.
- Linux switches out the carrier, or the carrier exits.

The endovisor must retire the grant exactly once, invalidate the completion indication and disarm any outstanding timer. If a reschedule is still pending, Linux reconsiders it at the next legal scheduling point. A late completion or timer callback for a retired grant has no effect on a later grant. A switch out ends the grant even if the carrier later resumes on the same CPU. Teardown must finish retiring the grant before freeing the carrier's state.

A remote wakeup of higher-priority work must prompt a scheduling check even when `need_resched` is already set. Expiry and revocation require no action from the guest. Linux can switch out the carrier before it finishes and later resume it on its existing stack.

## Budget per sandbox

The endovisor limits both the duration of a grant and the total duration it can authorize in a fixed period. All vCPUs in one sandbox draw from one budget. Separate sandboxes have independent budgets, including when they share a Linux cgroup.

The host reserves the full duration against the period in which it issues the grant. A grant that crosses a period boundary retains its original deadline. Updating the period and reserved total must be atomic across CPUs. A request for an old period cannot overwrite a newer period's reservations. Early completion gives the CPU back without refunding the reservation. Linux charges actual execution time as usual.

For example, the prototype uses a **50 µs maximum grant and a 100 µs budget per fixed 1 ms period**. Two 50 µs grants exhaust the budget even if both end after 12 µs. No vCPU in the sandbox can receive another grant until the next period. A carrier that has already used a window must also switch out before becoming eligible again.

The budget bounds authorized deferral. Two adjacent periods can admit 200 µs within a sliding millisecond in this example. Late timer delivery can also extend the elapsed time. The contract gives no wall-clock latency guarantee to a guest or a competing Linux task.

See [Sharing a processor politely](../design/sharing-a-processor-politely.md#why-defer-a-host-preemption) for the scheduling tradeoffs and the limits of the prototype measurements.
