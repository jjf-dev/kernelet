# vCPU-local state

**The vCPU-local design uses one GS pointer per host CPU (layout 3).**
The vCPU record and static copyable cells stay in the carrier’s allocation.
When Linux switches carriers, the endovisor changes which record the pointer selects.

A [carrier](../design/carriers.md) is the Linux thread that runs a guest vCPU.
Suppose carriers A and B from different sandboxes take turns on one host CPU.
Each guest calls its processor vCPU 0.
How can the same instruction in each guest find its own current task?

On x86-64, Linux uses the GS base to address data local to each host CPU.
While A runs, an eight-byte slot in that area points to A’s vCPU record.
When B takes over, the host changes the pointer to B’s record. Both carriers’ variables stay in place.

## Where A's variables live

![Linux current_task leads through task_struct.carrier_hooks to the carrier's hooks. The GS pointer addresses the embedded vrec. The carrier's static cells start 128 bytes after vrec in the same allocation.](vcpu-local-state.png)

- **Follow the blue arrows (1 and 2).** Linux’s `current_task` points to a `task_struct`. Its `carrier_hooks` pointer leads to carrier A.
  Layout 1 reads A’s vCPU ID to index a separate array for each variable.
  Layout 2 puts the variables inside A, just after its [vCPU record](../design/tasks-and-virtual-cpus.md#the-virtual-cpu-record) (`vrec`).
- **Follow the green arrow (layout 3).** The slot at `GS.base + D` points straight to `A.vrec`.
  The guest finds `CURRENT_TASK_PTR` at a fixed offset from that address.
- **Address data directly through GS (4 and 5).** Imagine replacing the green slot with a window onto A’s pages (4).
  Alternatively, keep the pointer and add a second slot for just `preempt_info` and `irq_off` (5). Ordinary variables still follow the green arrow.

## Alternatives and tradeoffs

We timed dependent reads, guest preemption and virtual IRQ disable/restore pairs, and handoffs among 64 carriers on one CPU with no extra page reads. Both IRQ operations are inlined.

<div class="vcpu-layouts">

| Layout and lookup | Extra work at handoff | Ordinary cell read (ns) | Preemption pair (ns) | IRQ pair (ns) | Handoff (ns) |
|---|---|---:|---:|---:|---:|
| **1. Array.** Index each variable’s array by vCPU ID. | None | 4.106 | 1.282 | 10.243 | 309 |
| **2. Linux task.** Find carrier data via the current task. | None | 2.991 | 1.046 | 1.624 | 311 |
| **3. One GS pointer.** Read the vCPU record pointer via GS, then add the cell offset. | **Update one pointer** | **2.047** | **0.523** | **1.003** | **308** |
| **4. GS window.** Read carrier pages mapped at a fixed GS offset. | Remap pages and flush translations | 1.145 | 0.453 | 1.117 | 2,276 |
| **5. Two GS slots.** Keep layout 3’s pointer. Add a slot for the preemption count and IRQ mask. | Update pointer and swap both fields | 2.052 | 0.453 | 1.046 | 318 |

</div>

<div class="recap">

**Layout 3 halves dependent read time** compared with the array at nearly the same handoff cost.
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

Each iteration reads or writes one ordinary variable through the guest API with no guard held on entry.
Values are **nanoseconds per iteration**.

| Layout | `u32` read | `u32` write | `u64` read | `u64` write |
|---|---:|---:|---:|---:|
| 1. Array | 2.902 | 3.620 | 2.895 | 3.635 |
| 2. Linux task | 0.417 | 0.715 | 0.417 | 0.724 |
| **3. One GS pointer** | **0.226** | **0.226** | **0.226** | **0.226** |
| 4. GS window | 0.226 | 0.226 | 0.226 | 0.226 |
| 5. Two GS slots | 0.226 | 0.226 | 0.226 | 0.226 |

The [summary table](#alternatives-and-tradeoffs) measures [read latency](#dependent-reads) by making each read wait for the previous result to supply its address.
Here the CPU can overlap independent reads, so the figures measure throughput and several layouts reach the empty loop’s 0.226 ns per iteration.

In the array layout, vOSTD masks virtual interrupts even for a single integer copy.
Its IRQ guard also performs two locked updates to a separate nesting counter.
This accounts for part of the difference between the array and the other layouts.

Layout 5 updates the preemption count directly through GS.
Its two 32-bit fields share an eight-byte slot, saved and restored as one word at each switch.
Layout 3 keeps both fields in the carrier, so the guest and host always use the same copy.

Both layouts took about 1 ns to mask and restore virtual interrupts, with overlapping ranges across boots.
Even with direct access to `irq_off`, layout 5 still needs the record to log where masking began and check for pending events on release.

### How close is a guard pair to Linux?

With **one GS pointer**, disabling and restoring guest preemption took **0.070 ns more than Linux** per pair (about 15%).
This separate experiment timed the standard guest API and Linux on the same CPU.
All times are in nanoseconds per pair.

| Operation | Layout 3 | Linux | Layout 3 − Linux |
|---|---:|---:|---:|
| Disable and re-enable preemption | 0.523 | 0.453 | +0.070 |
| Mask interrupts and restore the prior state | 1.018 | 3.694 | −2.676 |

The IRQ numbers give a sense of scale.
The guest guard masks virtual interrupts on one vCPU, while Linux’s `local_irq_save()` and `local_irq_restore()` control hardware interrupt delivery under KVM.

## How the single GS pointer works

### How does the guest read a cell?

The guest reads the slot displacement `D` from the boot arguments.
The slot holds the base address of the running carrier’s vCPU-local memory.
The record occupies the first 128 bytes, followed immediately by the carrier’s copy of the static cells.
For a variable 24 bytes into that copy, the guest performs two loads.

```text
base  = load_pointer(GS.base + D)
value = load_u32(base + 128 + 24)
```

### What changes on a switch?

Whenever guest code can run, the local slot must point to its carrier’s record.
The endovisor installs the pointer on first attachment and clears it on detach.
Linux [preemption notifiers](../design/virtual-interrupts.md#the-watch-timer) clear the slot on switch-out and set it on switch-in before rearming the watch timer.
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

A [virtual interrupt handler](../design/virtual-interrupts.md#the-upcall) can change A’s variable and request rescheduling.
It returns to the interrupted guest kernel code on A.
Guest tasks can change vCPUs only at [explicit scheduling points](../design/virtual-interrupts.md#guest-scheduling-points).
The two loads contain no such point. vOSTD must discard the address before any call that can switch guest tasks.

The address stays valid, but the handler can access the same value.
Only native integer accesses that vOSTD can issue in a single instruction qualify for the unguarded path. Other copies need protection even if they fit in eight bytes.

| Operation | Required protection |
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

The preemption count must fit in 31 bits.
A carry into bit 31 would corrupt the rescheduling flag.
Within that range, a single local read-modify-write instruction preserves an interrupt handler’s request when the count changes.
Releasing a guard decrements the count. A later `might_preempt()` can act on the request.

The IRQ guard counts live guards so dropping them out of order cannot enable delivery too early.
The explicit bit keeps delivery masked during startup and interrupt handling, even when the count returns to zero.
On release of the last guard with no explicit mask, vOSTD switches from count 1 to the explicit bit in one step.
It [drains pending events](../design/virtual-interrupts.md#delivery-when-interrupts-are-unmasked) before clearing that bit, preserving any guard a handler acquired.

### Correctness across switches

A timer handler forced a carrier migration while a task held a guest preemption guard and a saved cell address.
The handler updated the cell and requested rescheduling.
Across 25 migrations each for layouts 3 and 5, the task saw the update at the saved address and the request survived guard release.
Tests also covered out-of-order release, nesting under the explicit mask and pending tick delivery with guest preemption disabled.

## Image layout and static cells

The [image ABI](../design/the-kernelet-abi.md#the-three-tables) determines how vOSTD finds the record.
ABI 10 supplies offsets for the Linux task lookup used by the array baseline.
The single-pointer layout requires ABI 11, which passes the GS displacement in `BootArgs.gs_vrec`.
The endovisor validates the image’s static data template and copies it once per carrier after relocation.
A version mismatch fails registration with `EPROTO`. Invalid template bounds yield `ENOEXEC`.

In layout 3, `cpu_local_cell!` declares a `StaticCpuLocalCell<T>`.
A call such as `COUNTER.load()` selects the running carrier’s copy.
A helper that accepts a static cell takes `&'static StaticCpuLocalCell<T>` because the cell’s address identifies its offset within the template.
Dynamic cells and `cpu_local!` objects keep their arrays, including support for remote access where the API permits it.

### Memory per carrier

The carrier, record and cells share one allocation.
The scalar benchmark requested 576 bytes in both layouts 3 and 5 after rounding to 64-byte alignment.
The fixed part occupied 448 bytes. The templates used 84 and 76 bytes respectively.
The second GS slot in layout 5 belongs to each host CPU.

With an 80-byte template, the slab allocator used 1,024 bytes for this request.
A separate 512-byte carrier plus a two-page allocation for the record and variables used 7.5 KiB more.
The saving depends on template size and alignment.

## How the measurements were taken

- **Setup.** AMD EPYC 9335, QEMU 10.2.1 with KVM, two virtual processors and Linux 6.16 with `preempt=full`.
  All layouts used the same host build with address randomization disabled. Only layout 4 used the reserved GS window.
  Layouts 2, 3 and 5 shared the carrier allocation, scalar accessors and IRQ depth checks.
- **Sampling.** The five layouts ran in rotating order over five boots each.
  Guest timings are medians of seven rounds of 200,000 iterations per boot, then medians across boots.
  The separate Linux comparison used seven boots, with interrupts enabled at the start of each batch.
- **IRQ pairs.** The five-layout benchmark inlines IRQ guard acquisition and release in every layout.
  It runs the guard’s release code exactly once in the loop, which avoids a separate destructor call.
  We checked the generated instructions. Interrupt handlers are unchanged.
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

These synthetic rotations measure the cost of handing off a CPU. They do not predict application throughput or tail latency.

<div class="recap">

**Recap.** Layout 3 keeps the vCPU record and its static cells together for the carrier’s lifetime.
The guest follows one GS pointer and adds a fixed offset.
The host can switch carriers without remapping pages or copying live control fields.

</div>
