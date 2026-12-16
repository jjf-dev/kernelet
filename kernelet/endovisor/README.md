# endovisor: the kernel module that hosts kernelets

The endovisor is the component inside the host kernel that creates, runs,
schedules and destroys kernelets. Here it is one loadable Linux module,
`endovisor.ko`, which offers the endovisor UAPI, `uapi/endovisor.h`: the
device node `/dev/endovisor`, its `ioctl`s and their structures, described in
the book's [Endovisor UAPI] and used by `userspace/sandbox.c`.

The module carries no kernelet image. An image is a self-contained PIE
(`ET_DYN`) containing a kernel proper and vOSTD. `KLET_KIND_REGISTER` reads it
as a module file is read and validates it as a *kind*. The kind retains shared
code/read-only pages and a pristine data template. Each sandbox maps the same
layout at its own virtual address, with private writable pages and only
`R_X86_64_RELATIVE` runtime relocations (`image.c`). A sandbox (`KLET_CREATE`) is one instance of a
kind; its carriers are children the holder forked, each of which executed its
virtual CPU's exec descriptor, a file the binary-format handler recognizes by
its inode. The endovisor serves the image ABI's other half for each sandbox:
it allocates the grant at the sandbox's start, writes the boot arguments,
publishes the host offsets that let vOSTD find its own virtual-CPU record,
implements every service in the service table, and calls the image through
its entry table. Every carrier enters and leaves kernelet code through the two
carrier hooks.

It depends on the patch (`../linux/patches`) and on nothing else that is not
exported to modules, bar the one prototype it repeats for `flush_tlb_mm_range`.

## How it is built

`make endovisor-module` from the top level: an ordinary out-of-tree module
build against the patched tree in `.build/linux-6.16` (`make module
DIR=endovisor`). `Makefile` in this directory is the Kbuild file. The
images are built apart, by `make image` (`.build/<kernel>.image`), and one
module serves every kernel proper.

The supplied Linux kernel defaults to `preempt=full`. With `preempt=none`
or `preempt=voluntary`, the watch timer can redirect interrupt return from
guest code to a host scheduling point. Guest preemption guards and virtual
IRQ masks leave Linux free to schedule the carrier in all three modes.

## Module parameters

| parameter | default | what it does |
|---|---|---|
| `klet_test_hooks` | 0 | the test hook: a `vm_map` whose protection carries `KLET_PROT_TEST_SLEEP` sleeps in Linux; `make -C poc mem-conc` turns it on |
| `klet_test_sleep_ms` | 20 | how long such a `vm_map` sleeps, in milliseconds |

## Files

