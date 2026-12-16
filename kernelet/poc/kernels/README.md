# kernels: the kernels proper

Each subdirectory is one kernel proper, a crate compiled against vOSTD
(`../../vostd`). The five teaching kernels embed a tenant program (`<name>.S`,
assembled by the Makefile into `<name>/<name>`); the PIE test runs entirely
in kernel mode. Each has a `README.md`. `make -C poc <name>` from the Kernelet root builds the image
with that kernel, boots it and checks the serial log; the Makefile's
`KLET_KERNEL` variable selects one.

| directory | the kernel | the book |
|---|---|---|
| `hello/` | the OSDK 100-line Hello World example, compiled directly against vOSTD | [The first kernel we will run](../../book/src/introduction/the-first-kernel-we-will-run.md) |
| `pie/` | concurrent instances of one PIE kind, sharing physical code pages while checking private initialized data, BSS and relocated pointers; destroy and replace an instance while another runs | [Endovisor UAPI] |
| `probe/` | demand paging, a refused allocation, exceptions that are not page faults, and the kills and signals that end a sandbox | [User mode], [Stopping a kernelet] |
| `yield/` | host progress during guarded computation under all three Linux preemption models | [Virtual interrupts], [Processor sharing] |
| `sched/` | a scheduler of the kernelet's own, fairness and performance measurements | [Tasks and virtual CPUs], [Measurements] |
| `mem/` | tenant memory on Linux page tables, and its measurements | [Tenant memory], [vOSTD memory management], [Measurements] |
| `panic/` | verifies sandbox termination under abort and cleanup under unwind | panic recovery |

[Endovisor UAPI]: ../../book/src/design/the-endovisor-uapi.md
[User mode]: ../../book/src/design/into-user-mode-and-back.md
[Tasks and virtual CPUs]: ../../book/src/design/tasks-and-virtual-cpus.md
[Virtual interrupts]: ../../book/src/design/virtual-interrupts.md
[Processor sharing]: ../../book/src/design/sharing-a-processor-politely.md
[Stopping a kernelet]: ../../book/src/design/stopping-a-kernelet.md
[Tenant memory]: ../../book/src/design/tenant-memory-on-linux-page-tables.md
[vOSTD memory management]: ../../book/src/design/what-vostd-adds-on-top.md
[Measurements]: ../../book/src/design/what-it-costs.md
