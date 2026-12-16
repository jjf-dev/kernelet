# vostd: the OSTD-shaped API, virtualized

vOSTD is the library a kernel proper is compiled against when it runs as a
kernelet on Linux. Its crate is `vostd` and its library name is `ostd`, so a
kernel proper says `ostd = { package = "vostd", ... }` and its source does not
change: the 100-line kernel in `../poc/kernels/hello` is compiled against it byte for
byte. It exposes the same paths, types and signatures as Asterinas's OSTD at
commit `ab9a4cfdc` for everything the kernels in this repository use, plus a
few members of the same interface that no kernel here calls but a kernel
written against OSTD would reasonably reach for, kept for completeness:
`Task::need_yield`, `CpuId::bsp`, `SpinLock::try_lock`, `WaitQueue::wake_one`,
`VmSpace::reader_writer`, and `UserContext::general_regs` and
`general_regs_mut`. Three more blocks carry `#[allow(dead_code)]` because they
describe a format whole although only part of it is read: the
`PagingConstsTrait` in `src/mm/mod.rs` (the shape OSTD gives the trait; only
`BASE_PAGE_SIZE` is read), the `pte` bits in `src/mm/page_table.rs` (every x86-64
entry bit; the walk reads a few), and the constants of `PageFaultErrorCode` in
`src/arch/cpu/context.rs` (every bit of the hardware's error code).

Where real OSTD talks to hardware, vOSTD talks to the endovisor through the
image ABI (`src/abi.rs`): a table of services the kernelet may call, a table
of entry points the host may call, the boot arguments, and one record per
virtual CPU. It never calls a Linux symbol. The task layer, the scheduler
interface, the context switch and the synchronization primitives are real
OSTD's, ported with as little change as possible; what is virtualized is the
machine beneath them. The book explains vOSTD in [The kernelet ABI](../book/src/design/the-kernelet-abi.md),
[Tasks and virtual CPUs](../book/src/design/tasks-and-virtual-cpus.md),
[Virtual interrupts](../book/src/design/virtual-interrupts.md),
[Sharing a processor politely](../book/src/design/sharing-a-processor-politely.md),
and [What vOSTD adds on top](../book/src/design/what-vostd-adds-on-top.md).

## How it is built

Never on its own: the top-level `make image` builds it together with one
kernel proper (`KLET_KERNEL=hello`, the default) for `x86_64-unknown-none`,
with `-Zbuild-std`, a static relocation model, the kernel code model and no
red zone, and pre-links the result into the image, `.build/<kernel>.image`, a
file of its own, which the holder registers as a kind and the endovisor loads
and relocates. `OSTD_TASK_STACK_SIZE_IN_PAGES` is set to 64 so
that OSTD's task layer asks for exactly the 256 KiB kernelet stacks the
endovisor's pool hands out.

## Files

| file | what it is | related reading |
|---|---|---|
| `Cargo.toml` | the crate and its OSTD-compatible dependencies, including the panic unwinder | [Kernel dependencies] |
| `src/lib.rs` | the crate root; `kernelet_entry` (vCPU 0) and `vcpu_entry` (the others) | [Kernelet ABI], [Tasks and virtual CPUs] |
| `src/abi.rs` | the image ABI: `BootArgs`, `Services`, `EntryTable`, `VcpuRec`, `SpaceRec`, `MemStats`, `kernelet_entry_table` | [Kernelet ABI] |
| `src/vcpu.rs` | finding the vCPU record without a call (`vrec`), the upcall stub `klet_virq_entry` and `klet_virq_body`, idle, kick, `vcpu_on_spin`; `publish_stack_limit`, which tells the endovisor the bound of the current kernelet stack | [Two stacks], [Tasks and virtual CPUs], [Virtual interrupts], [Processor sharing] |
| `src/klet.rs` | not OSTD API: the counters the tests read, and the test hook that makes `vm_map` sleep | [vOSTD memory management], [Measurements] |
| `src/console.rs` | `println!`, line-buffered onto the `log_write` service | [Kernelet ABI] |
| `src/panic.rs`, `src/panic_dispatch.rs` | OSTD's shared panic API and the dispatcher to the kernel's handler; abort stops the sandbox | [Stopping a kernelet] |
| `src/power.rs` | `poweroff`: the `stop` service | [Stopping a kernelet] |
| `src/time.rs` | the clock, read from the cycle counter directly | [Virtual interrupts] |
| `src/error.rs`, `src/prelude.rs` | real OSTD's error type and prelude | [The first kernel we will run] |
| `src/utils.rs` | a spin-initialised `Once`, so that vOSTD has no other dependency | – |
| `src/user.rs` | `UserMode`, its hooks and return reasons | [User mode] |
| `src/arch/cpu/context.rs` | `UserContext`, its `execute` loop over `user_run`, CPU exceptions, `FpuContext` on the `fpu_save`/`fpu_load` services | [User mode], [Tasks and virtual CPUs] |
| `src/arch/trap.rs` | `RawUserContext::run`, the call of `user_run` | [User mode] |
| `src/arch/mod.rs` | the architecture module: x86-64 only, and `read_tsc` | [Virtual interrupts] |
| `src/arch/cpu/mod.rs` | the CPU module: `context` | [User mode] |
| `src/arch/irq.rs` | interrupt masking: the vCPU record's `irq_off` | [Virtual interrupts] |
| `src/arch/mm.rs` | x86-64 paging constants; what this vCPU has activated | [Tenant memory] |
| `src/arch/task/mod.rs`, `src/arch/task/switch.S` | x86-64 task context and context-switch assembly shared with OSTD | [Two stacks], [Tasks and virtual CPUs] |
| `src/boot/mod.rs` | the boot information: the sandbox's command line | [Kernelet ABI] |
| `src/boot/smp.rs` | starting the other virtual CPUs with `vcpu_boot` | [Tasks and virtual CPUs] |
| `src/cpu/mod.rs`, `src/cpu/local.rs` | `CpuId`, CPU-local storage indexed by vCPU, `cpu_local_cell!` | [Tasks and virtual CPUs] |
| `src/irq/mod.rs` | `disable_local` and `DisabledLocalIrqGuard`; interrupt or task level | [Virtual interrupts] |
| `src/sync/spin.rs` | OSTD's spin lock, telling the host after a long spin; `r2`, guest spin-lock tracking for idle, user entry and deferred teardown | [Processor sharing], [vOSTD memory management] |
| `src/sync/wait.rs` | wait queues shared with OSTD through a relative symbolic link | [Tasks and virtual CPUs] |
| `src/sync/guard.rs`, `src/sync/mod.rs` | lock guard behaviors, ported | [Tasks and virtual CPUs] |
| `src/task/mod.rs`, `src/task/processor.rs` | OSTD's task layer: `Task`, `switch_to_task`, `after_switching_to` | [Tasks and virtual CPUs] |
| `src/task/kernel_stack.rs` | `KernelStack`: kernelet stacks from the endovisor's pool | [Two stacks] |
| `src/task/atomic_mode.rs` | `might_sleep` and atomic mode, which here is the vCPU record's two facts | [Tasks and virtual CPUs] |
| `src/task/preempt/` | the preemption word in the vCPU record, `inc_guard_count`, `dec_guard_count`, `irq_mask`, `irq_unmask`; the guard; `halt_cpu` | [Tasks and virtual CPUs], [Processor sharing] |
| `src/task/scheduler/` | scheduler injection, `might_preempt`, `reschedule`, `vcpu_idle_loop`, the default FIFO scheduler, and OSTD's shared task scheduling information | [Tasks and virtual CPUs] |
| `src/task/utils.rs` | task helper shared with OSTD | – |
| `src/timer/mod.rs`, `src/timer/jiffies.rs` | tick callbacks, run by the TICK virtual interrupt; `Jiffies` computed from the clock | [Virtual interrupts] |
| `src/mm/mod.rs` | address types, `paddr_to_vaddr`: every access to tenant memory goes through the host's direct map | [Kernelet ABI] |
| `src/mm/frame.rs` | frames of the grant, reference-counted: `Frame::into_raw`, `from_raw`, `FrameRef` | [Kernelet ABI], [vOSTD memory management] |
| `src/mm/heap.rs` | the Rust heap, on the `mem_alloc` and `mem_free` services, and the one-off measurement of an allocation and its free | [Kernelet ABI] |
| `src/mm/backend.rs` | `Backend`: one Linux address space, and the `vm_*` services that change it | [Tenant memory] |
| `src/mm/vm_space.rs` | `VmSpace`, `Cursor`, `CursorMut`; the range lock, the withheld set, the retire list | [Tenant memory], [vOSTD memory management] |
| `src/mm/page_table.rs` | the lockless walk of a Linux page table through the direct map | [vOSTD memory management] |
| `src/mm/io.rs` | `VmReader`, `VmWriter`: copies that walk the table chunk by chunk | [vOSTD memory management] |
| `src/mm/rcu.rs` | the grace period before an unmapped frame is freed | [vOSTD memory management] |
| `src/mm/tlb.rs` | `TlbFlusher`, dispatched as `vm_flush` | [vOSTD memory management] |
| `src/mm/page_prop.rs` | page flags and mapping properties shared with OSTD | [Tenant memory] |

[Kernel dependencies]: ../book/src/introduction/why-a-kernel-of-your-own.md#a-kernel-in-two-layers
[The first kernel we will run]: ../book/src/introduction/the-first-kernel-we-will-run.md
[Kernelet ABI]: ../book/src/design/the-kernelet-abi.md
[Two stacks]: ../book/src/design/two-stacks.md
[User mode]: ../book/src/design/into-user-mode-and-back.md
[Tasks and virtual CPUs]: ../book/src/design/tasks-and-virtual-cpus.md
[Virtual interrupts]: ../book/src/design/virtual-interrupts.md
[Processor sharing]: ../book/src/design/sharing-a-processor-politely.md
[Stopping a kernelet]: ../book/src/design/stopping-a-kernelet.md
[Tenant memory]: ../book/src/design/tenant-memory-on-linux-page-tables.md
[vOSTD memory management]: ../book/src/design/what-vostd-adds-on-top.md
[Measurements]: ../book/src/design/what-it-costs.md
