# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: [PR #69](https://github.com/TongmingLAIC/kernelet/pull/69)
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), [The kernelet ABI](../the-kernelet-abi.md), [Endovisor interfaces](../../endovisor/README.md), [vOSTD API](../../vostd/README.md)
- Implementation or experiments: [Implementation PR #76](https://github.com/TongmingLAIC/kernelet/pull/76) and [four layouts on Linux 6.16 after PR #71](#validation-and-evidence)

## Summary

We recommend **one GS-relative pointer per Linux CPU**. It points to the vCPU record embedded in the running carrier. The endovisor allocates the carrier, the record and the carrier's copy of the static cells together. The cells immediately follow the record. The endovisor changes the pointer when Linux switches carriers. The cells, the guest preemption count and the virtual interrupt state stay at stable addresses.

This choice targets hosts where many kernelets take turns on each CPU. With 64 carriers and no extra page reads, a [handoff](#many-carriers-sharing-one-linux-cpu) took 311 ns with one pointer, 316 ns on mainline and 2,326 ns with a remapped GS window. Both GS designs reached the [measurement floor](#one-guest-operation) for integer reads.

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

`cpu_local_cell!` now declares a `StaticCpuLocalCell<T>`. Its `load` and `store` methods take `&'static self` because vOSTD uses the static template's address to compute the cell offset. Each access resolves the current carrier's copy separately.

For example, if `COUNTER` holds a `u64`, callers can still write `COUNTER.load()`. A helper that reads the counter through `&COUNTER` must change its parameter type from `&CpuLocalCell<u64>` to `&'static StaticCpuLocalCell<u64>`. Dynamically constructed cells keep the type `CpuLocalCell<T>`.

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
| 4. GS window | GS + window offset + cell offset (0) | GS + window offset + `preempt_info` offset (0) |

## Implementation and integration

The endovisor module defines one eight-byte per-CPU pointer. While pinned to one Linux CPU it computes the difference between the address of the local slot and the kernel GS base, checks that it agrees with the per-CPU symbol, and rejects zero. The displacement can vary with the running host. The guest needs no Linux structure offsets or build-time kernel address.

Kernelet image ABI 11 replaces the three lookup offsets of ABI 10 with `BootArgs.gs_vrec`. The record occupies two 64-byte cache lines. Remote senders post interrupts to `pending` on the second line, away from `preempt_info` and `irq_off` on the first. C and Rust check the position of `pending` and the record size. C also checks that the cells start immediately after the record.

The image entry table supplies the template bounds through two relative relocations. The linker emits a four-byte alignment value immediately after the template. The loader checks that the interval and trailer lie in writable, file-backed data, that the start is page aligned, that the size is at most 1 MiB and that the alignment is a power of two no larger than one page. Registration rejects a version mismatch with `EPROTO` and invalid template metadata with `ENOEXEC`.

The allocator aligns the tail to at least 64 bytes. When the template requires stricter alignment, padding goes **before the carrier**, preserving the distance from the record to the cells. The endovisor rounds the request up to a multiple of the alignment, uses `kzalloc` up to one page and `vzalloc` for larger requests, and frees the original pointer with `kvfree`. Carrier creation can precede image mapping. Each vCPU copies its template once at bootstrap, after relocation and before entering guest code.

Rebuild the endovisor and guest image together when moving to ABI 11. On acceptance, update both component specifications.

- **Endovisor interfaces** will specify the image metadata, `BootArgs.gs_vrec`, record layout, version compatibility and registration errors. Test registration against an ABI 11 endovisor. An ABI 10 image should yield `EPROTO`. An ABI 11 image with invalid template bounds should yield `ENOEXEC`.
- **vOSTD API** will specify the static cell signatures and the guard required by `CpuLocal::get_with`. Check that both `COUNTER.load()` and the updated helper compile, and that Rust rejects a borrow that outlives its `DisabledLocalIrqGuard`.

## Validation and evidence

We compared four builds based on [mainline at `f2f3f7640`](https://github.com/TongmingLAIC/kernelet/commit/f2f3f764084ac87ea2ce9c31ce66a100b20a5b24) after PR #71. Layouts 2 and 3 use the same tail allocation, scalar access code and packed IRQ state. Layout 3 uses the module's run-time GS displacement. Layouts 2 and 3 inline the static cell accessors and give the compiler an inlining hint for preemption guards and the local IRQ count helpers. The IRQ guard API and interrupt handlers retain their original inlining policy. Guest scheduling and interrupt delivery follow the same rules in all four builds.

The host was an AMD EPYC 9335 running QEMU 10.2.1 with KVM. Each VM had two processors and ran Linux 6.16 with `preempt=full`. The comparison used one host build with kernel address randomization disabled and space reserved for the largest window, rotating the order over five boots per layout. Only layout 4 used that window. The proposed implementation needs no window reservation.

### Memory per carrier

The pointer test image has an 80-byte template. Its carrier has 448 fixed bytes including the record. Rounding the combined 528 bytes up to 64-byte alignment gives a 576-byte request. The slab allocator used 1,024 bytes for this request in the allocation test. The earlier prototype allocated a 512-byte carrier and two pages separately because its cells started a page after the record. Embedding the record and cells saved 7.5 KiB per carrier for that image. The saving depends on template size and alignment.

### One guest operation

Each cell operation starts without a guard. Each guard measurement includes acquisition and release. Values are **nanoseconds per iteration**, taking the median of seven rounds of 200,000 iterations in each boot, then the median across boots.

| Layout | `u32` read | `u32` write | `u64` read | `u64` write | Guest preemption guard | Guest IRQ guard |
|---|---:|---:|---:|---:|---:|---:|
| 1. Array | 2.900 | 3.642 | 2.896 | 3.640 | 1.258 | 11.399 |
| 2. Linux task | 0.417 | 0.692 | 0.417 | 0.693 | 1.046 | 1.612 |
| **3. One GS pointer** | **0.226** | **0.226** | **0.226** | **0.226** | **0.523** | **1.019** |
| 4. GS window | 0.226 | 0.226 | 0.226 | 0.227 | 0.528 | 1.113 |

The empty loop also took 0.226 ns. Independent iterations can overlap, so a result at that floor does not establish the latency of a dependent load. The guard columns include the work each implementation performs. In particular, the array uses two locked updates of `MASK_STATE`. Layouts 2 and 3 check the IRQ depth before incrementing it, update a local word and reuse the record within each operation. The window prototype uses a different control path. These columns cannot isolate the cost of a pointer read. The window’s preemption timings ranged from 0.453 to 0.567 ns across boots, which includes the single-pointer median.

### How close is a guard pair to Linux?

We ran the fixed-offset prototype and two builds of [PR #76](https://github.com/TongmingLAIC/kernelet/pull/76) alongside a Linux 6.16 kernel module. In each boot, the module timed Linux's own operations in task context before the carrier ran the guest benchmark. The task could be preempted but stayed on one CPU. Interrupts were enabled at the start of each batch. We rotated the three images over seven boots each, using the same seven rounds of 200,000 iterations per boot. Values are **nanoseconds per disable/restore pair**.

| Single-pointer build | vOSTD preemption | Linux preemption | vOSTD virtual IRQ | Linux IRQ off/on | Linux IRQ save/restore |
|---|---:|---:|---:|---:|---:|
| Fixed-offset PoC | 0.466 | 0.453 | 1.233 | 3.624 | 3.697 |
| Four-layout build (`df2dcbe91`) | 0.523 | 0.453 | 1.019 | 3.641 | 3.692 |
| Ordinary inline hints (`b0c199536`) | 0.523 | 0.453 | 1.018 | 3.640 | 3.694 |

Linux's `preempt_disable()` and `preempt_enable()` update the current CPU's count directly through GS. Enabling preemption also checks whether Linux should schedule. The prototype took about 3% longer than Linux. The current implementation took 0.070 ns longer per pair (about 15%). These tight loops measure throughput. Linux provides a reference for direct per-CPU access, and the exact cost depends on the processor and kernel build.

Linux's `local_irq_disable()` and `local_irq_enable()` execute `cli` and `sti` when the caller knows interrupts were enabled. The `local_irq_save()` and `local_irq_restore()` pair also saves and tests the previous interrupt flag. Both control the Linux CPU's hardware interrupt flag as seen under KVM. vOSTD updates a word that controls delivery to one vCPU. Linux can still interrupt the carrier, so the Linux IRQ timings serve only as a scale reference.

### What does a run-time GS offset cost?

When acquiring a preemption guard, vOSTD reads the GS displacement once. Zero means that the boot CPU has yet to publish it. Otherwise the same value selects the GS slot. The processor adds the field offset as part of the instruction that changes the count. Release repeats this lookup, so the guard stores no address.

In a separate comparison, we rotated three builds over seven boots each. Rebuilding the [original implementation](https://github.com/TongmingLAIC/kernelet/commit/db3fc9562159e65da6f3540977cf1cd341a29cdd) gave 0.791 ns per preemption guard pair (0.679–0.792 ns across boots). An earlier build of that revision measured 0.649 ns. The [optimized implementation](https://github.com/TongmingLAIC/kernelet/commit/df2dcbe913b8426937ab3d1559c89fc4b0639bcf) took 0.523 ns (0.523–0.537 ns). Encoding the displacement directly in the GS load reduced the median by another 0.057 ns to 0.466 ns. This last build checked that the module had received the expected slot before allowing a guest to start. The deployed module can receive a different slot, so we keep the run-time lookup.

### Dependent reads

A separate loop puts the starting GS displacement in a private `u64` cell. The value returned by each iteration supplies the address for the next GS load. We prepared integer offsets before the loop and verified the dependency in the generated instructions. This measures a hot address lookup and value read, excluding generic copy protection and guard code.

| Layout | Independent reads (ns) | Dependent reads (ns) |
|---|---:|---:|
| 1. Array | 0.302 | 4.101 |
| 2. Linux task | 0.226 | 2.965 |
| **3. One GS pointer** | **0.226** | **2.051** |
| 4. GS window | 0.226 | 1.132 |

The pointer adds 0.919 ns relative to the window on this processor. Following the Linux task adds another 0.914 ns. The array also reads the vCPU ID before indexing its cell.

### Many carriers sharing one Linux CPU

Each carrier ran a different one-vCPU sandbox. Equal-priority Linux FIFO carriers shared one CPU while the controller ran on the other. A test-only service called `yield()` on the carrier's Linux stack. Each carrier warmed up for 1,000 turns and yielded 10,000 times. It read one byte from each page in its working set before each yield. The zero-page runs skipped those reads.

The table gives **nanoseconds per handoff**, including the page reads, service call, Linux scheduling and endovisor callbacks. We divided elapsed time by total yields for each boot and took the median across boots. Across 640,000 yields per 64-carrier run, Linux recorded between 640,000 and 640,003 switches.

| Layout | 2 carriers, 0 pages | 64 carriers, 0 pages | 64 carriers, 16 pages | 64 carriers, 64 pages |
|---|---:|---:|---:|---:|
| 1. Array | 237 | 316 | 368 | 745 |
| 2. Linux task | 236 | 310 | 368 | 757 |
| **3. One GS pointer** | **239** | **311** | **372** | **758** |
| 4. GS window | 2,706 | 2,326 | 2,491 | 2,880 |

With 64 carriers and no extra reads, the pointer took 308–323 ns across boots and the array took 307–325 ns. The ranges overlap. The window cost about 2.01 µs more per handoff than the pointer in this workload. These synthetic rotations do not predict application tail latency.

### Correctness across switches

In five additional boots, a task held a guest preemption guard and computed a cell address. A timer handler took a guest IRQ guard, forced Linux to migrate the carrier, updated the cell and requested guest rescheduling. Across 25 migrations, the task found the same record and saw the handler's update at the saved address. The rescheduling request survived release of the preemption guard. The test also covered out-of-order release, nesting under the explicit mask and delivery of a pending tick with guest preemption disabled.

## Open questions

How much do real applications benefit when many active sandboxes share a CPU? The next comparison should measure throughput and tail latency under that load. The array baseline still uses a generic copy, so part of the scalar improvement comes from specializing integer access.

## Decision and follow-up

Use layout 3 for static copyable cells. Keep one authoritative record and one copy of the cells in the carrier. Publish only the record pointer on a Linux CPU. Keep the existing scheduling and interrupt delivery rules, including the inlining policy of the IRQ guard API. The implementation is reviewed separately. The existing preemption count overflow question remains tracked by [issue #61](https://github.com/TongmingLAIC/kernelet/issues/61).
