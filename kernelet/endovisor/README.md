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
publishes the GS displacement of the current virtual CPU record pointer,
implements every service in the service table, and calls the image through
its entry table. A carrier enters through a syscall or resume hook.
Native x86-64 syscalls can use a dedicated assembly entry.
A separate hook checks interrupts returning to guest kernel code.

At the first carrier's arrival the endovisor maps the whole rounded `memory_initial` grant with `vmap()`. Each 4 KiB page has a 64-byte metadata slot in the grant's prefix. vOSTD manages the remaining pages for frames and heap allocations. vOSTD maps user frames and allocates lower page tables from this grant. The endovisor keeps a private array of Linux pages to release the entire grant after exit and last close, even when the guest ran no destructors.

It depends on the patch (`../linux/patches`) and on nothing else that is not
exported to modules, bar the one prototype it repeats for `flush_tlb_mm_range`.

## How it is built

`make endovisor-module` from the top level: an ordinary out-of-tree module
build against the patched tree in `.build/linux-6.16` (`make module
DIR=endovisor`). `Makefile` in this directory is the Kbuild file. The
images are built apart, by `make image` (`.build/<kernel>.image`), and one
module serves every kernel proper.

The supplied Linux kernel defaults to `preempt=full`. With any of the tested modes (`none`, `voluntary` and `full`),
Linux checks for pending reschedules before it resumes guest code after a physical interrupt.
Guest preemption guards and virtual IRQ masks cannot prevent this check.

## Module parameters

| parameter | default | what it does |
|---|---|---|
| `slice_extension` | 0 | allow Linux to grant [time slice extensions](../book/src/endovisor/carrier-scheduling.md) for guest guards and virtual interrupt dispatch |
| `klet_test_hooks` | 0 | enable the carrier tests and the `test_map_delay` service |
| `klet_test_pause_carrier` | 0 | pause allocation after admission for the cgroup migration test when test hooks are enabled |
| `klet_test_fail_carrier` | 0 | fail carrier allocation while test hooks are enabled |
| `klet_test_sleep_ms` | 20 | how long the test service sleeps, in milliseconds |

## Files

| file | what it is | related reading |
|---|---|---|
| `Makefile` | the Kbuild file: which objects make `endovisor.ko` | [Kernelet ABI] |
| `uapi/endovisor.h` | the endovisor UAPI, shared with host programs | [Endovisor UAPI] |
| `kernelet.h` | the C mirror of the image ABI (`struct klet_boot_args`, `klet_meta_slot`, `klet_services`, `klet_entry_table`, `klet_vcpu_rec`, `klet_space_rec`, `klet_mem_stats`), the kind, instance and carrier records, the counters and their module totals, and every internal declaration | [Kernelet ABI] |
| `main.c` | module init and exit (including the refusal to load on a kernel that emulates the vsyscall page); the device and its system operations (`KLET_GET_API_VERSION`, `KLET_KIND_REGISTER` with the checks of `init_module`, `KLET_KIND_LIST`, `KLET_KIND_UNREGISTER`); the lifeline file; the binary-format handler `klet_load_binary`, which makes the executing process the carrier of its virtual CPU: the checks, an emptied address space, every signal it can ignore ignored, not dumpable, named `kernelet/<slot>/<i>`, and the first arrival starting the sandbox; the module parameters; and the totals printed at unload | [Endovisor UAPI], [Kernelet ABI], [Carriers], [User mode] |
| `image.c` | the PIE loader: ELF/program-header and relocation checks; shared physical code/read-only pages; per-sandbox mappings and private data; the relocated entry table; mapping teardown | [Endovisor UAPI], [Kernelet ABI] |
| `sandbox.c` | `KLET_CREATE` and the table of sandboxes; the sandbox descriptor (`KLET_GET_VCPU_EXEC_FD`, `KLET_SET_CONSOLE`, `KLET_SET_LOG`, `KLET_KILL`, `read`, `write`, `poll`, `KLET_GET_STATS`, `release`); the exec descriptors' files; the start (`klet_sandbox_start`: the instance's image mapped, the grant, the boot arguments); the end (`klet_end`, `klet_sandbox_exited`) and automatic cleanup after exit and last close; the console and log rings and the work item that drains them | [Endovisor UAPI] |
| `carrier.c` | carrier lifecycle, entry and return hooks, signal handling, registers, the kernelet-stack pool and its bound, `klet_sandbox_gone` (releases the tenant spaces and stack pool after the last carrier exits), the service table, `klet_svc_body`, output, `user_run`, idle, kick, floating-point services, termination and service cost measurement | [Carriers], [Two stacks], [User mode], [Tasks and virtual CPUs], [Processor sharing], [Stopping a kernelet] |
| `space.c` | tenant memory: a `VmSpace` as a delegated Linux address space, user fault dispatch, `vm_create`, `vm_destroy`, `vm_activate`, `vm_flush`, `vm_wait`, `vm_wake`; adoption (`klet_space_adopt`) and `klet_leave_space` | [Tenant memory], [vOSTD memory management] |
| `watch.c` | the virtual clock | [Virtual interrupts] |
| `irq_return.c` | termination, scheduling and virtual IRQ delivery on return to guest kernel code | [Virtual interrupts], [Processor sharing] |
| `slice.c` | time slice grants, early returns and revocation | [Processor sharing] |
| `sched.c` | the preempt notifiers (`klet_sched_in`/`out`: publishing the vCPU record pointer, arming the watch, accounting for stolen time) and `vcpu_on_spin` | [Tasks and virtual CPUs], [Virtual interrupts], [Processor sharing] |
| `evict.c` | the eviction sweep: taking a processor back from kernelet code of a dying sandbox, armed by every end of a sandbox while it has carriers | [Stopping a kernelet] |
| `switch.S`, `offsets.c` | Carrier offsets generated by Kbuild, `klet_flat_entry` for native carrier syscalls, `klet_resume_user` and `klet_user_run` for user-mode transitions, `klet_switch` for a departing coroutine, `klet_run_on_linux_stack` and the eviction exit stub | [Two stacks], [Processor sharing], [Stopping a kernelet] |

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
