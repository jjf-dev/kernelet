# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: [PR #69](https://github.com/TongmingLAIC/kernelet/pull/69)
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), [The kernelet ABI](../the-kernelet-abi.md)
- Implementation or experiments: [Four layouts on Linux 6.16 after PR #71](#validation-and-evidence)

## Summary

We recommend **one GS-relative pointer per Linux CPU**. It points to the vCPU record embedded in the running carrier. The endovisor allocates the carrier, the record and the carrier's copy of the static cells together. The cells immediately follow the record. The endovisor changes the pointer when Linux switches carriers. The cells, the guest preemption count and the virtual interrupt state stay at stable addresses.

This choice targets hosts where many kernelets take turns on each CPU. With 64 carriers and no extra page reads, a [handoff](#many-carriers-sharing-one-linux-cpu) took 322 ns with one pointer, 311 ns on mainline and 2,297 ns with a remapped GS window. Both GS designs reached the [measurement floor](#one-guest-operation) for integer reads.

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

![Linux current_task leads through task_struct.carrier_hooks to the carrier's hooks. The GS pointer addresses the embedded vrec. The carrier's static cells start 128 bytes after vrec in the same allocation.](2026-12-15-keep-vcpu-local-state-in-carrier-memory.png)

The top row shows how Linux finds carrier A. Linux's `current_task` points to A's `task_struct`. The task's `carrier_hooks` points to the hooks embedded in `klet_carrier`. The endovisor recovers the carrier from those hooks. The Linux task and the carrier remain separate objects.

The endovisor moves the embedded `vrec` to the end of the fixed part of `klet_carrier`. A flexible array member, `cpu_local[]`, follows it. Before first entry, the endovisor copies the image's relocated `.cpu_local` template into that array. Each static cell has the same offset within every copy of the template. The record and cells stay in that allocation until the last carrier reference is released.

The green arrow starts at `GS.base + D`. While A runs, this slot holds `&A.vrec`, the base address of A's vCPU-local memory. For a naturally aligned `u32` starting 24 bytes into the template, the proposed x86-64 read consists of two loads.

```text
base  = load_pointer(GS.base + D)
value = load_u32(base + 128 + 24)
```

The 128 bytes skip the embedded record. The cell is 152 bytes from the base, regardless of how much host data precedes `vrec`. Reading the cell needs no Linux task lookup, vCPU ID or additional pointer to the template.

This change covers static copyable cells declared with `cpu_local_cell!`. The prototype keeps dynamically constructed cells and `cpu_local!` objects in arrays, including those that support `get_on_cpu(id)`. A remote CPU raising a virtual interrupt still updates the target vCPU record's atomic `pending` field. It never follows its own GS pointer to find the target.

### What changes on a switch?

The endovisor maintains one invariant. Whenever a carrier can execute guest code on a Linux CPU, the pointer on that CPU equals the address of the carrier's `vrec`. A null slot means that no carrier owns it.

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
2. **Carrier memory via the Linux task.** The measured variant follows the task and hooks pointers, then loads the base of a separate allocation containing the record and cells. It adds the cell's offset to that base. This removes the ID lookup and requires no new per-CPU field in Linux.
3. **Carrier memory via one GS pointer (recommended).** Publish the address of the embedded record on the current Linux CPU. Store the cells in the carrier's flexible array. A scalar access loads the pointer and then accesses the cell. The endovisor clears and installs a pointer on each handoff.
4. **Remapped GS window.** Map the running carrier's pages at a fixed offset from the Linux GS base. A scalar access goes directly to the cell. The port of [PR #64](https://github.com/TongmingLAIC/kernelet/pull/64) changes page-table entries and flushes the local translation lookaside buffer (TLB), the CPU's cache of address translations, on both map and unmap.

## Implementation and integration

Mainline uses Linux 6.16 and kernelet ABI 10. The proposed host change adds an aligned, eight-byte per-CPU pointer. The endovisor still publishes the byte offset from `hooks` to the embedded record in `hooks_vrec_off`. Only its value changes.

In the prototype, the record occupies two 64-byte cache lines. The first contains `preempt_info` and `irq_off`. Remote interrupt senders write `pending` in the second line. This separates remote writes from frequent local guard updates to avoid false sharing. The C and Rust builds verify the position of `pending` and the distance from the record to the first cell.

The linker records the template's required alignment. The loader checks that it is a power of two no larger than a page and that the template fits within 1 MiB. The allocator aligns the tail to at least 64 bytes. If a cell needs stricter alignment, the allocator leaves padding **before the carrier** so the distance from `vrec` to the cells stays constant. It rounds the request to a multiple of that alignment, uses `kzalloc` for requests up to one page and `vzalloc` for larger ones. Both failed setup and final release free the original allocation with `kvfree`.

The prototype obtains `D` from the linked Linux image and verifies it at module load. We disabled kernel address randomization in the experiment. A production implementation must make the running kernel's displacement available to vOSTD and validate it before guest entry, including on randomized boots.

Version the [kernelet ABI](../the-kernelet-abi.md) for the new record layout and the template's bounds and alignment. Reject an ABI mismatch with `-EPROTO` and malformed template bounds or alignment with `-ENOEXEC`. Initialize the record with zero guards, no preemption request and the explicit IRQ mask set. Copy the relocated template before first guest entry. Verify that the endovisor's interrupt redirection and sleep checks both treat any nonzero `irq_off` as masked.

Specify the scalar operations, borrow lifetimes and indexed access in the [vOSTD API](../../vostd/README.md). Check the ABI against the loader and both languages' record layouts. Exercise incompatible images, partial allocation failures and detach during teardown before enabling the new layout by default.

## Validation and evidence

We built four layouts from [mainline at `f2f3f7640`](https://github.com/TongmingLAIC/kernelet/commit/f2f3f764084ac87ea2ce9c31ce66a100b20a5b24) after the scheduling change in PR #71. The array uses mainline's unchanged CPU-local implementation. For each experimental layout, we compared instruction sequences in separate trials, selected one implementation and used the same guest image and endovisor module for its access and handoff tests.

The host was an AMD EPYC 9335 running QEMU 10.2.1 with KVM. The VM had two processors and ran Linux 6.16.0 with `preempt=full`. All runs used the same Linux build with enough per-CPU space for the largest window. This controls for the host build but leaves the memory savings of a smaller reservation unmeasured. We rotated the order of the four layouts across five boots per layout for each benchmark.

### Memory per carrier

The benchmark image contained 80 bytes of static cells. We measured the slab object size with `ksize` and counted the data pages requested from `vzalloc`. The numbers cover the carrier and its vCPU-local storage, excluding allocator metadata, page tables and the per-CPU reservation.

| Single-pointer prototype | Allocation for the carrier | Separate record and cells | Total per carrier |
|---|---:|---:|---:|
| Separate allocation | 512 B | 8,192 B | 8,704 B |
| Embedded record and tail | 1,024 B | None | 1,024 B |

The old prototype reserved a full page for the record, so even 80 bytes of cells required a second page. The new carrier has 448 fixed bytes including the record. Adding the cells and rounding to a cache-line boundary gives a 576-byte request in a 1,024-byte slab object. This saves **7.5 KiB per carrier** for this image. The saving depends on the template size and alignment of the guest kernel.

### One guest operation

Each load or store accesses a naturally aligned cell with no guard already held. Each guard measurement covers acquisition and release. Values are **nanoseconds per iteration**. We took the median of seven rounds of 200,000 iterations in each boot, then the median across boots.

| Layout | `u32` read | `u32` write | `u64` read | `u64` write | Guest preemption guard | Guest IRQ guard |
|---|---:|---:|---:|---:|---:|---:|
| Mainline array | 2.895 | 3.631 | 2.889 | 3.634 | 1.270 | 11.372 |
| Via the Linux task | 0.528 | 0.851 | 0.529 | 0.852 | 1.523 | 5.557 |
| **One GS pointer** | **0.226** | **0.226** | **0.226** | **0.226** | **0.466** | **1.231** |
| Remapped GS window | 0.226 | 0.226 | 0.226 | 0.226 | 0.475 | 1.097 |

The empty loop took 0.226 ns per iteration. Results at that floor tell us about throughput only. A load through the pointer still depends on the preceding load of the base. A workload that immediately uses the value may expose that dependency.

The last three rows specialize integer accesses and pack IRQ state into `irq_off`. On IRQ guard acquisition a local `xadd` increments the count and returns the old word, so vOSTD can record who first masked delivery. The last-mask diagnostic also moves from a separate array into the record. Those changes contribute to the difference from mainline. The Linux task and GS pointer rows also differ in how they allocate the record. Their difference includes both placement and lookup costs.

**How we measured preemption.** All four loops inline the guard operations and use unchecked local `add` and `sub` instructions. Mainline already keeps `preempt_info` in the embedded record. The Linux task prototype adds a pointer load to reach its separately allocated record. Both pointer-based prototypes fold the field offset into the memory operand. The window uses a temporary register for the GS offset.

We checked the generated instructions and tested the window on the same aligned word in a separate loop. With the displacement encoded directly in `gs:[disp32]`, an add/subtract pair took 3.181 ns. Adding a zero-valued base register to the same displacement, `gs:[reg + disp32]`, took 0.453 ns with the same instruction length and loop alignment. Reloading the offset before each `gs:[reg]` operation also took 0.453 ns. The window row above uses `gs:[reg]` for the preemption count. The effect may depend on the processor and the surrounding code.

### Many carriers sharing one Linux CPU

Each carrier ran a separate one-vCPU sandbox. We pinned equal-priority Linux FIFO carriers to one CPU and ran the controller on the other. A test-only service called `yield()` on the carrier's Linux stack. Each carrier warmed up for 1,000 turns and then yielded 10,000 times. It read one byte from each page in its working set before each yield. The zero-page runs skipped those reads.

The table reports **nanoseconds per handoff**, including the page reads, service call, Linux scheduling and endovisor callbacks. We divided elapsed time by total yields for each boot and took the median across boots. In every 64-carrier run the Linux switch count was within two of 640,000 yields.

| Layout | 2 carriers, 0 pages | 64 carriers, 0 pages | 64 carriers, 16 pages | 64 carriers, 64 pages |
|---|---:|---:|---:|---:|
| Mainline array | 240 | 311 | 361 | 759 |
| Via the Linux task | 236 | 311 | 371 | 688 |
| **One GS pointer** | **244** | **322** | **376** | **762** |
| Remapped GS window | 2,720 | 2,297 | 2,494 | 2,861 |

With 64 carriers and no extra reads, a handoff with the remapped window took 7.1 times as long as one with the pointer. The window would have to recover about 2 µs of additional work on each turn through faster cell accesses. The GS pointer shortened the lookup relative to the Linux task path and added about 11 ns per handoff in this run.

We repeated the 64-carrier test in six pairs of boots with the array and the GS pointer, alternating which ran first. The median within-pair cost of the pointer relative to the array was +5.1 ns with no page reads, +13.5 ns with 16 pages and +4.1 ns with 64 pages. With 64 pages the differences ranged from −6.7 to +17.5 ns. The results cover a synthetic rotation on one CPU. They do not bound the overhead of a real deployment.

A second set of six pairs compared only the two GS pointer implementations. With no extra reads, the embedded layout cost a median of 3.2 ns more per handoff than the separate allocation, with differences from −2.6 to +14.1 ns. With 64 pages the differences spanned −51.0 to +181.8 ns. The reliable benefit of the tail is its smaller allocation for this image. The test also changes the placement of `pending`, and the timing does not isolate that effect.

### Correctness across switches

In five additional boots of the single-pointer prototype, a guest task held a preemption guard, computed a cell address and waited for a virtual timer interrupt. The handler acquired an IRQ guard, forced Linux to migrate the carrier to the other CPU, updated the cell and requested guest rescheduling. Across 25 migrations, the resumed task found the same base in the new CPU's slot and read the handler's update through the address it had computed before the interrupt. The reschedule request survived release of the preemption guard.

A separate image included a 64 KiB cell with 4 KiB alignment. The test checked the alignment and initial data on every page, including the final byte. The combined allocation occupied 19 pages.

The migration tests also exercised out-of-order IRQ guard drops, nesting under an explicit mask and delivery of a pending tick on release of the last IRQ guard while preemption remained disabled. They also checked both counters up to their largest representable depth. Every slot was clear at module unload.

## Open questions

**What is the end-to-end benefit?** The benchmarks separate a tight loop of guest accesses from a tight loop of Linux handoffs. Measure throughput and tail latency with many active sandboxes, including workloads that frequently consult the current guest task and send virtual interrupts across CPUs. Compare with the array using the same integer specialization to separate the benefit of the pointer from that of avoiding the generic copy.

**How should vOSTD handle counter overflow?** The [threat model](../../introduction/threat-model.md#what-can-vostd-assume-about-a-caller) permits safe callers to forget guards. The measured increments have no overflow check. If the low 31 bits wrap, the carry can corrupt the scheduling request or the explicit IRQ mask. [Issue #61](https://github.com/TongmingLAIC/kernelet/issues/61) tracks the preemption case. Resolve the boundary behavior for both counters before relying on it for safety, and remeasure any added checks across layouts.

## Decision and follow-up

The proposal recommends layout 3, the single GS pointer. It keeps a single copy of each vCPU's state and avoids changing address translations on a handoff. Review is pending. First validate pointer publication, migration and teardown against the versioned ABI. Then enable the scalar access path and evaluate the packed IRQ representation independently so each change can be measured against the same workload.
