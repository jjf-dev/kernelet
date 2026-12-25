# Delegating tenant memory to vOSTD

Asterinas already decides which virtual addresses a process may use, which frames back them and what happens on a fault. Requiring Linux to install every leaf duplicates work. Letting Linux walk those same leaves would also tie the lifetime of a guest table to every Linux reader that might be holding a pointer to it.

**Linux manages the kernel mappings and the hardware context. vOSTD manages the user mappings.** Linux's memory manager sees an empty user address space. The processor still translates tenant addresses in hardware.

<div class="background">

**Linux: the address space of a task.** An `mm_struct` contains a tree of virtual memory areas (VMAs) describing user ranges, a page table pointer called `pgd`, and architecture-specific state called `context`. Linux software usually walks the page table starting at `mm->pgd`. On x86 the processor starts from the physical address in CR3.

</div>

## Creating a space

`VmSpace::new()` calls `vm_create`. The endovisor asks Linux for a fresh **delegated mm**. The VMA tree and user half of `mm->pgd` stay empty throughout its lifetime. The x86 code allocates a second 4 KiB page and stores its kernel address in `mm->context.delegated_root`. The endovisor publishes the physical address of this hardware page table root in the space record.

```text
                        carrier mm_struct
                       /        |         \
             VMA tree       mm->pgd       context.delegated_root
              (empty)           |                   |
                      software page table    hardware page table  <── CR3
                        user   kernel          kernel    user
                       empty      |               |        |
                                  +-------+-------+        | PML4[0..255]
                                          |                v
                                 shared Linux kernel    vOSTD user tables
                                   page tables          in the grant
```

Each user PML4 entry covers 512 GiB. vOSTD can populate all 256 user entries within the supported range from 64 KiB up to, but excluding, `2^47 - 4 KiB`. Its private adapter validates the address before accessing a single aligned entry. It never forms an exclusive Rust reference to the whole shared page.

Both top-level pages use Linux's `pgd_ctor` under `pgd_lock`. It copies the kernel entries and registers each page on `pgd_list`. Existing entries lead to the same lower kernel tables, so an edit below the top level is visible through both. Linux uses its normal synchronization of registered page directories when it adds a top-level kernel mapping.

Delegation requires native four-level x86-64 paging with NX, compatible write-back cache attributes, and page-table isolation and memory encryption disabled. The host also rejects Xen PV and Hyper-V. These restrictions let the carrier use one hardware page table throughout user and kernel execution.

## The Linux contract

Linux refuses to create a VMA, allocate a user PUD through `__pud_alloc`, or clone the carrier's delegated address space. Ordinary software walks stop at the empty user half of `mm->pgd`. Two x86 fault diagnostics can start from CR3 directly. They skip the user walk when the loaded page table differs from the current software page table or the task has no mm.

These rules protect the guest from concurrent Linux walks by construction for the supported paths. Linux retains physical access to the tables. Any new host code that walks user addresses directly from CR3 must respect the same rule. Host services that require pinning a tenant page through a Linux user mapping are unavailable.

## The address-space switch

