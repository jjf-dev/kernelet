# Kernelet patches for Linux 6.16

`0002-carrier-user-gs.patch` exports the x86 helpers for accessing the inactive GS base.

`0003-rseq-start-slice.patch` extracts the native grant helper.
`0004-carrier-slice.patch` shares rseq's grant, deadline and pinned timer with the endovisor.
The carrier path accepts no user pointer and requires an unregistered task.
It returns a grant through the image ABI, so only native user grants need syscall entry work.
The endovisor enables carrier grants with `slice_extension=1` at module load.
The guest return scheduling point works with extensions disabled.

`0006-flat-syscall.patch` lets native x86-64 syscall assembly call a carrier
after the Linux entry function has returned.
The optional `flat_entry` hook runs only for carrier-only work with kernel
stack offset randomization inactive.
Mixed work keeps the usual ptrace and seccomp ordering.
The assembly entry and the ordinary C hook share Linux syscall exit processing.

`0005-carrier-only-entry.patch` calls the syscall hook directly when the carrier bit is the only syscall work.
Mixed work follows the normal Linux entry order, including ptrace and seccomp.
If the hook declines a call, Linux finishes entry without invoking the hook again.

`0001-carrier-hooks.patch` installs the carrier hooks after the rseq backport. It uses
`CONFIG_KERNELET` to enable the following hooks and helpers.

- a `carrier_hooks` pointer in `struct task_struct` and a syscall-work bit, which
  together mark a task as a carrier (`include/linux/sched.h`,
  `include/linux/thread_info.h`, `include/linux/entry-common.h`);
- the syscall and resume hooks of `struct carrier_event_hooks` in the generic entry code
  (`kernel/entry/syscall-common.c` and `kernel/entry/common.c`): `on_syscall`, offered every system call of a carrier
  after seccomp, and `on_resume`, run on every exit to user mode with work
  pending, before signals are delivered (`include/linux/kernelet.h`). For a
  carrier, the exit loop runs Linux's own resume work, which clears
  `TIF_NOTIFY_RESUME`, *before* the hook rather than after it, so that a
  virtual interrupt the endovisor flags while the hook runs is not cleared
  with it but makes the loop run the hook again;
- an `on_kernel_return` hook in `irqentry_exit()`. It runs
  with interrupts disabled, before the normal Linux preemption check.
  For a guest frame the hook checks both reschedule flags and retires any grant before asking Linux to schedule. Linux retries the hook on return. The hook can redirect the saved IP and must never sleep. The endovisor checks returns to guest kernel
  code for fatal signals, pending reschedules,
  and unmasked virtual interrupts. The watch timer supplies guest ticks.
  Sandbox-wide eviction keeps its independent sweep;
- `kernelet_switch_mm()`, which makes the current user task run in another
  address space, modelled on `exec_mmap()` with the concurrency-id brackets
  (`kernel/fork.c`);
- `kernelet_mm_alloc()`, `mm_alloc()` with the sandbox's owner task as the
  memory controller's owner of the new address space (`kernel/fork.c`);
- two exports not already provided to modules: `kernel_clone`
  (`kernel/fork.c`), retained from the earlier carrier implementation,
  and `flush_tlb_mm_range` (`arch/x86/mm/tlb.c`), the synchronous
  flush of `vm_flush`;
- the Kconfig entry, which selects `PREEMPT_NOTIFIERS` (`init/Kconfig`);
- four more exports, for the endovisor's PIE image loader and registration:
  `set_memory_rox`, `set_memory_ro`, and `set_memory_rw`
  (`arch/x86/mm/pat/set_memory.c`) set executable/read-only permissions and
  restore backing-page writability before freeing; `modules_disabled`
  (`kernel/module/main.c`) is checked by `KLET_KIND_REGISTER` as by `init_module`.
  Each is one `EXPORT_SYMBOL_GPL` line:

  ```text
  arch/x86/mm/pat/set_memory.c  +EXPORT_SYMBOL_GPL(set_memory_rox);
  arch/x86/mm/pat/set_memory.c  +EXPORT_SYMBOL_GPL(set_memory_ro);
  arch/x86/mm/pat/set_memory.c  +EXPORT_SYMBOL_GPL(set_memory_rw);
  kernel/module/main.c          +EXPORT_SYMBOL_GPL(modules_disabled);
  ```

  `kernel_clone` is no longer used: the carriers are the holder's children,
  made by `fork`; its export stays in the patch.

The endovisor also needs the FPU mask, the memory-encryption mask when present,
and LSM-labelled inodes for its private address-space mount. These exports
use Linux module namespaces to restrict access.

The book explains the [carrier hooks and the image loader's exports](../../../book/src/design/carrier-hooks.md#the-patch-hunk-by-hunk),
[`kernel_clone`](../../../book/src/design/carriers.md#a-carrier-is-born-by-fork-and-exec)
and the [two address-space helpers](../../../book/src/design/tenant-memory-on-linux-page-tables.md).

The compatibility patches target the x86-64 build.

- `6.16-base.patch` supplies x86 syscall number 471 in the 6.16 tables, which end at 467.
  It also adapts the clone argument type, include dependencies and documentation context.
- `6.16-mm-cid.patch` keeps the MM CID helpers inside the 6.16 scheduler header guard after patch 24.
- `6.16-timer.patch` connects the v2 ABI fixes to the 6.16 timer code.
  This kernel programs timers immediately, so the wrapper needs no deferred rearm operation.

`0007-delegated-mm.patch` keeps the carrier's VMA tree and software user page table empty. Linux stores a second page table root in `mm->context.delegated_root`, registers it for kernel mapping updates and selects it when loading or checking CR3. Only vOSTD publishes user entries there. The patch routes user faults to the carrier before VMA lookup, excludes direct diagnostic walks, rejects address-space inheritance and frees both top-level pages at final mm release.
