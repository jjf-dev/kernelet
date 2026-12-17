# 2026-12-15 Keep vCPU-local state in carrier memory

- Status: Under review
- Author(s): Jianfeng Jiang
- Discussion: [Alternatives and tradeoffs](#alternatives-and-tradeoffs)
- Affected chapters: [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Virtual interrupts](../virtual-interrupts.md), [Sharing a processor politely](../sharing-a-processor-politely.md), [The kernelet ABI](../the-kernelet-abi.md), [Endovisor interfaces](../../endovisor/README.md), [vOSTD API](../../vostd/README.md)
- Implementation or experiments: [Five vCPU-local layouts on Linux 6.16](#validation-and-evidence)

## Summary

**Keep each vCPU’s data in its carrier. When Linux switches carriers, change one pointer.**

A carrier is the Linux thread that runs a guest vCPU.
Suppose carriers A and B take turns on one host CPU.
Each guest calls its processor vCPU 0.
How can the same instruction in each guest find its own current task?

On x86-64, Linux uses the GS base to address data local to each host CPU.
Give each CPU one eight-byte slot there.
While A runs, the slot points to A’s vCPU record. When B takes over, it points to B’s record.
To read the current task pointer, the guest loads the record address through GS and reads the field at a fixed offset.
The variables stay in place, even if Linux moves the carrier to another CPU.

## Alternatives and tradeoffs

How much does a faster read cost at switch time?
We measured dependent reads and handoffs among 64 carriers on one CPU with no extra page reads (medians, Linux 6.16).

| Layout | How the guest finds a variable | Extra work at handoff | Ordinary cell read (ns) | Handoff (ns) |
|---|---|---|---:|---:|
| 1. Array | Follow the Linux task to the carrier, then index an array by vCPU ID. | None | 4.106 | 309 |
| 2. Linux task | Find the carrier’s data via the Linux task. | None | 2.991 | 311 |
| **3. One GS pointer** | **Load the carrier’s vCPU record address through GS. Add a fixed offset.** | **Update one pointer** | **2.047** | **308** |
| 4. GS window | Read a carrier page at a fixed GS offset. | Remap pages and flush translations | 1.145 | 2,276 |
| 5. Two GS slots | Use layout 3 plus a slot for the preemption count and IRQ mask. | Update the pointer and swap two fields | 2.052 | 318 |

<div class="recap">

**One pointer halves read time** versus the mainline array at nearly the same handoff cost.
The window saves another 0.90 ns per read but adds 1.97 µs per handoff.
A second slot saves 0.07 ns per preemption guard pair without speeding up ordinary reads.

</div>

## Validation and evidence

### How many pointers does each access follow?

The arrows show which pointers the guest follows.
The count in parentheses excludes integer index reads, fixed offsets and the final value read.
The vCPU record (`vrec`) is embedded in the carrier, so the guest reaches it from the carrier’s hooks by adding an offset.

| Layout | Path to an ordinary variable | Path to the preemption count |
|---|---|---|
| 1. Array | GS → `task_struct` → carrier hooks → `vrec.vcpu_id` → array element (2 + ID) | GS → `task_struct` → carrier hooks → `vrec` + offset (2) |
| 2. Linux task | GS → `task_struct` → carrier hooks → `vrec` + offset (2) | Same path, different offset (2) |
| **3. One GS pointer** | **GS → `vrec` + offset (1)** | **GS → `vrec` + offset (1)** |
| 4. GS window | GS + window offset + variable offset (0) | GS + window offset + field offset (0) |
| 5. Two GS slots | GS → `vrec` + offset (1) | GS + second slot offset (0) |

Bypassing the Linux task saves 0.94 ns per dependent read (layouts 2 and 3).
The second slot bypasses the record pointer only for the two control fields.

### One guest operation

These measurements use the guest API. Each read or write starts without a guard.
A **preemption guard** delays guest task switching.
An **IRQ guard** masks virtual interrupts on the current vCPU.
The guard columns include both acquisition and release. All values are **nanoseconds per iteration**.

| Layout | `u32` read | `u32` write | `u64` read | `u64` write | Guest preemption guard | Guest IRQ guard |
|---|---:|---:|---:|---:|---:|---:|
| 1. Array | 2.896 | 3.638 | 2.890 | 3.626 | 1.262 | 11.375 |
| 2. Linux task | 0.417 | 0.692 | 0.417 | 0.692 | 1.061 | 2.248 |
| **3. One GS pointer** | **0.226** | **0.226** | **0.226** | **0.226** | **0.522** | **1.096** |
| 4. GS window | 0.226 | 0.226 | 0.226 | 0.226 | 0.565 | 1.103 |
| 5. Two GS slots | 0.226 | 0.226 | 0.226 | 0.226 | 0.453 | 2.054 |

The summary measures [read latency](#dependent-reads) by making each read wait for the previous result to supply its address.
Here the CPU can overlap independent reads, so the figures measure throughput and several layouts reach the empty loop’s 0.226 ns per iteration.

In the mainline array layout, vOSTD masks virtual interrupts even for a single integer copy.
Its IRQ guard also performs two locked updates to a separate nesting counter.
This accounts for part of the difference between the array and the other layouts.

Layout 5 updates the preemption count directly through GS.
Its two 32-bit fields share an eight-byte slot, saved and restored as one word at each switch.
Layout 3 keeps both fields in the carrier, so the guest and host always use the same copy.

The apparent IRQ penalty in layout 5 largely disappears [when both layouts inline the guard operations](#why-does-the-two-slot-build-take-longer-to-mask-virtual-interrupts), leaving a difference of just 0.050 ns per pair between layouts 3 and 5.

### How close is a guard pair to Linux?

A separate experiment measured three variants of layout 3 alongside Linux’s own operations on the same CPU.
The two run-time variants use either `#[inline(always)]` or `#[inline]` on the vCPU-local accessors.
Values are **nanoseconds per disable/restore pair**.

| GS offset | Guest preemption | Linux preemption | Guest IRQ | Linux IRQ off/on | Linux IRQ save/restore |
|---|---:|---:|---:|---:|---:|
| Fixed | 0.466 | 0.453 | 1.233 | 3.624 | 3.697 |
| Run-time, forced inline | 0.523 | 0.453 | 1.019 | 3.641 | 3.692 |
| Run-time, ordinary inline | 0.523 | 0.453 | 1.018 | 3.640 | 3.694 |

Linux updates its preemption count directly through GS.
With a run-time offset, layout 3 took 0.070 ns longer per pair than Linux.
Linux IRQ operations control hardware interrupts under KVM. The guest mask controls delivery to one vCPU and leaves Linux free to interrupt the carrier.
The Linux IRQ figures give a sense of scale.

### What does a run-time GS offset cost?

Encoding the displacement in the instruction saved 0.057 ns per preemption guard pair in the comparison above.
Linux can assign the module a different per-CPU slot, so the proposed design reads the displacement supplied at boot.
Both inlining choices gave the same preemption result. We use ordinary `#[inline]` on the vCPU-local accessors.

## Proposed change

### Where A's variables live

![Linux current_task leads through task_struct.carrier_hooks to the carrier's hooks. The GS pointer addresses the embedded vrec. The carrier's static cells start 128 bytes after vrec in the same allocation.](2026-12-15-keep-vcpu-local-state-in-carrier-memory.png)

Linux’s `current_task` points to the carrier thread’s `task_struct`.
Its `carrier_hooks` pointer leads to the separate `klet_carrier` allocation.
The green arrow shows the shortcut. The GS slot points directly to the embedded [vCPU record](../tasks-and-virtual-cpus.md#the-virtual-cpu-record).
The carrier’s copy of the static variables starts immediately after that 128-byte record.

For a variable 24 bytes into the static data, the guest performs two loads once it has the slot displacement `D`.

```text
base  = load_pointer(GS.base + D)
value = load_u32(base + 128 + 24)
```

### What changes on a switch?

Whenever guest code can run, the local slot must point to its carrier’s record.
The endovisor installs the pointer on first attachment and clears it on detach.
Linux [preemption notifiers](../virtual-interrupts.md#the-watch-timer) clear the slot on switch-out and set it on switch-in before rearming the watch timer.
Host preemption stays disabled during these updates.

| Event | Slot on CPU 0 | Slot on CPU 1 |
|---|---|---|
| A starts on CPU 0 | A’s base | Null |
| Linux switches A out | Null | Null |
| Linux switches B in on CPU 0 | B’s base | Null |
| A resumes on CPU 1 | B’s base | A’s base |

### What if an interrupt lands between the two loads?

If Linux moves A to another CPU after the first load, the saved pointer still identifies A’s allocation.
Only the pointer value can travel with A. The address of the GS slot belongs to the original host CPU.

A [virtual interrupt handler](../virtual-interrupts.md#the-upcall) can change A’s variable and request rescheduling.
It returns to the interrupted guest kernel code on A.
Guest tasks can change vCPUs only at [explicit scheduling points](../virtual-interrupts.md#guest-scheduling-points).
The two loads contain no such point. vOSTD must discard the address before any call that can switch guest tasks.

The address stays valid, but the handler can access the same value.
Only native integer accesses that vOSTD can issue in a single instruction qualify for the unguarded path. Other copies need protection even if they fit in eight bytes.

| Operation | Required protection in the proposed design |
|---|---|
| Load or store a naturally aligned 1-, 2-, 4- or 8-byte integer | Emit one x86-64 memory instruction for the value after loading the base. No guard or interrupt masking is needed for this sequence. |
| Update a value that a handler can also modify | Use one local read-modify-write instruction, or mask virtual interrupts for the entire update. Separate loads and stores could lose the handler's change. |
| Copy a multiword value | Mask local virtual interrupts for the duration of the copy. Restore the previous virtual mask without recursively dispatching handlers. |
| Borrow a local object through `get_with` | Tie the reference to a live `DisabledLocalIrqGuard`. A guest preemption guard alone allows handler reentry. |

### How do the two guest guards work?

Both guards act on the current vCPU. Linux can still schedule its carrier.
Each guard looks up the record once on acquisition and again on release, so it never stores a pointer across a guest scheduling point.
Remote senders update `pending` on a separate cache line.

| Field in `VcpuRec` | Bit 31 | Bits 0–30 |
|---|---|---|
| `preempt_info` | 0 if the guest has requested rescheduling | Number of live guest preemption guards |
| `irq_off` | 1 while delivery is explicitly masked | Number of live guest IRQ guards |

A local read-modify-write instruction updates the preemption count while preserving an interrupt handler’s rescheduling request as long as the count stays in range.
Releasing a guard decrements the count. A later `might_preempt()` can act on the request.

The IRQ guard counts live guards so dropping them out of order cannot enable delivery too early.
The explicit bit keeps delivery masked during startup and interrupt handling, even when the count returns to zero.
On release of the last guard with no explicit mask, vOSTD switches from count 1 to the explicit bit in one step.
It [drains pending events](../virtual-interrupts.md#delivery-when-interrupts-are-unmasked) before clearing that bit, preserving any guard a handler acquired.

### Correctness across switches

A timer handler forced a carrier migration while a task held a guest preemption guard and a saved cell address.
The handler updated the cell and requested rescheduling.
Across 25 migrations each for layouts 3 and 5, the task saw the update at the saved address and the request survived guard release.
Tests also covered out-of-order release, nesting under the explicit mask and pending tick delivery with guest preemption disabled.

## Implementation and integration

- **Endovisor interfaces.** ABI 11 passes the GS displacement in `BootArgs.gs_vrec`.
  The endovisor validates the image’s static data template and copies it once per carrier after relocation.
  C and Rust check the record layout. Registration must reject an ABI 10 image with `EPROTO` and invalid template bounds with `ENOEXEC`.
- **vOSTD API.** Static `cpu_local_cell!` declarations use `StaticCpuLocalCell<T>`.
  Calls such as `COUNTER.load()` stay the same. Helpers taking a static cell need `&'static StaticCpuLocalCell<T>` to compute its template offset.
  Dynamic cells and `cpu_local!` objects retain their arrays and remote access rules.
  Compile tests should cover the static helper and reject borrows that outlive their IRQ guard.

### Memory per carrier

The carrier, record and cells share one allocation.
The scalar benchmark requested 576 bytes in both layouts 3 and 5 after rounding to 64-byte alignment.
The fixed part occupied 448 bytes. The templates used 88 and 69 bytes respectively.
The second GS slot in layout 5 belongs to each host CPU.

With an 80-byte template, the slab allocator used 1,024 bytes for this request.
A separate 512-byte carrier plus a two-page allocation for the record and variables used 7.5 KiB more.
The saving depends on template size and alignment.

### How the measurements were taken

- **Setup.** AMD EPYC 9335, QEMU 10.2.1 with KVM, two virtual processors and Linux 6.16 with `preempt=full`.
  All layouts used the same host build with address randomization disabled. Only layout 4 used the reserved GS window.
  Layouts 2, 3 and 5 shared the carrier allocation, scalar accessors and IRQ depth checks.
- **Sampling.** The five layouts ran in rotating order over five boots each.
  Guest timings are medians of seven rounds of 200,000 iterations per boot, then medians across boots.
  The IRQ inlining comparison used five boots per layout. The Linux comparison used seven per variant, with interrupts enabled at the start of each batch.
- **Handoffs.** Equal-priority Linux FIFO carriers shared one CPU while the controller ran on the other.
  After 1,000 warm-up turns, each carrier read one byte per selected page and yielded 10,000 times on its Linux stack.
  Dividing elapsed time by total yields gives the handoff cost. Linux recorded 640,000–640,002 switches per 640,000 yields.

### Dependent reads

Independent reads can overlap. To expose the cost of following pointers, the dependent loop uses each loaded `u64` as the GS displacement for the next iteration.
Both loops isolate address lookup and the value read, excluding generic copy protection.

| Layout | Independent reads (ns) | Dependent reads (ns) |
|---|---:|---:|
| 1. Array | 0.301 | 4.106 |
| 2. Linux task | 0.227 | 2.991 |
| **3. One GS pointer** | **0.226** | **2.047** |
| 4. GS window | 0.226 | 1.145 |
| 5. Two GS slots | 0.226 | 2.052 |

### Why does the two-slot build take longer to mask virtual interrupts?

The compiler inlined both IRQ guard operations in layout 3 and emitted two calls per iteration in layouts 2 and 5.
A separate comparison used ordinary `#[inline]` hints on guard acquisition, construction and release.
Disassembly confirmed that all three loops then included both operations. Interrupt handlers were unchanged.

| Layout | Default build (ns/pair) | Both guard operations inlined (ns/pair) |
|---|---:|---:|
| 2. Linux task | 2.248 | 1.634 |
| **3. One GS pointer** | 1.096 | 1.103 |
| 5. Two GS slots | 2.054 | 1.053 |

With matching inlining, the difference between layouts 3 and 5 shrinks to 0.050 ns and reverses direction.
Even with direct access to the virtual interrupt mask, layout 5 still needs the record to log where masking began and check for pending events on release.

### Many carriers sharing one Linux CPU

Each carrier ran a separate one-vCPU sandbox and yielded to the next carrier.
Each column specifies how many carriers took turns and how many pages each touched before yielding.
The values are **nanoseconds per handoff**, including the reads, service call, Linux scheduling and endovisor callbacks.

| Layout | 2 carriers, 0 pages | 64 carriers, 0 pages | 64 carriers, 16 pages | 64 carriers, 64 pages |
|---|---:|---:|---:|---:|
| 1. Array | 237 | 309 | 359 | 714 |
| 2. Linux task | 240 | 311 | 366 | 750 |
| **3. One GS pointer** | **238** | **308** | **358** | **728** |
| 4. GS window | 2,472 | 2,276 | 2,441 | 2,863 |
| 5. Two GS slots | 237 | 318 | 372 | 754 |

With 64 carriers and no extra reads, the ranges across five boots were 306–311 ns for the array, 304–319 ns for one pointer and 305–322 ns for two slots.
These ranges overlap. The medians alone cannot establish a 10 ns cost for the second slot.
The window was the most expensive layout at every working set size.

## Open questions

How much do these savings improve application throughput and tail latency when many sandboxes share a CPU?
The synthetic handoff test measures the cost of rotating carriers. It cannot answer that workload question.
The policy for a guest preemption count that reaches its 31-bit limit also remains open.

## Decision and follow-up

We recommend **layout 3 for static copyable cells**.
It removes the Linux task lookup and keeps a single copy of the control state in the carrier.
A carrier switch requires only a pointer update on the host CPU. The scheduling and interrupt delivery rules stay the same.
