# mem: tenant memory, tested and measured

This kernel exercises vOSTD's `VmSpace`, backed by a Linux address space. vOSTD manages user mappings directly and asks Linux to invalidate cached translations. The kernel follows Asterinas's memory operations. Fault-around maps a 64 KiB window under one cursor, fork uses `cow_copy_pt`, and protection changes use a `protect_next` loop followed by one flush. `ostd::klet` supplies counters for Linux faults, service calls, range-lock waits and grace periods, plus a test hook that delays publication in the host.

The `func` scenario starts with `check_grant`. It checks that the 4 MiB grant leaves 1,008 usable pages after reserving frame metadata, verifies contiguous segments and frame references, and checks that a failed heap reallocation preserves the original buffer. With the grant exhausted it removes 512 pages both as a whole table and one at a time. It checks that the last mapping releases all three lower tables. Sparse inaccessible mappings exercise the first, second and final user PML4 slots. The COW test batches sparse leaves across an L1 boundary, verifies that a replacement leaves the parent intact, and checks one full invalidation and one grace period per whole-space unmap.

The `conc` scenario races two publishers in the same PML4 slot and tests cross-vCPU reclamation. While vCPU 0 exhausts the grant, vCPU 1 holds a single page, a three-page segment and an eight-page segment. On successive requests it returns the single page, drops the three-page segment intact, then releases the eight pages individually. Each time, vCPU 0 must recover the same range at its original address before requesting the next release. This tests whether three pages can be reused without a fourth free page and whether eight individually released pages can be coalesced while vCPU 1 waits. The test checks current and peak usage and finally reuses the eight pages one at a time.

The tests go by E-numbers in the code and the logs:

| mode | test | what it checks |
|---|---|---|
| `func` | `make -C poc mem-func` | E2: pages installed by vOSTD take no Linux fault; one tenant fault maps a sixteen-page fault-around window. E3: a protection change keeps the entries present; a write to a read-only page is one write protection fault. E4: a map under a preemption guard succeeds without a guest task switch. E10: `PROT_NONE` and back in the same leaf, contents intact. An IRQ switches spaces under a preemption guard while the task flushes the current space. |
| `r2` | `make -C poc mem-r2` | E5: Linux sleeps before publication under a guest spin lock, the mapping succeeds and the guest task keeps its CPU |
| `conc` | `make -C poc mem-conc` | E8: lockless copies on one vCPU against map/unmap loops on the other see no torn page and no foreign frame; a second cursor waits in `vm_wait` for one whose holder sleeps before publication. E11: a process exits under a copy into its memory, no frame is freed before the grace period, and the space is retired with interrupts off and drained later |
| `kill` | `make -C poc mem-kill` | E11: vCPU 1's carrier of a two-thread process is preempted by a competitor on its processor, sent `SIGTERM` and `SIGUSR1`, then 2000 rounds of `SIGQUIT`, `SIGABRT`, `SIGTSTP`, `SIGTTIN` and `SIGTTOU` (all ignored, and discarded when sent: it lives and runs, and none reaches its queue), stopped and continued (`SIGSTOP`, `SIGCONT`), then killed from outside while vCPU 0's thread faults in the same address space; the kill ends the whole sandbox cleanly. Meanwhile vCPU 1's tenant runs the rewind check: it counts in a register and in memory together, with a system call between batches, and a return to user mode that put back an earlier system call's registers would part the two |
| `killidle`, `killspin` | `make -C poc mem-kill` (its second and third boots) | vCPU 1's carrier killed with `SIGKILL` where Linux would not act on it by itself, because it is not on its way to user mode: asleep in `vcpu_idle` with nothing to run (`killidle`; the service path notices the kill), and running a kernel task that loops in kernelet code and calls no service (`killspin`; the guest return hook notices). Each kill must end the sandbox within two seconds, long before vCPU 0's tenant would have finished |
| `pressure` | `make -C poc mem-pressure` | E7: every entry survives Linux's reclaim while the guest swaps |
| `perf` | `make -C poc mem-perf` (measurement) | E6: first touch, map, protect, read after protect, copies. E9: fork of 64 MiB, the child's reads, the parent's re-reads, munmap |

[Delegating tenant memory to vOSTD](../../../book/src/design/tenant-memory-on-linux-page-tables.md)
explains the services, delegation, faults and adoption.
[What vOSTD adds on top](../../../book/src/design/what-vostd-adds-on-top.md)
explains the walk, copies, frame references, the range lock, online reclamation,
the retire list and the sleeping contract.
[What it costs](../../../book/src/design/what-it-costs.md#memory) gives the numbers.

## Files

| file | what it is |
|---|---|
| `src/lib.rs` | the kernel proper: a pinned FIFO scheduler, the tenant driver, and every scenario |
| `mem.S` | the tenant program: a command loop (touch, write, check, spin, read one, write one, and count, the rewind check's count kept in a register and in memory), timed per page with `rdtsc` |
| `Cargo.toml` | the crate |
