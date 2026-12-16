# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: [PR #69](https://github.com/TongmingLAIC/kernelet/pull/69)
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), [The kernelet ABI](../the-kernelet-abi.md)
- Implementation or experiments: [Four layouts on Linux 6.16 after PR #71](#validation-and-evidence)

## Summary

We recommend **one GS-relative pointer per Linux CPU**. It points to the running carrier's vCPU-local memory. Each carrier owns one allocation containing its vCPU record and its static copyable cells. The endovisor changes the pointer when Linux switches carriers. The cells, the guest preemption count and the virtual interrupt state stay at stable addresses.

This choice targets hosts where many kernelets take turns on each CPU. With 64 carriers and no extra page reads, a [handoff](#many-carriers-sharing-one-linux-cpu) took 320 ns with one pointer, 312 ns on mainline and 2,379 ns with a remapped GS window. Both GS designs reached the [measurement floor](#one-guest-operation) for integer reads.

## Problem and motivation

Suppose two sandboxes each have one vCPU. Linux runs their carriers, A and B, in turn on the same host CPU. Both guests call their processor vCPU 0. Both use `CURRENT_TASK_PTR.load()` in `vostd/src/task/processor.rs` to find the guest task running on it. When Linux switches from A to B, how does that same load find B's task?

Today, each sandbox has its own array for `CURRENT_TASK_PTR`. In `vostd/src/cpu/local.rs`, `CpuLocalCell::with_slot` temporarily masks local **virtual** interrupts, looks up the current vCPU ID and indexes the array. It protects a generic copy that may take several instructions. Even a single integer load takes this path.

To get the ID, vOSTD reads Linux's current task and follows its `carrier_hooks` pointer. The [vCPU record](../tasks-and-virtual-cpus.md#the-virtual-cpu-record) is embedded in `klet_carrier` at a known offset from those hooks. This takes two dependent pointer loads before vOSTD can read the ID. The guest pays for the lookup even if it has only one vCPU.

[PR #64](https://github.com/TongmingLAIC/kernelet/pull/64) gives each host CPU a fixed virtual address window and maps the running carrier's variables there. A scalar load takes one instruction. Each handoff changes page tables and invalidates cached translations. A busy host pays that cost even on turns in which the guest never reads a cell. Can we keep the short access path without remapping memory when Linux switches carriers?

## Proposed change

### Where A's variables live

<div class="background">

**x86-64: GS-relative addressing.** Linux uses the kernel GS base to select the current host CPU's per-CPU data. Let `D` be the displacement of the Kernelet pointer in this Linux build. An instruction that reads `gs:[D]` reads memory at `GS.base + D`. The same instruction on another host CPU reads that CPU's own copy. A GS slot is one such field.

</div>

![Linux current_task points to task_struct, whose carrier_hooks points into carrier A. The carrier’s vrec and the GS slot both point to the same vCPU record. The static cells follow the first page.](2026-12-15-keep-vcpu-local-state-in-carrier-memory.png)

The top row shows how Linux finds carrier A. Its `current_task` points to A's `task_struct`. The task's `carrier_hooks` points to the hooks embedded in `klet_carrier`. The endovisor recovers the carrier from those hooks. In the proposed layout, `klet_carrier.vrec` changes from an embedded record to a pointer to a separate allocation owned by A. Both green arrows point to the start of that allocation.

The first page starts with the vCPU record, `VcpuRec`. After that page, the endovisor copies the initial values of the guest's static `cpu_local_cell!` variables from the image's `.cpu_local` section. Each variable has the same offset within every copy of that image's template. The allocation stays in place until the carrier and all remaining users have released it.

While A runs, vOSTD can read the same pointer directly from `GS.base + D`. For a naturally aligned `u32` starting 24 bytes into the template, the proposed x86-64 read consists of two loads.

```text
base  = load_pointer(GS.base + D)
value = load_u32(base + 4096 + 24)
```

The displacement `D` selects a field on the host CPU. The 4096 bytes skip the record page in A's allocation. The second load reads the value itself. The guest can now load A's `CURRENT_TASK_PTR` without looking up the Linux task or reading a vCPU ID.

This change covers static copyable cells declared with `cpu_local_cell!`. The prototype keeps dynamically constructed cells and `cpu_local!` objects in arrays, including those that support `get_on_cpu(id)`. A remote CPU raising a virtual interrupt still updates the target vCPU record's atomic `pending` field. It never follows its own GS pointer to find the target.

### What changes on a switch?

The endovisor maintains one invariant. Whenever a carrier can execute guest code on a Linux CPU, the pointer on that CPU equals the carrier's `vrec`. A null slot means that no carrier owns it.

| Event | Slot on CPU 0 | Slot on CPU 1 |
|---|---|---|
| A starts on CPU 0 | A’s base | Null |
| Linux switches A out | Null | Null |
| Linux switches B in on CPU 0 | B’s base | Null |
| A resumes on CPU 1 | B’s base | A’s base |

The [preemption notifiers](../virtual-interrupts.md#the-watch-timer) in `endovisor/sched.c` clear the outgoing pointer and publish the incoming pointer before rearming the watch timer. Registering a notifier does not trigger a switch-in, so the endovisor also installs the pointer on first attachment. It clears the slot on detach before the allocation can be released.

The prototype updates the slot with local host hardware interrupts disabled. Ordinary guest accesses do not need to disable them. A handoff requires no page-table updates, and no general-purpose register is reserved.

### What if an interrupt lands between the two loads?

Suppose the task has loaded A's base but has yet to read the cell. Two things can happen before the second instruction.

- **Linux runs B, then resumes A on another host CPU.** The saved register still points to A's allocation. The new CPU's slot points to A by the time A resumes. Only the pointer value can follow A across migration. The address of the slot belongs to the old CPU.
- **A virtual interrupt runs on A.** Its handler can update the cell and request a guest task switch. The [kernel upcall](../virtual-interrupts.md#the-upcall) returns to the interrupted instruction on A. The second load reads A's cell, including any update the handler made.

Since [PR #71](https://github.com/TongmingLAIC/kernelet/pull/71), a guest kernel task can move to a different vCPU only at an [explicit guest scheduling point](../virtual-interrupts.md#guest-scheduling-points). The two loads contain no such point. An address computed for one access must be discarded before a call that can switch guest tasks. vOSTD also checks for preemption before returning to user mode.

This gives us two distinct requirements. The scheduling rule keeps the address valid. The access itself must still tolerate a local interrupt handler touching the same cell.

| Operation | Required protection in the proposed design |
|---|---|
| Load or store a naturally aligned 1-, 2-, 4- or 8-byte integer | Emit one x86-64 memory instruction for the value after loading the base. No guard or interrupt masking is needed for this sequence. |
| Update a value that a handler can also modify | Use one local read-modify-write instruction, or mask virtual interrupts for the entire update. Separate loads and stores could lose the handler's change. |
| Copy a multiword value | Mask local virtual interrupts for the duration of the copy. Restore the previous virtual mask without recursively dispatching handlers. |
| Borrow a local object through `get_with` | Tie the reference to a live `DisabledLocalIrqGuard`. A guest preemption guard alone allows handler reentry. |

Only vOSTD can select the single-instruction path. Size alone does not qualify an arbitrary Rust `Copy` type. The safe cell API returns a copy and keeps the address calculation inside vOSTD.

### How do the two guest guards work?

A guest preemption guard delays a guest task switch. A guest IRQ guard masks virtual interrupts on the current vCPU. Neither prevents Linux from scheduling the carrier. Both counters live in the vCPU record, so the endovisor and vOSTD see the same state even when Linux migrates a carrier.

| Field in `VcpuRec` | Bit 31 | Bits 0–30 |
|---|---|---|
| `preempt_info` | 0 if the guest has requested rescheduling | Number of live guest preemption guards |
| `irq_off` | 1 while delivery is explicitly masked | Number of live guest IRQ guards |

A tick under a preemption guard can clear bit 31 of `preempt_info` to request rescheduling. After loading the base pointer, vOSTD increments or decrements the count in one local read-modify-write instruction. This preserves a request made by an intervening handler as long as the count stays in range. Dropping the guard only decrements the count. A later `might_preempt()` can act on the request when the count and the IRQ word are both zero.

Only the current vCPU and the endovisor acting on its behalf may update these fields. Remote senders use `pending`. The endovisor sets the explicit IRQ mask before redirecting execution, so another interrupt cannot overwrite the saved return address.

The IRQ word replaces both the old Boolean `irq_off` and the nesting information in `MASK_STATE[vcpu_id]`. Two cases explain the encoding.

- **Two callers mask interrupts.** Taking an outer and then an inner guard changes the count from 0 to 1 to 2. Dropping the outer guard first leaves 1. Dropping the inner guard returns it to 0. Restoring the Boolean that the outer caller saw on entry would have enabled interrupts while the inner guard was still live.
- **An interrupt handler takes a guard.** The endovisor sets the explicit bit on entry. The word goes from `0x80000000` to `0x80000001` and back when the handler takes and drops its guard. Delivery stays masked until the entry path's matching exit clears the bit. Startup uses the same rule. Only the scope that set a previously clear bit may clear it.

The last IRQ guard must preserve [delivery on unmask](../virtual-interrupts.md#delivery-when-interrupts-are-unmasked), even while a preemption guard is live. If the word is `1`, replace that last count with the explicit mask in one transition to `0x80000000`. Drain pending events without switching tasks, then clear only the explicit bit. This keeps delivery masked throughout the drain and preserves any guard acquired by a handler. If an explicit mask was already set or other guards remain, just decrement the count. A scheduler handoff transfers the existing IRQ guard to the incoming task on the same vCPU without incrementing the count.

## Alternatives and tradeoffs

All four layouts can use the scheduling guarantee above. They differ in how vOSTD finds the current cell and how much work Linux must do to change carriers.

1. **Mainline array.** Each variable has one element per possible vCPU. Follow the Linux task to the embedded record, read the vCPU ID and index the array. Linux does no extra work on a switch. Mainline still masks virtual interrupts around each generic copy, even for integers.
2. **Carrier memory via the Linux task.** Follow the top row of the diagram and load the carrier's `vrec` pointer. Add the cell's offset to that base. This removes the ID lookup and requires no new per-CPU field in Linux. Each access still follows the task and hooks pointers.
3. **Carrier memory via one GS pointer (recommended).** Publish the same `vrec` pointer on the current Linux CPU. A scalar access loads the pointer and then accesses the cell. The endovisor clears and installs a pointer on each handoff.
4. **Remapped GS window.** Map the running carrier's pages at a fixed offset from the Linux GS base. A scalar access goes directly to the cell. The port of [PR #64](https://github.com/TongmingLAIC/kernelet/pull/64) changes page-table entries and flushes the local translation lookaside buffer (TLB), the CPU's cache of address translations, on both map and unmap.

## Implementation and integration

Mainline uses Linux 6.16 and kernelet ABI 10. The proposed host change adds an aligned, eight-byte per-CPU pointer. Keep it away from fields written by other CPUs to avoid false sharing. In the vCPU record, `pending` is updated remotely. The prototype places it close to the local counters, so contention on that cache line still needs testing.

The prototype obtains `D` from the linked Linux image and verifies it at module load. We disabled kernel address randomization in the experiment. A production implementation must make the running kernel's displacement available to vOSTD and validate it before guest entry, including on randomized boots.

Version the [kernelet ABI](../the-kernelet-abi.md) when changing the meaning of `hooks_vrec_off` and adding the image's template bounds. Reject an ABI mismatch with `-EPROTO` and malformed template bounds or alignment with `-ENOEXEC`. Initialize the record with zero guards, no preemption request and the explicit IRQ mask set. Copy the relocated template before first guest entry. Verify that the endovisor's interrupt redirection and sleep checks both treat any nonzero `irq_off` as masked.

Specify the scalar operations, borrow lifetimes and indexed access in the [vOSTD API](../../vostd/README.md). Check the ABI against the loader and both languages' record layouts. Exercise incompatible images, partial allocation failures and detach during teardown before enabling the new layout by default.

## Validation and evidence

We built four layouts from [mainline at `f2f3f7640`](https://github.com/TongmingLAIC/kernelet/commit/f2f3f764084ac87ea2ce9c31ce66a100b20a5b24) after the scheduling change in PR #71. The array uses mainline's unchanged CPU-local implementation. For each experimental layout, we compared instruction sequences in separate trials, selected one implementation and used the same guest image and endovisor module for its access and handoff tests.

The host was an AMD EPYC 9335 running QEMU 10.2.1 with KVM. The VM had two processors and ran Linux 6.16.0 with `preempt=full`. All runs used the same Linux build with enough per-CPU space for the largest window. This controls for the host build but leaves the memory savings of a smaller reservation unmeasured. We rotated the order of the four layouts across five boots per layout for each benchmark.

### One guest operation

Each load or store accesses a naturally aligned cell with no guard already held. Each guard measurement covers acquisition and release. Values are **nanoseconds per iteration**. We took the median of seven rounds of 200,000 iterations in each boot, then the median across boots.

| Layout | `u32` read | `u32` write | `u64` read | `u64` write | Guest preemption guard | Guest IRQ guard |
|---|---:|---:|---:|---:|---:|---:|
| Mainline array | 2.899 | 3.629 | 2.893 | 3.633 | 1.271 | 11.372 |
| Via the Linux task | 0.528 | 0.852 | 0.528 | 0.852 | 1.522 | 5.544 |
| **One GS pointer** | **0.226** | **0.335** | **0.226** | **0.226** | **0.466** | **1.226** |
| Remapped GS window | 0.226 | 0.226 | 0.226 | 0.226 | 0.452 | 1.113 |

The empty loop took 0.226 ns per iteration. Results at that floor tell us about throughput only. A load through the pointer still depends on the preceding load of the base. A workload that immediately uses the value may expose that dependency.

The last three rows specialize integer accesses and pack IRQ state into `irq_off`. On IRQ guard acquisition a local `xadd` increments the count and returns the old word, so vOSTD can record who first masked delivery. The last-mask diagnostic also moves from a separate array into the record. Those changes contribute to the difference from mainline. Comparing the Linux task and GS pointer rows isolates the lookup more closely.

**How we measured preemption.** All four loops inline the guard operations and use unchecked local `add` and `sub` instructions. Mainline already keeps `preempt_info` in the embedded record. The Linux task prototype adds a pointer load to reach its separately allocated record. Both pointer-based prototypes fold the field offset into the memory operand. The window uses a temporary register for the GS offset.

We checked the generated instructions and tested the window on the same aligned word in a separate loop. With the displacement encoded directly in `gs:[disp32]`, an add/subtract pair took 3.181 ns. Adding a zero-valued base register to the same displacement, `gs:[reg + disp32]`, took 0.453 ns with the same instruction length and loop alignment. Reloading the offset before each `gs:[reg]` operation also took 0.453 ns. The window row above uses `gs:[reg]` for the preemption count. The effect may depend on the processor and the surrounding code.

### Many carriers sharing one Linux CPU

Each carrier ran a separate one-vCPU sandbox. We pinned equal-priority Linux FIFO carriers to one CPU and ran the controller on the other. A test-only service called `yield()` on the carrier's Linux stack. Each carrier warmed up for 1,000 turns and then yielded 10,000 times. It read one byte from each page in its working set before each yield. The zero-page runs skipped those reads.

The table reports **nanoseconds per handoff**, including the page reads, service call, Linux scheduling and endovisor callbacks. We divided elapsed time by total yields for each boot and took the median across boots.

| Layout | 2 carriers, 0 pages | 64 carriers, 0 pages | 64 carriers, 16 pages | 64 carriers, 64 pages |
|---|---:|---:|---:|---:|
| Mainline array | 238 | 312 | 361 | 744 |
| Via the Linux task | 238 | 309 | 369 | 612 |
| **One GS pointer** | **245** | **320** | **371** | **765** |
| Remapped GS window | 2,725 | 2,379 | 2,470 | 2,745 |

With 64 carriers and no extra reads, the window took 7.4 times as long per handoff as the pointer. Its small advantage on individual guard operations would have to cover about 2 µs of extra work on every turn. The Linux task path avoids publishing a pointer and had the lowest median handoff time in that case. The GS pointer shortens every lookup at a cost of about 11 ns per handoff relative to that path.

We also ran six pairs of boots with just the array and the GS pointer at 64 carriers, alternating which ran first. With zero extra reads the median within-pair difference was **+3.6 ns** for the pointer, ranging from −2.1 to +14.9 ns. With 16 pages it was −0.7 ns, ranging from −14.5 to +11.2 ns. With 64 pages the difference ranged from −165.6 to +125.3 ns and the median reversed direction relative to the main test. The loaded runs cannot establish a consistent ranking. In every 64-carrier run the Linux switch count was within two of 640,000 yields.

### Correctness across switches

In five additional boots of the single-pointer prototype, a guest task held a preemption guard, computed a cell address and waited for a virtual timer interrupt. The handler acquired an IRQ guard, forced Linux to migrate the carrier to the other CPU, updated the cell and requested guest rescheduling. Across 25 migrations, the resumed task found the same base in the new CPU's slot and read the handler's update through the address it had computed before the interrupt. The reschedule request survived release of the preemption guard.

The same tests exercised out-of-order IRQ guard drops, nesting under an explicit mask and delivery of a pending tick on release of the last IRQ guard while preemption remained disabled. They also checked both counters up to their largest representable depth. Every slot was clear at module unload.

## Open questions

**What is the end-to-end benefit?** The benchmarks separate a tight loop of guest accesses from a tight loop of Linux handoffs. Measure throughput and tail latency with many active sandboxes, including workloads that frequently consult the current guest task and send virtual interrupts across CPUs. Compare with the array using the same integer specialization to separate the benefit of the pointer from that of avoiding the generic copy.

**How should vOSTD handle counter overflow?** The [threat model](../../introduction/threat-model.md#what-can-vostd-assume-about-a-caller) permits safe callers to forget guards. The measured increments have no overflow check. If the low 31 bits wrap, the carry can corrupt the scheduling request or the explicit IRQ mask. [Issue #61](https://github.com/TongmingLAIC/kernelet/issues/61) tracks the preemption case. Resolve the boundary behavior for both counters before relying on it for safety, and remeasure any added checks across layouts.

## Decision and follow-up

The proposal recommends layout 3, the single GS pointer. It keeps a single copy of each vCPU's state and avoids changing address translations on a handoff. Review is pending. First validate pointer publication, migration and teardown against the versioned ABI. Then enable the scalar access path and evaluate the packed IRQ representation independently so each change can be measured against the same workload.