| file | what it is | related reading |
|---|---|---|
| `Makefile` | the Kbuild file: which objects make `endovisor.ko` | [Kernelet ABI] |
| `uapi/endovisor.h` | the endovisor UAPI, shared with host programs | [Endovisor UAPI] |
| `kernelet.h` | the C mirror of the image ABI (`struct klet_boot_args`, `klet_services`, `klet_entry_table`, `klet_vcpu_rec`, `klet_space_rec`, `klet_mem_stats`), the kind, instance and carrier records (the heap's table among them), the counters and their module totals, and every internal declaration | [Kernelet ABI] |
| `main.c` | module init and exit (including the refusal to load on a kernel that emulates the vsyscall page); the device and its system operations (`KLET_GET_API_VERSION`, `KLET_KIND_REGISTER` with the checks of `init_module`, `KLET_KIND_LIST`, `KLET_KIND_UNREGISTER`); the lifeline file; `klet_publish_host_offsets`; the binary-format handler `klet_load_binary`, which makes the executing process the carrier of its virtual CPU: the checks, an emptied address space, every signal it can ignore ignored, not dumpable, named `kernelet/<slot>/<i>`, and the first arrival starting the sandbox; the module parameters; and the totals printed at unload | [Endovisor UAPI], [Kernelet ABI], [Carriers], [User mode] |
| `image.c` | the PIE loader: ELF/program-header and relocation checks; shared physical code/read-only pages; per-sandbox mappings and private data; the relocated entry table; mapping teardown | [Endovisor UAPI], [Kernelet ABI] |
| `sandbox.c` | `KLET_CREATE` and the table of sandboxes; the sandbox descriptor (`KLET_GET_VCPU_EXEC_FD`, `KLET_SET_CONSOLE`, `KLET_SET_LOG`, `KLET_KILL`, `read`, `write`, `poll`, `KLET_GET_STATS`, `release`); the exec descriptors' files; the start (`klet_sandbox_start`: the instance's image mapped, the grant, the boot arguments); the end (`klet_end`, `klet_sandbox_exited`) and automatic cleanup after exit and last close; the console and log rings and the work item that drains them | [Endovisor UAPI] |
| `carrier.c` | carriers (`klet_carrier_new`, `klet_carrier_attach`, `klet_carrier_die`, the death notice `klet_carrier_lifeline_closed`), the wait of an arrived carrier until its virtual CPU may enter the image (`klet_vcpu_await`), `klet_enter`/`klet_leave`, the carrier hooks `klet_on_syscall` and `klet_on_resume`, signals (`klet_drain_signals`, which also ignores again a fault signal Linux forced, and leaves a signal Linux made fatal for good, such as seccomp's kill, for Linux to deliver; `klet_is_fault_signal`), registers, the kernelet-stack pool and its bound, the heap (`klet_do_mem_alloc`, `klet_do_mem_free`: `kmalloc` with every block recorded, so that what the kernelet still holds is freed when the sandbox ends; no request beyond what `kmalloc` can give, and no warning from Linux for one that fails), `klet_sandbox_gone` (what the kernelet held, its spaces, heap and stack pool, goes back to Linux when its last carrier dies), the service table and `klet_svc_body`, the two output services, `user_run`, idle, kick, the floating-point services, stop and kill (`klet_carrier_doom`: a fatal signal found in a service ends the sandbox), the carrier records' two references, and the one-off measurement of a service's cost | [Carriers], [Two stacks], [User mode], [Tasks and virtual CPUs], [Processor sharing], [Stopping a kernelet] |
| `space.c` | tenant memory: a `VmSpace` as a Linux address space with one PFN-mapped area; the area's fault handlers; `vm_create`, `vm_destroy`, `vm_activate`, `vm_map`, `vm_unmap`, `vm_protect`, `vm_flush`, `vm_wait`, `vm_wake`; adoption (`klet_space_adopt`) and `klet_leave_space` | [Tenant memory], [vOSTD memory management] |
| `watch.c` | the per-processor watch timer `klet_watch_fn`, which also evicts a carrier it finds running kernelet code with a fatal signal pending; `klet_virq_redirect`, which points an interrupted instruction pointer at the image's upcall stub; `klet_watch_fire_now`, which makes the timer fire at once for a kick, and `klet_yield_body`, which calls `cond_resched()` on the Linux stack | [Virtual interrupts], [Processor sharing] |
| `sched.c` | the preempt notifiers (`klet_sched_in`/`out`: arming the watch, accounting for stolen time), `vcpu_on_spin`, and the kick IPI (`klet_kick_remote`, `klet_kick_ipi`) | [Tasks and virtual CPUs], [Virtual interrupts], [Processor sharing] |
| `evict.c` | the eviction sweep: taking a processor back from kernelet code of a dying sandbox, armed by every end of a sandbox while it has carriers | [Stopping a kernelet] |
| `switch.S` | `klet_switch` (the coroutine switch between a carrier's Linux stack and a kernelet stack), `klet_run_on_linux_stack`, the host scheduling stub `klet_yield_stub` and the eviction exit stub | [Two stacks], [Processor sharing], [Stopping a kernelet] |

Build products (`*.o`, `*.ko`, Kbuild's own files) are not in the repository.

[Endovisor UAPI]: ../book/src/design/the-endovisor-uapi.md
[Kernelet ABI]: ../book/src/design/the-kernelet-abi.md
[Carriers]: ../book/src/design/carriers.md
[Two stacks]: ../book/src/design/two-stacks.md
[User mode]: ../book/src/design/into-user-mode-and-back.md
[Tasks and virtual CPUs]: ../book/src/design/tasks-and-virtual-cpus.md
[Virtual interrupts]: ../book/src/design/virtual-interrupts.md
[Processor sharing]: ../book/src/design/sharing-a-processor-politely.md
[Stopping a kernelet]: ../book/src/design/stopping-a-kernelet.md
[Tenant memory]: ../book/src/design/tenant-memory-on-linux-page-tables.md
[vOSTD memory management]: ../book/src/design/what-vostd-adds-on-top.md
