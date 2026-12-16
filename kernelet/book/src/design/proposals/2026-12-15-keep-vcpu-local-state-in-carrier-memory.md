# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: [PR #69](https://github.com/TongmingLAIC/kernelet/pull/69)
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), [The kernelet ABI](../the-kernelet-abi.md)
- Implementation or experiments: [Implementation PR #76](https://github.com/TongmingLAIC/kernelet/pull/76) and [four layouts on Linux 6.16 after PR #71](#validation-and-evidence)

## Summary

We recommend **one GS-relative pointer per Linux CPU**. It points to the vCPU record embedded in the running carrier. The endovisor allocates the carrier, the record and the carrier's copy of the static cells together. The cells immediately follow the record. The endovisor changes the pointer when Linux switches carriers. The cells, the guest preemption count and the virtual interrupt state stay at stable addresses.

This choice targets hosts where many kernelets take turns on each CPU. With 64 carriers and no extra page reads, a [handoff](#many-carriers-sharing-one-linux-cpu) took 309 ns with one pointer, 317 ns on mainline and 2,372 ns with a remapped GS window. Both GS designs reached the [measurement floor](#one-guest-operation) for integer reads.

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

The green arrow starts at `GS.base + D`. While A runs, this slot holds `&A.vrec`, the base address of A's vCPU-local memory. The boot arguments supply the displacement `D` at run time. Once vOSTD has loaded that integer, reading a naturally aligned `u32` starting 24 bytes into the template takes two loads.

```text
base  = load_pointer(GS.base + D)
value = load_u32(base + 128 + 24)
```

The 128 bytes skip the embedded record. The cell is 152 bytes from the base, regardless of how much host data precedes `vrec`. Reading the cell needs no Linux task lookup, vCPU ID or additional pointer to the template.

This change covers static copyable cells declared with `cpu_local_cell!`. The design keeps dynamically constructed cells and `cpu_local!` objects in arrays, including those that support `get_on_cpu(id)`. A remote CPU raising a virtual interrupt still updates the target vCPU record's atomic `pending` field. It never follows its own GS pointer to find the target.

### What changes on a switch?

The endovisor maintains one invariant. Whenever a carrier can execute guest code on a Linux CPU, the pointer on that CPU equals the address of the carrier's `vrec`. A null slot means that no carrier owns it.

| Event | Slot on CPU 0 | Slot on CPU 1 |
|---|---|---|
| A starts on CPU 0 | A’s base | Null |
| Linux switches A out | Null | Null |
| Linux switches B in on CPU 0 | B’s base | Null |
| A resumes on CPU 1 | B’s base | A’s base |

The [preemption notifiers](../virtual-interrupts.md#the-watch-timer) in `endovisor/sched.c` clear the outgoing pointer and publish the incoming pointer before rearming the watch timer. Registering a notifier does not trigger a switch-in, so the endovisor also installs the pointer on first attachment. It clears the slot on detach before the allocation can be released.

The endovisor uses a Linux per-CPU pointer store. It disables host preemption around notifier registration and removal so the update stays on the same CPU. The switch callbacks already run with preemption disabled. Ordinary guest accesses leave host hardware interrupts enabled if they were enabled on entry. A handoff requires no page-table updates, and no general-purpose register is reserved.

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

Each call to `irq::disable_local()` looks up the record once. It increments the count and, on the first transition from enabled to masked, records the caller in `last_irq_mask`. The guard stores no pointer. Dropping it looks up the current record again and reuses that address for the state check, pending check and mask updates. Resolving the address separately on release also covers a guard transferred by the scheduler. This reduces six lookups to two on the common path with no nested guard or pending event. The interrupt dispatcher can perform additional lookups when there is work to deliver.

The IRQ word replaces both the old Boolean `irq_off` and the nesting information in `MASK_STATE[vcpu_id]`. Two cases explain the encoding.

- **Two callers mask interrupts.** Taking an outer and then an inner guard changes the count from 0 to 1 to 2. Dropping the outer guard first leaves 1. Dropping the inner guard returns it to 0. Restoring the Boolean that the outer caller saw on entry would have enabled interrupts while the inner guard was still live.
- **An interrupt handler takes a guard.** The endovisor sets the explicit bit on entry. The word goes from `0x80000000` to `0x80000001` and back when the handler takes and drops its guard. Delivery stays masked until the entry path's matching exit clears the bit. Startup uses the same rule. Only the scope that set a previously clear bit may clear it.

The last IRQ guard must preserve [delivery on unmask](../virtual-interrupts.md#delivery-when-interrupts-are-unmasked), even while a preemption guard is live. If the word is `1`, replace that last count with the explicit mask in one transition to `0x80000000`. Drain pending events without switching tasks, then clear only the explicit bit. This keeps delivery masked throughout the drain and preserves any guard acquired by a handler. If an explicit mask was already set or other guards remain, just decrement the count. A scheduler handoff transfers the existing IRQ guard to the incoming task on the same vCPU without incrementing the count.

## Alternatives and tradeoffs

1. **Mainline array.** Each static variable has one element per possible vCPU. vOSTD follows Linux's current task to the carrier, reads the vCPU ID and indexes the array. Every generic copy temporarily masks local virtual interrupts. Mainline already stores `preempt_info` and `irq_off` in the embedded record. Its separate `MASK_STATE` and `LAST_MASK` arrays hold nesting and diagnostic information.
2. **Carrier tail via the Linux task.** Move static cells after the embedded record. Read `current_task` through GS and follow `task_struct.carrier_hooks` into the carrier. Add the offset from the hooks to the record. The host publishes these offsets at boot and needs no extra per-CPU pointer.
3. **Carrier tail via one GS pointer.** Keep the same carrier layout as option 2. Publish the record address on each host CPU while its carrier runs. This saves the task lookup and costs a pointer update on switch-out and switch-in.
4. **Remapped GS window.** Map the running carrier's pages at a fixed displacement from the Linux GS base. The value is directly addressable. The port of [PR #64](https://github.com/TongmingLAIC/kernelet/pull/64) updates page tables and invalidates cached address translations on every handoff.

The arrows show the route to one value. The number in parentheses counts **dependent pointer reads** before the value access. Adding a field offset, reading the GS displacement and reading an integer index do not count as pointer reads. In particular, `vrec` is a field inside `klet_carrier`. Reaching it from the hooks takes only an addition.

| Layout | Static cell lookup | Preemption word lookup |
|---|---|---|
| 1. Array | GS → `task_struct` → `klet_carrier.hooks` → embedded `vrec.vcpu_id` → `slots[id]` (2 plus one index read) | GS → `task_struct` → `klet_carrier.hooks` → embedded `vrec.preempt_info` (2) |
| 2. Linux task | GS → `task_struct` → `klet_carrier.hooks` → embedded `vrec` + cell offset (2) | Same route to `vrec` + field offset (2) |
| 3. One GS pointer | GS → `vrec` + cell offset (1) | GS → `vrec` + field offset (1) |
| 4. GS window | GS + window and cell offsets (0) | GS + window and field offsets (0) |

## Implementation and integration

The endovisor module defines one eight-byte per-CPU pointer. While pinned to one Linux CPU it computes the difference between the address of the local slot and the kernel GS base, checks that it agrees with the per-CPU symbol, and rejects zero. The displacement can vary with the running host. The guest needs no Linux structure offsets or build-time kernel address.

Kernelet image ABI 11 replaces the three lookup offsets of ABI 10 with `BootArgs.gs_vrec`. The record occupies two 64-byte cache lines. Remote senders post interrupts to `pending` on the second line, away from `preempt_info` and `irq_off` on the first. C and Rust check the position of `pending` and the record size. C also checks that the cells start immediately after the record.

The image entry table supplies the template bounds through two relative relocations. The linker emits a four-byte alignment value immediately after the template. The loader checks that the interval and trailer lie in writable, file-backed data, that the start is page aligned, that the size is at most 1 MiB and that the alignment is a power of two no larger than one page. Registration rejects a version mismatch with `EPROTO` and invalid template metadata with `ENOEXEC`.

The allocator aligns the tail to at least 64 bytes. When the template requires stricter alignment, padding goes **before the carrier**, preserving the distance from the record to the cells. The endovisor rounds the request up to a multiple of the alignment, uses `kzalloc` up to one page and `vzalloc` for larger requests, and frees the original pointer with `kvfree`. Carrier creation can precede image mapping. Each vCPU copies its template once at bootstrap, after relocation and before entering guest code.

## Validation and evidence

We compared four builds based on [mainline at `f2f3f7640`](https://github.com/TongmingLAIC/kernelet/commit/f2f3f764084ac87ea2ce9c31ce66a100b20a5b24) after PR #71. Layouts 2 and 3 use the same tail allocation, scalar access code and packed IRQ state. Layout 3 uses the module's run-time GS displacement. All four builds keep the mainline inlining policy for the guard entry points. The experiment changes neither the interrupt dispatch policy nor guest scheduling.

The host was an AMD EPYC 9335 running QEMU 10.2.1 with KVM. Each VM had two processors and ran Linux 6.16 with `preempt=full`. The comparison used one host build with kernel address randomization disabled and space reserved for the largest window, rotating the order over five boots per layout. Only layout 4 used that window. The proposed implementation needs no window reservation.

### Memory per carrier

The pointer test image has an 80-byte template. Its carrier has 448 fixed bytes including the record. Rounding the combined 528 bytes up to 64-byte alignment gives a 576-byte request. The slab allocator used 1,024 bytes for this request in the allocation test. The earlier prototype allocated a 512-byte carrier and two pages separately because its cells started a page after the record. Embedding the record and cells saved 7.5 KiB per carrier for that image. The saving depends on template size and alignment.

### One guest operation

Each cell operation starts without a guard. Each guard measurement includes acquisition and release. Values are **nanoseconds per iteration**, taking the median of seven rounds of 200,000 iterations in each boot, then the median across boots.

| Layout | `u32` read | `u32` write | `u64` read | `u64` write | Guest preemption guard | Guest IRQ guard |
|---|---:|---:|---:|---:|---:|---:|
| 1. Array | 2.903 | 3.639 | 2.896 | 3.635 | 1.270 | 11.394 |
| 2. Linux task | 0.431 | 0.692 | 0.418 | 0.692 | 1.270 | 4.328 |
| **3. One GS pointer** | **0.226** | **0.226** | **0.226** | **0.226** | **0.649** | **4.334** |
| 4. GS window | 0.226 | 0.226 | 0.226 | 0.226 | 0.490 | 1.096 |

The empty loop also took 0.226 ns. Independent iterations can overlap, so a result at that floor does not establish the latency of a dependent load. The guard columns include the work each implementation performs. In particular, the array uses two locked updates of `MASK_STATE`. Layouts 2 and 3 check the IRQ depth before incrementing it, update a local word and reuse the record within each operation. Their IRQ timings were nearly identical. The window prototype uses a different control path. These columns cannot isolate the cost of a pointer read.

### Dependent reads

A separate loop puts the starting GS displacement in a private `u64` cell. The value returned by each iteration supplies the address for the next GS load. We prepared integer offsets before the loop and verified the dependency in the generated instructions. This measures a hot address lookup and value read, excluding generic copy protection and guard code.

| Layout | Independent reads (ns) | Dependent reads (ns) |
|---|---:|---:|
| 1. Array | 0.302 | 4.102 |
| 2. Linux task | 0.226 | 2.957 |
| **3. One GS pointer** | **0.226** | **2.050** |
| 4. GS window | 0.226 | 1.130 |

The pointer adds 0.920 ns relative to the window on this processor. Following the Linux task adds another 0.907 ns. The array also reads the vCPU ID before indexing its cell.

### Many carriers sharing one Linux CPU

Each carrier ran a different one-vCPU sandbox. Equal-priority Linux FIFO carriers shared one CPU while the controller ran on the other. A test-only service called `yield()` on the carrier's Linux stack. Each carrier warmed up for 1,000 turns and yielded 10,000 times. It read one byte from each page in its working set before each yield. The zero-page runs skipped those reads.

The table gives **nanoseconds per handoff**, including the page reads, service call, Linux scheduling and endovisor callbacks. We divided elapsed time by total yields for each boot and took the median across boots. Each 64-carrier run recorded within two Linux switches of 640,000 yields.

| Layout | 2 carriers, 0 pages | 64 carriers, 0 pages | 64 carriers, 16 pages | 64 carriers, 64 pages |
|---|---:|---:|---:|---:|
| 1. Array | 239 | 317 | 366 | 764 |
| 2. Linux task | 237 | 314 | 392 | 782 |
| **3. One GS pointer** | **238** | **309** | **374** | **762** |
| 4. GS window | 2,726 | 2,372 | 2,480 | 2,904 |

With 64 carriers and no extra reads, the pointer took 304–321 ns across boots and the array took 305–332 ns. The ranges overlap. The window cost about 2.06 µs more per handoff than the pointer in this workload. These synthetic rotations do not predict application tail latency.

### Correctness across switches

In five additional boots, a task held a guest preemption guard and computed a cell address. A timer handler took a guest IRQ guard, forced Linux to migrate the carrier, updated the cell and requested guest rescheduling. Across 25 migrations, the task found the same record and saw the handler's update at the saved address. The rescheduling request survived release of the preemption guard. The test also covered out-of-order release, nesting under the explicit mask and delivery of a pending tick with guest preemption disabled.

## Open questions

How much do real applications benefit when many active sandboxes share a CPU? The next comparison should measure throughput and tail latency under that load. The array baseline still uses a generic copy, so part of the scalar improvement comes from specializing integer access.

## Decision and follow-up

Use layout 3 for static copyable cells. Keep one authoritative record and one copy of the cells in the carrier. Publish only the record pointer on a Linux CPU. Keep the existing scheduling and interrupt delivery rules, including the inlining policy of the IRQ guard API. The implementation is reviewed separately. The existing preemption count overflow question remains tracked by [issue #61](https://github.com/TongmingLAIC/kernelet/issues/61).
