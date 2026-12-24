# What it costs

Every mechanism in this book has a price, and this chapter gives the handful of numbers that say whether the design is worth it. Run `make -C poc hello` for the cost of a service call and `make -C poc bench` for the scheduling, fairness and memory measurements. The tables for the latter are in `.build/bench/*.table`.

The commands use the kernel selected by `linux/version` (Linux 6.16). The tables below describe a Linux 6.12 run with `preempt=full` under QEMU/KVM, two virtual processors and 512 MiB of RAM. Running the commands with the default configuration produces a new set of measurements. The host reports an AMD EPYC 9335 and the guest's timestamp counter runs at 2,993,050 kHz. A cycle in these tables is one tick of that counter, about 0.334 ns. The task and memory tables report the median of five per-boot medians and the highest 99th percentile across those boots.

## The crossing

On the first log write, the endovisor times an empty service through the stub and [both stack switches](two-stacks.md#services-run-on-the-linux-stack). It also times just the service prologue and epilogue in a loop on the Linux stack. Each measurement takes the cheapest of seven rounds of 2,000 iterations with interrupts off. The [Hello World boot log](into-user-mode-and-back.md#hello-world) shows these measurements for a separate Linux 6.16 boot. The table reports the Linux 6.12 run.

| | cycles |
|---|---|
| the service prologue and epilogue in a loop | 0 |
| an empty service through the stub, both stack switches included | 8 |
| a 64-byte heap allocation and its free, `mem_alloc` and `mem_free` together | 277 |

The endovisor divides each round's elapsed ticks by 2,000 using integer division. A reported zero means the round averaged less than one tick per iteration. The eight ticks include the call and service dispatch, so this measurement cannot isolate the two stack switches.

The Linux 6.12 run used a host heap service. The 277 cycles included two crossings, Linux's `kmalloc` and `kfree` and the endovisor's bookkeeping. vOSTD kept the cheapest of seven rounds of 1,000 pairs with interrupts on. The current [heap](the-kernelet-abi.md#frames-and-the-heap) allocates from the grant without crossing into Linux. The current Hello World test has no corresponding heap measurement.

## Tasks

Measured by the scheduler test kernel on its two virtual CPUs (`make -C poc sched-perf`), with the sandbox in a control group of its own. The Linux rows run native processes inside the same QEMU guest.

| | median | worst 99th percentile (cycles) |
|---|---|---|
| three kernelet tasks yielding on one virtual CPU, one rotation | 1,470 cycles (491 ns) | 1,560 |
| a blocked high-priority task woken by a lower-priority one on the same virtual CPU, until it runs | 1,080 cycles (361 ns) | 1,140 |
| time from the latest timestamp posted on the other virtual CPU until the receiver samples the clock | 35,250 cycles (11.78 µs) | 52,200 |
| two tenant threads of two processes alternating on one virtual CPU through a yield system call, one round trip | 48,330 cycles (16.15 µs) | 76,139 |
| for scale: two Linux processes on one processor calling `sched_yield()`, one round trip | 2,610 cycles (872 ns) | 3,030 |
| for scale: a Linux process woken through a pipe by one on the other processor | 18,720 cycles (6.25 µs) | 40,710 |

Task 30 measures the time from calling `yield_now` until it resumes. Task 33 also yields while it waits for the wake-up phase, so a typical rotation goes through tasks 30 → 31 → 33 → 30 and includes three context switches. Its per-boot medians ranged from 1,470 to 1,500 cycles.

The Linux `sched_yield` pair makes two system calls and changes address space. All three kernelet tasks stay in kernel mode in one address space.

The tenant-thread and Linux process rows both measure a round trip from user mode through another address space. The tenant-thread median was 18.5 times the Linux median in this run, with per-boot medians ranging from 9,840 to 54,690 cycles. Each tenant switch includes the two hooks, the kernelet's own switch, adoption of the other address space through [`kernelet_switch_mm`](tenant-memory-on-linux-page-tables.md#the-address-space-switch) and the kernel proper's [save and load of the floating-point registers](tasks-and-virtual-cpus.md#one-carrier-many-threads). The test measures their combined cost.

The median interval was 11.78 µs across virtual CPUs and 361 ns on the same virtual CPU. The remote waker can post a new timestamp before the receiver runs. When notifications coalesce, the sample omits the wait before the latest timestamp and can understate wake-up latency.

## Fairness

The sandbox's control group and a sibling group have equal weight and share the same two processors. The sibling runs one busy loop for ten seconds (`make -C poc sched-fair`). Each row is one boot. The sibling's share is its CPU time divided by elapsed wall time, so an even split gives it one processor.

| the sandbox runs | the sibling's share, in processors | maximum number of carriers sampled runnable |
|---|---|---|
| 1 task | 0.998 | 2 |
| 50 tasks | 0.995 | 2 |
| 50 tasks and one that holds a guard for 10 ms at a time | 0.996 | 2 |

The driver reads `/proc` for the two carrier PIDs about every 5 ms. The last column gives the largest number in state `R` in one sample. The sibling's share varied by 0.34% across the three boots.

Linux schedules the carriers. The guest scheduler keeps its own run queues and switches tasks on those carriers, so adding guest tasks creates no additional Linux tasks.

The extra task repeatedly holds a guest preemption guard for 10 ms. Linux can still schedule the sibling group during that interval. The table measures CPU share over the whole run. It gives no bound on how long a particular task waits to run.

## Memory

The memory test kernel (`make -C poc mem-perf`) times each access with the cycle counter. The numbers below describe the **earlier Linux 6.12 implementation**. It crossed into the host to edit each page. The [delegated implementation](tenant-memory-on-linux-page-tables.md#the-four-edits) edits leaves locally and [reclaims entire tables](what-vostd-adds-on-top.md#who-holds-the-frame), so these measurements serve only as a historical baseline.

| | median | worst 99th percentile (cycles) |
|---|---|---|
| first touch of a page the kernel mapped ahead | 30 cycles (10 ns), 0 faults | 210 |
| `map`, one page per call | 450 cycles (150 ns) | 1,680 |
| `map` of 512 pages under one cursor, per page | 482 cycles (161 ns) | 1,445 |
| protect 2 MiB read-only, with its flush | 175,830 cycles (58.75 µs) | 549,870 |
| a read of each page after that protect | 30 cycles (10 ns), 0 faults | 210 |
| copy 64 bytes out of tenant memory | 60 cycles (20 ns) | 240 |
| copy 4 KiB out of tenant memory | 210 cycles (70 ns) | 630 |
| the kernel proper's `fork` of a process with 64 MiB mapped (16,384 pages over 256 frames, each mapped 64 times): a protect of the parent, a map into the child | 17,000,370 cycles (5.68 ms) | 34,695,330 |
| the child's first read pass over the 64 MiB of mappings | 1,564,740 cycles (0.52 ms), 0 faults | 3,001,950 |
| the parent's re-read of the 64 MiB of mappings after the fork | 1,549,770 cycles (0.52 ms), 0 faults | 2,826,420 |
| the kernel proper's unmap of the 64 MiB, under one cursor | 1,829,130 cycles (0.61 ms) | 3,251,280 |

What the rows say, one at a time.

**First touch incurs no page fault.** The entry is in Linux's page table from the moment `vm_map` returns. The tenant's first access took 30 cycles at the median, with no fault across the 4,096 pages tested.

**A `map` costs a crossing.** The 450-cycle median includes the stub, the address-space lock, the grant check and Linux's insert. A kernel that maps 512 pages under one cursor pays it 512 times. That is the price of letting trusted code check every frame, paid once per page, where the first-touch saving is collected once per page too.

**A protect costs a crossing per page and saves a refault per page.** Making 2 MiB read-only takes 512 `vm_protect` calls and one flush, about 59 µs. The reads afterwards take 30 cycles at the median and cause no faults because the entries were rewritten in place.

**Copies cost a walk.** The 60 cycles for 64 bytes include the [software walk](what-vostd-adds-on-top.md#reading-the-table) and the copy. Copying 4 KiB takes 210 cycles at the median.

**`fork` is the trade-off.** The test kernel protects the parent's pages and maps them into the child. For 64 MiB of mappings that took 5.68 ms. The child's first read pass and the parent's re-read each took about half a millisecond with no faults. The test maps the same 256 frames repeatedly, so the 64 MiB of mappings cover only 1 MiB of distinct data. A write to a shared page after the fork still faults, as copy-on-write requires.

<div class="recap">

**Recap.** A kernelet task switch stays inside the guest. Switching between tenant processes also crosses the host boundary and changes address spaces. Linux schedules the carriers independently of guest guard duration. The memory tests show where the guest pays for eager mapping. Each page costs a service call to map, and the first read needs no page fault.

</div>