A virtual CPU [selects a space](tasks-and-virtual-cpus.md#one-carrier-many-threads) with `vm_activate`. The carrier adopts it before returning to user mode. When the mm changes, `kernelet_switch_mm` updates the current task and calls `switch_mm_irqs_off`. The x86 path uses `mm_hw_pgd` to select the hardware page table root for CR3 loads, reconstruction and consistency checks. For an ordinary mm the helper returns `mm->pgd`.

A syscall that returns to the same address space adds no page table switch on entry or return. Linux continues to track the mm's CPU mask and TLB generation.

<div class="background">

**Linux: changing a task's address space.** Linux switches a task's address space in two places, neither usable by a user task, and a module cannot write a third. Linux has the operation twice: for a kernel thread that borrows a user address space ([`kthread_use_mm()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/kthread.c#L1439)), and for `execve` ([`exec_mmap()`](https://elixir.bootlin.com/linux/v6.12/source/fs/exec.c#L958)), which replaces a process's address space with a fresh one. Neither will do for a user task that wants to swap between address spaces it holds references to: the first warns if its caller is not a kernel thread and takes the references a kernel thread needs, which a user task must not, and the second is private to `exec` and drops the task's reference to the old space. And a module cannot write its own, because everything the switch touches is private to the core kernel.

</div>

The helper does what the two have in common: under the task's lock and with interrupts off, set the task's `mm` and `active_mm` to the new space, load the new page table with the architecture's `switch_mm_irqs_off()`, and keep Linux's per-space bookkeeping in step. It consumes the caller's reference on the new space and hands back the old one, for the caller to drop in a context that may sleep.

*Simplified from `linux/patches/kernelet/0001-carrier-hooks.patch`, showing `kernelet_switch_mm`.*

```c
struct mm_struct *kernelet_switch_mm(struct mm_struct *mm)
{
	struct task_struct *tsk = current;
	struct mm_struct *old_mm;

	if (tsk->mm == mm)
		return mm;
	sched_mm_cid_before_execve(tsk);      /* release the old space's concurrency id ... */
	task_lock(tsk);
	local_irq_disable();
	old_mm = tsk->active_mm;
	tsk->active_mm = mm;
	tsk->mm = mm;
	membarrier_update_current_mm(mm);
	switch_mm_irqs_off(old_mm, mm, tsk);  /* load the page table */
	local_irq_enable();
	task_unlock(tsk);
	lru_gen_use_mm(mm);
	sched_mm_cid_after_execve(tsk);       /* ... and take one in the new */
	return old_mm;
}
```

Linux adds the mm to its reclaim list at creation and marks it in use on a switch. With no VMAs, the scanner finds no tenant mappings. The sandbox retains its grant until teardown.

The two `sched_mm_cid_*` brackets are not optional. Linux gives each address space a small pool of *concurrency ids*, one per processor currently running one of its tasks, which programs may use to index per-processor data; a task that changes address space must return its id to the old space and take one from the new. Without the brackets a carrier would leak one concurrency id per switch, invisibly, until the pool ran dry and the scheduler spun forever under a run-queue lock. That is the kind of bookkeeping that makes the helper belong in Linux rather than in a module.

*Simplified from `endovisor/space.c`: `klet_space_adopt_slow`.*

```c
int klet_space_adopt_slow(struct klet_carrier *c, u64 id)
{
	sp = klet_space_get(c->inst, id);                      /* the space must be this kernelet's */
	if (current->mm != sp->mm) {
		mmget(sp->mm);                                    /* a reference for the helper to consume */
		old = kernelet_switch_mm(sp->mm);
		mmput(old);                                       /* the one it handed back */
		if (c->blank_mm) { mmput(c->blank_mm); c->blank_mm = NULL; }   /* the empty one is never needed again */
	}
	klet_space_put(sp);
	return 0;
}
```

The endovisor retains an mm reference from creation until `vm_destroy`. An adopting carrier has its own reference, which can outlive the guest space.

## The four edits

| Operation | vOSTD | Linux |
| --- | --- | --- |
| Map | Consume a grant-backed `UFrame` and install a user leaf with the OSTD cursor. | No service call. |
| Protect | Atomically update the requested permissions, preserving hardware updates to accessed and dirty bits. | Invalidate the queued translations at dispatch. |
| Unmap | Remove leaves or detach a subtree, retaining all removed references. | Invalidate the affected range or the entire mm when tables were detached. |
| Flush | Identify the owning address space and wait for prior software copies. | Run a synchronous `flush_tlb_mm_range` on that mm. |

The [guest page table adapter](what-vostd-adds-on-top.md#who-holds-the-frame) converts the sandbox frame address into a host physical address. The only way for the safe kernel to install a leaf is to supply a live user frame. Page table frames have a separate metadata type. The endovisor no longer takes an address and frame number from the guest on every edit.

## Faults

The x86 user fault path calls `on_user_fault` before it looks for a VMA. It checks the loaded hardware page table root. The endovisor checks the carrier state and the selected space, records the address and hardware error code, then requests a resume callback. Linux accounts a successfully forwarded event as a minor fault. A failed check stops the carrier. Kernel-mode faults continue through Linux's normal exception recovery.

```mermaid
sequenceDiagram
    participant CPU as Tenant CPU
    participant L as Linux
    participant E as Endovisor
    participant K as Asterinas and vOSTD
    CPU->>L: User page fault
    L->>E: on_user_fault(address, error)
    E-->>L: Request resume callback
    L->>E: on_resume
    E->>K: Deliver user exception
    K->>K: Check Vmar and update the hardware user table
    K->>E: user_run
    E-->>CPU: Return to user mode
```

## Releasing the space

Normal retirement drains the user tree through [the same reclamation path as unmap](what-vostd-adds-on-top.md#who-holds-the-frame). Linux's `exit_mmap` cannot do this work because it sees no VMAs. On forced termination, the endovisor waits for the carriers to leave, clears the user half of each hardware page table root and flushes the entire mm with `freed_tables` set. It can then release the grant without interpreting a partially updated guest tree.

The two top-level pages remain registered until Linux drops the final mm reference. This also covers a CPU that retained the mm in lazy TLB mode.
