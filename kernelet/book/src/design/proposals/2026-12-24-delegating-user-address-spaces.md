# 2026-12-24 Delegating user address spaces to Kernelet

- Status: Draft
- Author: [StevenJiang1110](https://github.com/StevenJiang1110)
- Affected chapters: [Tenant memory](../tenant-memory-on-linux-page-tables.md), [What vOSTD adds on top](../what-vostd-adds-on-top.md), [The kernelet ABI](../the-kernelet-abi.md) and [Stopping a kernelet](../stopping-a-kernelet.md)

## 1. Motivation

Asterinas decides which user addresses a process may access, but Linux owns the page tables that enforce those decisions.

<div class="background">

**Linux: ranges and translations.** A [carrier](../carriers.md) is the Linux task that runs a kernelet's virtual CPU (vCPU). Its active address space is described by a `struct mm_struct`, or **mm**. A virtual memory area (VMA) describes a range and its permissions. A page-table entry (PTE) records the translation and permissions currently installed for a page.

</div>

### Why these three approaches fall short

1. **Let Linux update the user page tables.** This is how Kernelet works today. Asterinas already tracks each mapping and its permissions in `Vmar`, yet vOSTD must [call the endovisor](../tenant-memory-on-linux-page-tables.md#the-four-edits) for each page it maps or protects. Each call takes Linux's address space lock and looks up [the same VMA covering the entire user range](../tenant-memory-on-linux-page-tables.md#creating-a-space).
2. **Let vOSTD update user page tables that Linux can still walk.** Direct updates eliminate those per-page calls. But vOSTD must coordinate each update with concurrent Linux readers and delay freeing a table until all readers have finished with it.
3. **Switch page tables on every system call.** Linux could use its own page table without guest user mappings for both software and hardware walks in kernel mode, then restore the guest's page table on return. This keeps ordinary Linux walks out of the guest's user tables, but even a call like `getppid()` pays for two extra switches.

These choices also affect how much code vOSTD must maintain. Native OSTD can keep a mapping in a page-table entry even when the CPU cannot read it. To coexist with Linux's interpretation of those entries, vOSTD currently tracks [unreadable mappings](../what-vostd-adds-on-top.md#a-page-without-read-permission) in a separate tree.

### Design goals

1. **Give the guest sole responsibility for user mappings.** Asterinas manages ranges, permissions and fault policy. vOSTD updates the user page tables and reclaims empty tables while the process runs. A clear ownership boundary should eliminate duplicate work and the need to coordinate with concurrent Linux page-table walkers.
2. **Preserve the performance of user memory access and system calls.**
   - **Keep address translation in hardware.** Translating every user load and store in software would be prohibitively expensive. Without a second translation stage, the carrier's hardware page tables must map user addresses directly to host physical frames.
   - **Avoid extra page-table switches on entry and return.** A carrier should keep the same hardware page table root [across the user–kernel boundary](../into-user-mode-and-back.md) unless it changes address spaces. With CPU translation tags (PCID) disabled, two extra switches raised median LMbench `getppid()` latency in Kernelet from 90.95 ns to 256.65 ns (2.82×).
3. **Reuse OSTD's user page table implementation.** Share the code that represents mappings, walks and locks page tables, and manages node lifetimes. Keep host-specific details out of those algorithms so the two implementations can evolve together.

<div class="background">

**x86-64: extended page tables (EPT).** Intel's EPT lets a virtual machine's page tables name guest physical frames. The CPU translates those into host physical frames in a second step. Kernelet has no EPT layer of its own.

</div>

## 2. A prior approach: Removing the Linux VMA

Under **NO VMA**, the endovisor creates the mm without a Linux VMA and Linux routes user faults directly to the guest. Asterinas checks its own range tree, and vOSTD edits the user mappings in the page table shared by Linux and the CPU.

Linux's VMA tree is empty, yet its page table still contains the guest's user mappings.

### Linux can still walk user page tables without a VMA

<div class="background">

**Linux: the address space descriptor.** Linux stores the VMA tree and the page table root in separate fields of the same `mm_struct`.

*Selected fields from [Linux 6.16's `struct mm_struct`](https://github.com/torvalds/linux/blob/v6.16/include/linux/mm_types.h#L933-L1216). Unrelated fields and layout details are omitted.*

```c
struct mm_struct {
    atomic_t mm_count;           // References to the descriptor itself
    struct maple_tree mm_mt;     // VMAs indexed by virtual address
    pgd_t *pgd;                  // Page table root for Linux software walks
    atomic_t mm_users;           // References to the user address space
    mm_context_t context;        // Architecture-specific address space state
    unsigned long cpu_bitmap[];  // CPUs tracked for translation invalidation
};
```

A VMA lookup searches `mm->mm_mt`. A software page-table walk can start directly at `mm->pgd` and follow the entries for a user address without consulting the VMA tree. On x86-64, the CPU starts at the page table root selected by CR3. In the four-level configuration used here, Linux page-table isolation is disabled, so both walks currently start at the same page table root.

</div>

The [fast path of `get_user_pages_fast()`](https://github.com/torvalds/linux/blob/v6.16/mm/gup.c#L3246-L3265) tries to acquire a page reference without first looking up a VMA. The [perf page-size query](https://github.com/torvalds/linux/blob/v6.16/kernel/events/core.c#L8075-L8159) also walks the tables directly. In an experiment with a single page table root, setting `_PAGE_SPECIAL` on a 4 KiB leaf prevented the fast path from taking a reference. Both paths still read the PTE, and perf reported 4 KiB.

### Concurrent readers complicate page-table reclamation

Suppose vOSTD detaches a page table just after a Linux reader follows the link to it. The table must remain allocated until that reader finishes. Keeping all tables until process exit postpones this problem at the cost of retaining every table the process ever used. If the reader also retains access to the data frame, the guest must delay reuse of that frame until the access ends.

**Even for one Linux version, we must identify every path that can walk the guest's user tables.** For each path, we must show that it tolerates concurrent updates and respects both lifetimes. Telling readers to skip a delegated subtree still leaves us with the task of proving that every reader honors the rule, even on walks that cross into the subtree from an adjacent range.

## 3. Two views of the user page table

Under NO VMA, the kernelet manages the process's user address space. Linux manages the kernel address space, switches between address spaces and invalidates cached translations across CPUs.

The problem is the mismatch between Linux's VMA tree and its software view of the page table. The empty VMA tree says Linux manages no user ranges, yet Linux walkers can still follow links into the very tables vOSTD must update.

**The carrier and Linux's memory manager need different views of the user page table.** A load by the tenant must reach the mapped frame. An ordinary Linux walk for the same address should stop before it reaches any table that vOSTD edits.

### Implementing the two views with separate page table roots

Linux assigns two page table roots to the same mm, one for each kind of walk.

- **The carrier's view.** Linux loads the **hardware page table root** into CR3. Its user entries lead to the tables that vOSTD maintains.
- **The Linux memory manager's view.** The **software page table root** in `mm->pgd` has no present user entries. A walk for a user address stops there.

Linux can walk the software page table while the hardware page table root stays loaded. The carrier can therefore enter the kernelet and return to the same address space without switching page table roots.

### Unmapping through the Linux VMA leaves the hardware mapping intact

If we keep the Linux VMA, Linux still treats the range as its responsibility. Yet the software page table contains no entries for the mappings that Linux would need to revoke.

The [current unmap service](../tenant-memory-on-linux-page-tables.md#the-four-edits) calls [`zap_vma_ptes()`](https://github.com/torvalds/linux/blob/v6.16/mm/memory.c#L1893-L1917) on the Linux VMA. The software walk finds nothing to clear. Even after a full translation-cache flush, the next user load follows the hardware page table and reaches the same frame.

Retaining the Linux VMA would require us to identify every operation that relies on it to manage a live mapping and either redirect that operation or reject it. **Removing the VMA alone leaves us auditing readers that bypass it. Separating the page table roots alone leaves us auditing operations that rely on it.**

## 4. Our method: An mm that looks empty to Linux’s memory manager

**The proposal combines NO VMA with separate page table roots.** Linux's generic memory manager sees an mm with no user space. Both the VMA tree and the user half of the software page table root stay empty. Linux still uses the mm to select the hardware page table root and track which CPUs must discard cached translations.

An empty VMA tree would normally leave the entire user range available for new Linux mappings. Here the kernelet owns that range, including the gaps between guest mappings. Linux therefore marks the mm as delegated before making it available to other tasks and rejects any attempt to add a user VMA.

![A delegated mm stores the software page table root in mm->pgd and the hardware page table root in mm->context.delegated_root. Linux software walks find no user mappings. The CPU uses CR3 to reach the guest's user frames.](2026-12-24-delegating-user-address-spaces.svg)

**Both pointers belong to the same `mm_struct`.** Linux software walks still start at `mm->pgd`. The prototype adds a `void *delegated_root` field to the [x86 address space context](https://github.com/torvalds/linux/blob/v6.16/arch/x86/include/asm/mmu.h#L22-L84) (`mm_context_t`). **`mm->context.delegated_root` holds the kernel virtual address of the hardware page table root.** Linux uses its physical address when building CR3.

### Ownership of user ranges and page table entries

<div class="background">

**x86-64: the four levels of a page table.** The top-level table, the PML4, has 512 eight-byte entries. Each selects a 512 GiB region. For a 4 KiB page, Linux calls the next two tables the PUD and PMD. The last table holds PTEs naming individual frames.

</div>

**Ownership is per PML4 entry.** Linux maintains kernel entries 256–511 in both page table roots. vOSTD writes user entries 0–255 in the hardware page table root and attaches the PUDs itself. These entries span 128 TiB, subject to the [guest's address limits](../tenant-memory-on-linux-page-tables.md#creating-a-space). The extra page table root costs 4 KiB per mm. Each user mapping exists only once.

### Reusing OSTD’s user page table implementation

Once Linux software walks can no longer reach the user entries, vOSTD can give those entries the same meaning as native OSTD. We propose to share OSTD's page table nodes and cursors. A cursor controls access to a range while the caller queries or changes its mappings. vOSTD supplies the Linux-owned hardware page table root, translates frame addresses and asks Linux to invalidate cached translations.

**One representation for all mappings.** With `PROT_NONE`, the process still owns a mapping but cannot access it. OSTD records the frame in the leaf and clears the hardware present bit. Its cursor can still find the mapping and restore access in place. Adopting this representation removes vOSTD's separate `withheld` tree.

**Reclaim empty tables during execution.** A sandbox has a fixed [memory grant](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/kernelet/vostd/src/mm/frame/README.md). Keeping every table until process exit would let a process consume that grant by repeatedly mapping and unmapping one page in different regions.

For example, one leaf table covers an aligned 2 MiB range of 512 ordinary 4 KiB pages. To unmap the entire range, vOSTD can detach the table at its parent. It can return the table to the grant allocator once Linux has invalidated stale translations and prior vOSTD readers have finished. With ordinary Linux walks stopped at the software page table root and [direct access paths](#51-how-can-we-ensure-that-linux-does-not-modify-the-guests-user-page-tables-during-delegation) excluded, **vOSTD needs no separate wait for Linux software readers**. The same rule applies when individual unmaps remove the last mapping in a table.

### Reusing Linux’s address space switching and TLB management

**Creation.** Before publishing a delegated mm, the prototype calls `_pgd_alloc(mm)` to allocate an extra page and stores the pointer in `mm->context.delegated_root`. An ordinary mm leaves this field null. For vOSTD, the [endovisor](../../endovisor/README.md) must change the [space record](../the-kernelet-abi.md#the-three-tables) field `root_paddr` from `__pa(mm->pgd)` to `__pa(mm->context.delegated_root)` for a delegated mm. Linux must prevent a native `fork` or `clone` from inheriting the binding.

**Switching from one process to another.** The carrier adopts the [selected address space](../tenant-memory-on-linux-page-tables.md#the-address-space-switch) just before returning to user mode. Both `kernelet_switch_mm()` and a Linux context switch reach [`switch_mm_irqs_off()`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/tlb.c#L782-L795). On x86-64, `prev` is the mm currently loaded on this CPU and `next` is the target mm.

If `prev == next`, Linux [can skip the CR3 write](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/tlb.c#L840-L900). This works because the hardware page table root stays fixed for the lifetime of the mm. Otherwise, Linux chooses an address space identifier and decides whether cached translations need flushing. **Both branches use `mm_hw_pgd(next)` to select the hardware page table root.** The helper falls back to `next->pgd` for an ordinary mm.

*Linux 6.16 prototype helper in `arch/x86/mm/tlb.c`.*

```c
static inline pgd_t *mm_hw_pgd(struct mm_struct *mm)
{
    return mm->context.delegated_root ?: mm->pgd;
}
```

*Changes to the two [CR3 loads in `switch_mm_irqs_off()`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/tlb.c#L924-L945). Unrelated lines omitted.*

```diff
 if (ns.need_flush) {
     ...
-    load_new_mm_cr3(next->pgd, ns.asid, new_lam, true);
+    load_new_mm_cr3(mm_hw_pgd(next), ns.asid, new_lam, true);
     ...
 } else {
-    load_new_mm_cr3(next->pgd, ns.asid, new_lam, false);
+    load_new_mm_cr3(mm_hw_pgd(next), ns.asid, new_lam, false);
     ...
 }
```

[Both branches write CR3](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/tlb.c#L564-L582). Linux [builds the CR3 value](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/tlb.c#L160-L183) from the physical address and the address space settings. Passing `false` preserves cached translations for the selected address space. After writing CR3, Linux records `next` in the CPU's `loaded_mm`. The prototype also uses `mm_hw_pgd()` wherever this code reconstructs or checks CR3.

**Invalidation.** When vOSTD detaches a page table, the endovisor must pass `freed_tables = true` to `flush_tlb_mm_range()` for the affected mm. This covers CPUs that retain the address space after switching to a kernel thread. Linux still tracks which CPUs have used the target mm and which translations they must discard. A backend that identifies the target by [the physical address of `mm->pgd`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/hyperv/mmu.c#L81-L90) must use the hardware page table root's physical address or decline delegation.

### Routing user page faults to the guest

A hook [before Linux looks for a VMA](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/fault.c#L1324-L1334) replaces the [VMA callbacks](../tenant-memory-on-linux-page-tables.md#faults). It records the hardware fault for the [resume hook](../into-user-mode-and-back.md#coming-back-by-an-exception) to deliver to Asterinas.

*Proposed pseudocode for a user address. Kernel copies use Linux's fault recovery.*

```text
on_page_fault(regs, address, error):
    if kernel_mode(regs) or not delegated(current.mm):
        return linux_fault_path(regs, address, error)
    require live_carrier_for(current.mm, loaded_root()) or stop
    record_exception(address, error)
    request_resume_hook()

when user_run returns the exception to Asterinas:
    with process.vmar.read_lock():
        mapping = process.vmar.lookup(address)
        if missing(mapping) or not mapping.allows(error.access):
            return report_invalid_access()
        mapping.resolve_fault(address, error, process.vm_space)
    retry_instruction_on_success()
```

## 5. Safety of the delegated mm

Linux retains access to the physical pages holding the guest's tables. Its software and hardware walks may disagree about a user address, but must agree about every shared kernel mapping. These properties impose three requirements on Linux.

### 5.1. How can we ensure that Linux does not modify the guest's user page tables during delegation?

**Linux must honor a new ownership contract for each delegated mm.** During delegation, vOSTD is the only software allowed to modify entries 0–255 of the hardware page table root or the user tables below them. Linux may update entries 256–511 for kernel mappings, but must never overwrite the entire hardware page table root. Linux retains write access through its direct map, so this contract relies on [trusted Linux code](../../introduction/threat-model.md#who-has-to-be-trusted).

**Separate page table roots narrow the audit.** Linux keeps the user entries of `mm->pgd` empty and rejects attempts to install or import user tables there. A walk starting at `mm->pgd` therefore cannot reach the guest's user tables. We must audit every Linux path that bypasses `mm->pgd` and accesses the hardware page table root or a lower user table through a direct pointer.

For the four-level x86-64 prototype, we reviewed three such sites in Linux 6.16. Only two needed new checks. This count excludes code that merely loads or compares the physical address of the hardware page table root without reading or writing any entries.

- **One writer.** [`sync_global_pgds_l4()`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/init_64.c#L170-L212) obtains pointers to page table roots from `pgd_list`. Its callers pass only kernel addresses when [extending the direct map](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/init_64.c#L725-L771) or [mapping page metadata](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/init_64.c#L1546-L1568), so it updates only [kernel entries](#53-how-does-linux-keep-kernel-mappings-in-sync-across-the-two-page-table-roots).
- **Two readers.** [`dump_pagetable()`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/fault.c#L350-L388) and [`show_fault_oops()`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/fault.c#L508-L535) read the physical address of the hardware page table root from CR3. The prototype makes both skip guest user addresses so that neither can follow a pointer while vOSTD reclaims the table.

On [forced termination](#normal-retirement-and-forced-termination), the host may take ownership and clear the user entries only after it has stopped all guest access.

### 5.2. Can a carrier run correctly when Linux and the CPU disagree about user mappings?

**Yes. In the current x86-64 configuration, the carrier can run without Linux finding the guest's user mappings in `mm->pgd`.** A failed software lookup means Linux manages no mapping at that address. The CPU may still be able to access it.

Linux can [switch address spaces and invalidate cached translations](#reusing-linuxs-address-space-switching-and-tlb-management) without looking up a user PTE. It [forwards user faults](#routing-user-page-faults-to-the-guest) to Asterinas, which checks the guest's own address ranges. Asterinas handles operations such as futex wakes that need to identify the underlying page. vOSTD and the endovisor are responsible for revoking guest mappings, even when Linux kills a carrier.

<details>
<summary>Examples from thread exit, memory pressure and address space teardown</summary>

#### A host futex wake can fail at thread exit

At thread exit, Linux uses [the virtual address stored in `clear_child_tid`](https://github.com/torvalds/linux/blob/v6.16/kernel/fork.c#L1418-L1429) to write zero and then call `FUTEX_WAKE`. The CPU can complete the store, but Linux cannot [find the backing page](https://github.com/torvalds/linux/blob/v6.16/kernel/futex/core.c#L631-L648) through `mm->pgd` to identify the shared futex's wait queue.

The carrier avoids this dependency. Linux [clears the old registration during exec](https://github.com/torvalds/linux/blob/v6.16/fs/exec.c#L845-L860) before the carrier adopts the delegated mm. The [syscall hook](../carrier-hooks.md) routes subsequent registrations and futex operations to Asterinas.

#### The Linux OOM reaper cannot reclaim guest pages

When Linux runs out of memory, the [out-of-memory (OOM) reaper](https://github.com/torvalds/linux/blob/v6.16/mm/oom_kill.c#L515-L562) scans the victim's VMAs to unmap eligible pages. A delegated mm has no VMAs, so the scan can finish successfully without revoking a single hardware mapping. The current Kernelet VMA also falls outside this mechanism because the reaper skips `VM_PFNMAP` mappings.

If Linux kills a carrier, [the sandbox shuts down](../stopping-a-kernelet.md#stopping-from-outside). The endovisor must revoke the guest mappings before returning the sandbox's [memory grant](../the-kernelet-abi.md#the-grant-and-the-direct-map) to Linux.

#### Linux skips user page table teardown in `exit_mmap()`

A carrier can exit while it still uses the delegated mm. The endovisor also holds a user reference to that mm. When the last user reference is dropped, [`exit_mmap()`](https://github.com/torvalds/linux/blob/v6.16/mm/mmap.c#L1266-L1297) finds no VMA and skips unmapping, freeing user page tables and flushing their cached translations.

vOSTD must detach the user tables and request a TLB flush during [normal retirement](#normal-retirement-and-forced-termination). On forced termination, the endovisor takes over once all carriers have stopped. Linux keeps both page table roots until the final mm reference is dropped.

</details>

### 5.3. How does Linux keep kernel mappings in sync across the two page table roots?

**The software and hardware page table roots point to the same lower-level kernel page tables.** Linux uses its existing list of page directories to propagate new top-level kernel entries to both page table roots.

**Registering both page table roots.** Linux creates the software page table root through [the usual path](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/pgtable.c#L328-L353). The prototype allocates the hardware page table root separately and calls [`pgd_ctor()`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/pgtable.c#L82-L100) under `pgd_lock`. The constructor copies the kernel entries from `swapper_pg_dir` and registers the page in `pgd_list`. Linux registers the software page table root on the same list during normal allocation.

**Updating an existing subtree.** Suppose entry 300 in each page table root points to the same kernel PUD. A change to a PTE below it is visible to both software and hardware walks. Linux still invalidates stale translations in the usual way.

**Adding a new subtree.** If [extending the kernel direct map](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/init_64.c#L738-L770) requires a new PUD, Linux fills the missing link in every registered page table root.

*Simplified pseudocode for [Linux 6.16's `sync_global_pgds_l4`](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/init_64.c#L170-L212) for one newly populated kernel entry.*

```text
sync_kernel_entry(i):
    link = swapper_pg_dir[i]
    with pgd_lock:
        for page_table_root in pgd_list:
            with page_table_root.mm.page_table_lock:
                if empty(page_table_root[i]):
                    page_table_root[i] = link
                else:
                    assert same_pud(page_table_root[i], link)
```

Registration and propagation both hold `pgd_lock`. A new page table root either copies the link at creation or joins the list in time to receive it. The existing mechanism fills empty entries and checks that populated entries already point to the same PUD. It assumes Linux keeps that link stable.

## 6. Managing the lifetime of user mappings

<details>
<summary>Implementation details</summary>

### Sharing the page table code with OSTD

The proposed integration has three points where vOSTD must supply host-specific behavior.

- **Top-level storage.** Native [`PageTable`](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/mm/page_table/mod.rs#L325-L331) owns its top node as a [typed frame](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/mm/page_table/node/mod.rs#L60-L73). vOSTD needs a borrowed view of entries 0–255 in the hardware page table root. The space owns the bookkeeping for this view. Linux retains the page itself.
- **Frame addresses.** vOSTD's `Paddr` identifies a page in the sandbox grant. Hardware entries must encode the corresponding host physical address. Translate in both directions at the [entry encoding and decoding boundary](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/mm/page_table/node/pte_state.rs#L35-L81), for both leaves and table links. The shared cursor continues to work with sandbox frame identities.
- **Invalidation and reclamation.** OSTD's [unmap path](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/mm/vm_space.rs#L475-L540) hands detached frames and subtrees to its TLB flusher. vOSTD must route invalidation to Linux and cover both guest table walks and software copies before releasing references.

The goal is to build both kernels from the same node and cursor source files. Before retiring vOSTD's striped range locks, we need to check that the shared locking protocol allows readers to finish even when a carrier blocks. A reclamation test should exhaust the grant, unmap a full table and then repeat the test one page at a time. In both cases the allocator must recover the table while the space remains live.

### Representing an inaccessible mapping

Native [x86 OSTD](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/arch/x86/mm/mod.rs#L188-L201) distinguishes an absent entry from a mapped 4 KiB page using bit 7. The hardware present bit controls whether the CPU can use the mapping. A `PROT_NONE` leaf still owns a frame reference and counts as a child when testing whether a table is empty. Software copies must check access permissions before using the frame's kernel address.

Bit 7 also selects a cache type through the x86 page attribute table (PAT). [Native OSTD programs the PAT](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/arch/x86/mm/pat.rs#L8-L25) itself. Linux controls it on a carrier. For the proposed write-back mappings, the [Linux 6.16 layouts](https://github.com/torvalds/linux/blob/v6.16/arch/x86/mm/pat/memtype.c#L275-L346) assign write-back to both indices 0 and 4. vOSTD must check the host layout before reusing the encoding. If the layout differs, the x86 adapter must use a compatible validity marker or decline delegation.

### Accessing the shared hardware page table root from Rust

Linux and vOSTD write different entries in the same physical page. Creating an exclusive Rust reference to the whole hardware page table root would claim access to Linux's entries too. Instead, vOSTD's private `unsafe` code validates the full user range and accesses one aligned entry at a time.

The kernel proper can request mapping changes through the [cursor interface](../what-vostd-adds-on-top.md#the-range-lock). It receives neither a pointer to the hardware page table root nor an operation that writes arbitrary entry bits.

### Checking frame ownership before installing a mapping

Today `klet_space_insert` in `endovisor/space.c` checks each frame against the sandbox's [grant](../the-kernelet-abi.md#the-grant-and-the-direct-map), the physical memory the host assigned to it. With direct edits the host loses that independent check. vOSTD must enforce two rules.

- A leaf accepts only a live user frame (`UFrame`) from this grant. The leaf retains that reference across permission changes, including `PROT_NONE`.
- A table link names an initialized table of the right level in the same space. The grant allocator supplies typed frames for these nodes. Their metadata prevents them from being exposed as user frames. Linux accounts for the two page table roots separately.

### Concurrent installation of the first PUD

Two vCPUs mapping different pages in the same 512 GiB region can race to install its first PUD. The borrowed top-level view must provide the same synchronization as a native parent node. A walk that encounters a detached node must retry from a live ancestor.

*Proposed pseudocode for installing the first PUD. Removal uses the same parent lock.*

```text
user_pud(space, address):
    require address in the validated user range
    slot = space.hardware_page_table_root.user_entry(address >> 39)
    with parent_lock(slot):
        if empty(slot):
            candidate = allocate_zeroed_table(space, PUD) or fail
            publish_release(slot, candidate)
        return pin_live_child(slot)
```

A lookup retains protection on the child before releasing the parent lock. Removal must exclude new publications into the detached subtree. Every path that allocates a candidate must release it if publication fails.

### Copying user data from the intended address space

A kernel copy can target a different address space from the one currently loaded. If the guest selects B while A's hardware page table root is still loaded, a direct copy intended for B can read A's data without faulting.

The initial design keeps [vOSTD's software copy](../what-vostd-adds-on-top.md#copying-to-and-from-the-tenant). It walks the target space's hardware page table explicitly and copies through the frame's kernel address. This affects kernel copies only. User instructions still use hardware translation.

A later direct-copy optimization could use a user pointer after checking the selected space, its generation, the carrier's mm and the loaded hardware page table root within the protected operation. On mismatch it must fall back to the software copy. After a partial fault, it must copy only the remaining bytes.

### Revoking write access at `fork`

At a guest `fork`, Asterinas copies the parent's ranges into a new `Vmar`. The endovisor creates a fresh delegated mm for the child. Parent and child have separate user page tables but can share private data frames until either writes.

To share a writable page safely, vOSTD must revoke the parent's write access before the child runs. vOSTD clears the writable bit with an atomic compare-and-exchange so it can preserve concurrent updates to the accessed and dirty bits. An existing writable translation or a software copy in progress can still modify the frame.

<div class="background">

**x86: cached translations and kernel aliases.** A CPU's translation lookaside buffer (TLB) can remember a writable translation after the entry changes. A cross-CPU invalidation, or *shootdown*, removes that permission from use. Separately, the kernel's direct map gives a physical frame a kernel address. A software copy may already have checked the old permission and retained that kernel address. Invalidating the user translation leaves the kernel address usable.

</div>

*Proposed pseudocode for a batch of writable private pages. The child stays unpublished until all batches succeed.*

```text
share_batch(parent, child, range):
    reserve tables and bookkeeping or fail
    with exclusive access to the affected mappings:
        for each writable private page in range:
            retain a frame reference for the child
            write_protect(parent, page)
            install_read_only(child, page)
        mark the range as pending synchronization

    linux.invalidate_and_wait(parent.mm, range)
    vostd.wait_for_prior_software_copies()
    finish_pending_range(parent, child, range)
```

Conflicting edits wait until both the CPU invalidation and prior software copies have finished. Neither wait holds a node lock needed by a reader. Linux invalidates the **parent's** mm even if the carrier has selected another space.

On failure the child stays unpublished. Its mappings must be removed and any pending invalidations completed before references are released. The parent may remain read-only.

### Reusing a frame after `unmap`

There are two ways an unmap can release a table. Both need to work without allocating memory from an exhausted grant.

1. **Remove a whole subtree.** For an aligned 2 MiB range, acquire the parent entry that covers the range and exclude writers below it. OSTD's [`take_next()`](https://github.com/TongmingLAIC/kernelet/blob/6fafa99b51dbdeeb0a92440b055ef91d972f22cc/ostd/src/mm/page_table/cursor/mod.rs#L515-L524) can return a detached subtree as a `StrayPageTable` when the cursor controls that entry. A cursor locked only at the leaf level must first reacquire the range at the parent level and revalidate it.
2. **Remove the last leaf.** After an individual unmap, check the child count. If it reaches zero, reacquire the parent and child in lock order. Verify that the parent still points to that child and that the child is still empty before detaching it. Repeat for empty ancestors up to the user entry in the hardware page table root. This requires an explicit check even when the original range covered only one page.

*Proposed pseudocode for the complete 2 MiB range. The detached table retains the references to its data frames.*

```text
unmap_leaf_table(space, range):
    pending = space.reserve_preallocated_record(range)
    with exclusive_access_to_parent_and_subtree(space, range):
        detached = unlink_and_mark_detached(space, range)
        pending.retain(detached)

    linux.invalidate_and_wait(space.mm, range, freed_tables=true)
    vostd.wait_for_prior_table_walks_and_copies()
    pending.release_mapping_references_and_table()
```

The pending record blocks conflicting reuse while the waits run. Both waits run outside locks needed by readers. The whole subtree can share one invalidation request and one guest grace period. Releasing the individual mapping references still requires visiting the leaves. A data frame shared with another process remains live.

The trusted implementation owns the pending references even if a safe caller [forgets a cursor](../../introduction/threat-model.md#what-can-vostd-assume-about-a-caller). An ordinary leaf removal that leaves the table in place still requires invalidating the old translation and draining prior copies before its frame can be reused.

### Normal retirement and forced termination

On normal retirement, vOSTD blocks new users, drains outstanding accesses and clears the user entries in the hardware page table root. Linux invalidates the entire mm with `freed_tables` set. Once old translations and readers are gone, vOSTD can release the lower tables and data references.

On [forced termination](../stopping-a-kernelet.md#eviction), a vCPU can still publish a PUD without making a host call. The endovisor must stop all carriers and prevent reentry before taking over the user entries in the hardware page table root. It then detaches the trees, invalidates old translations and drains host accesses. It can reclaim the entire grant from its own records, including unpublished pages and detached tables awaiting reclamation.

**Both page table roots can outlive the user tree.** A Linux kernel thread can [keep a borrowed mm](https://docs.kernel.org/6.16/mm/active_mm.html) after the last user has gone. Linux keeps kernel mappings valid in both page table roots until the final mm reference is dropped. At that point `pgd_dtor()` removes the hardware page table root from `pgd_list` before Linux frees it alongside the software page table root.

</details>

## 7. Drawbacks and discussion

### Changes to Linux memory management invariants

For a delegated mm, Linux can no longer assume that `mm->pgd` identifies the page table root loaded into CR3 or that a missing software mapping means the CPU cannot access the page. Linux must [select the hardware page table root](#reusing-linuxs-address-space-switching-and-tlb-management) when loading or checking CR3. We must also check whether [services the carrier relies on](#52-can-a-carrier-run-correctly-when-linux-and-the-cpu-disagree-about-user-mappings) require both views to agree.

**Separate page table roots make page table ownership easier to verify than [NO VMA alone](#concurrent-readers-complicate-page-table-reclamation).** With a single page table root, we must show that every Linux walker that can reach a guest table tolerates concurrent updates and finishes before vOSTD reclaims the table. With separate page table roots, every walk from `mm->pgd` for a user address stops at the top level. Only [paths that bypass `mm->pgd`](#51-how-can-we-ensure-that-linux-does-not-modify-the-guests-user-page-tables-during-delegation) need individual review for concurrent access to guest tables.

### Memory cost of the extra page table root

Separating the two page table roots costs **4 KiB per delegated mm**, regardless of how much user memory the process maps.
