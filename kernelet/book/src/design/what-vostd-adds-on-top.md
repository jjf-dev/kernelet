# What vOSTD adds on top

A cursor can inspect a child process's mappings while its parent runs.
A kernel copy from the parent, on the other hand, must follow the parent's active translations.
The two operations use the same [Linux page tables](tenant-memory-on-linux-page-tables.md), but they reach the data in different ways.

## Reading the table

A cursor starts at the host physical address in the space's shared record.
On four-level x86-64, each table has 512 eight-byte entries.
The walk uses nine bits of the virtual address at each level, leaving the low twelve bits for the offset in a 4 KiB page.
vOSTD reaches each table through the direct map and reads its entries atomically.

*Unchanged from `vostd/src/mm/page_table.rs`: part of `leaf_table`.*

```rust
    let mut node = root;
    for level in (2..=NR_LEVELS).rev() {
        // SAFETY: The caller holds the range lock or exclusive teardown access.
        let slot = unsafe { entry(node, index(va, level)) };
        node = child(slot.load(Ordering::Acquire))?;
    }
    Some(node)
```

`child` follows a present user link to the next table. A missing link means the entire subtree is absent, so `find_next` can skip it.
At L1, `walk` reads one slot and `leaf_of` decodes the frame address and flags.
An entry with only stray accessed or dirty bits counts as empty, as it does in Linux.
A [protected mapping](#a-page-without-read-permission) still counts as occupied.

The [range lock](#the-range-lock) keeps the L1 table attached while a cursor follows the link.
The root alone cannot do that, because Linux can [reclaim an empty L1 table](tenant-memory-on-linux-page-tables.md#reclaiming-page-tables) while the space is live.

## Copying to and from the tenant

`VmSpace::reader` and `writer` check the user range and require the space to be active.
The task must keep it active while using either handle.
vOSTD executes the access at the tenant virtual address, so the processor checks the same mapping that the tenant uses.

<div class="background">

**x86: supervisor-mode access prevention (SMAP).** With SMAP enabled, a supervisor data access to a user page normally faults.
`STAC` sets the AC flag to allow the access and `CLAC` clears it. Interrupt entry saves the old flags so the interrupted instruction can resume with the same permissions.

</div>

vOSTD uses scalar instructions for single-byte fills and short whole-word copies when no word crosses a page boundary.
It records each faulting load and store in OSTD's exception table and counts a word only after its store completes.
Other copies and fills, atomic loads and compare-and-exchanges use OSTD's x86 routines.

A buffered write can copy one page at a time.
An `LFENCE` before every copy would restrict the processor's ability to overlap work across pages.
The [threat model](../introduction/threat-model.md#limits-of-the-model-and-the-prototype) excludes speculative side channels, so vOSTD omits this barrier even when the copy reads tenant memory.
The address range checks and SMAP permissions still apply.

Atomic loads and compare-and-exchanges retain an `LFENCE` before the direct call.
Copies and fills use a three-byte no-op in the same slot.
At each call site, `user_access!` reserves two three-byte SMAP slots around this instruction and the direct call.
It emits a signed offset from the corresponding record in `.klet_smap` to the first slot.
The distance stays constant across sandbox mappings.

At [image registration](the-endovisor-uapi.md#the-image-format-and-its-requirements), the endovisor selects the instructions using the active `CR4.SMAP` bit. With SMAP enabled it writes `STAC` and `CLAC`. Otherwise it writes a three-byte no-op into each slot.

As with Linux's x86 `ALTERNATIVE` mechanism, all instances share the resulting code. Individual accesses need no feature test or host service.

Linux passes the fault address and error code to the [carrier hook](carrier-hooks.md). For an eligible fault with enough stack space, the endovisor saves the interrupted instruction pointer and flags, clears AC and redirects the return to the [upcall stub](virtual-interrupts.md#the-upcall). The guest can receive a synchronous fault even while virtual interrupts are masked.

vOSTD builds a trap frame and calls OSTD's `handle_user_page_fault`. If the registered handler supplies the page, the stub restores the interrupted AC bit and retries the instruction. If the handler declines, OSTD looks up the instruction in its exception table and resumes at the recovery address with AC clear. A missing handler or an unresolved fault outside the table causes a guest panic.

The linker places OSTD's address pairs in each sandbox's relocated data. The endovisor keeps an immutable view of the same pairs from the image's relocation records. When there is too little room for a handler, it clears AC and resumes at the matching recovery address without consuming more guest stack space. The caller receives a copy error with the completed prefix.

For example, copy 256 bytes into a fully writable buffer from a source that starts 16 bytes before a missing page. This exceeds the 192-byte scalar limit. After copying 16 bytes, `rep movsb` faults with both pointers advanced and 240 bytes left in `RCX`. A retry continues at byte 16. On recovery the native routine returns 240, so the caller can report 16 bytes copied.

## Who holds the frame

Each occupied leaf owns one vOSTD reference to a frame in the grant.
The count lives in the frame's `MetaSlot` and is independent of Linux's reference to the backing page.
Asterinas relies on this distinction when its copy-on-write handler reuses a frame whose vOSTD count is one.

`CursorMut::map` consumes a `UFrame`. Once vOSTD has found an empty slot under the exclusive cursor, it publishes the entry and transfers the reference to it.

*Unchanged from `vostd/src/mm/page_table.rs`: part of `map`.*

```rust
    backend.mark_mapped();
    slot.store(value, Ordering::Release);
    let _ = frame.into_raw();
```

To answer `query`, the cursor converts the leaf's host physical address back to a sandbox address.
`meta::from_host` follows the [page descriptor's pointer back to the grant slot](the-kernelet-abi.md#the-grant-and-the-direct-map).
The cursor can borrow the resulting frame because its range lock prevents another cursor from removing the mapping during the borrow.

*Unchanged from `vostd/src/mm/vm_space.rs`: part of `Core::slot`.*

```rust
        let leaf = page_table::walk(self.space.root(), va)?;
        // SAFETY: The cursor's range lock keeps the leaf's grant frame alive.
        let paddr = unsafe { meta::from_host(leaf.host_paddr) };
        Some(VmQueriedItem::MappedRam {
            // SAFETY: The leaf owns a reference throughout the cursor borrow.
            frame: unsafe { FrameRef::borrow_paddr(paddr) },
            prop: PageProperty::new_user(leaf.flags, CachePolicy::Writeback),
        })
```

## Freeing a frame a copy may be reading

Clearing a leaf prevents a new page walk from finding its frame.
Another processor may still have the translation cached, and a kernel copy through the user address can use that translation too.
Reusing the frame at this point could let the copy write into its new owner's data.

`unmap_mapped` keeps the removed references in a fixed array on the task stack.
Each batch holds at most 64 host physical addresses and stays within one 2 MiB region.
The array uses 512 bytes even when unmapping a large range, and unmapping can make progress when no grant memory is free.

*Unchanged from `vostd/src/mm/vm_space.rs`: part of `unmap_mapped`.*

```rust
    let flush_fn = |start, end, frames: &[HostPaddr]| {
        backend.flush(&TlbFlushOpKind::Range(start..end));
        count_unmap(frames.len());
        // SAFETY: Each cleared leaf transferred one UFrame reference.
        // The synchronous flush has invalidated its old translation.
        unsafe { meta::release_mappings(frames) };
    };
```

After the synchronous flush, a later access must use the current mapping or fault.
vOSTD can now release the batch's frame references.
Linux's RCU delay for detached **table pages** serves a different purpose. It protects host software walkers that may still hold a pointer to a table.

## The range lock

vOSTD keeps a range lock of its own per space, because no Linux lock can stand in for a cursor's locks. On a machine, a cursor holds the page table's node locks for its whole life, and a full kernel proper such as Asterinas's relies on that in two places: its page-fault handler queries, allocates and maps under one cursor, so two threads faulting on one page never both map it; and its page cache commits a page and maps it atomically under one cursor while its eviction and truncation unmap through another. A Linux lock cannot stay held while the carrier is back in kernelet code, where a tenant-controlled kernel could hold it forever against Linux's own users of the address space.

The lock is sixteen 64-bit words in the space's shared record. Each 2 MiB region, the span of one last-level table, is guarded by word (region number mod 16), so sixteen words stand for every region: a striped lock. Each word holds a count of readers in its low bits (`READERS` is their mask) and three flags: `WRITER`, set by an exclusive holder; `WRITER_WAITING`, which holds new readers off while a writer waits; and `WAITERS`, which says that someone is asleep in `vm_wait` on this word.

A cursor takes every word its range touches, exclusively for a `cursor_mut` and shared for a `cursor`. It takes them in ascending order, a total order, so two cursors cannot deadlock. It releases them when it is dropped. Uncontended, taking a word is one compare-and-swap on the shared record and no crossing.

*Simplified from `vostd/src/mm/vm_space.rs`: `lock_word`, `unlock_word`.*

```rust
fn lock_word(&self, idx: usize, exclusive: bool) {
    let w = &self.backend().words()[idx];
    loop {
        let cur = w.load(Ordering::Acquire);
        let free = if exclusive { cur & (WRITER | READERS) == 0 } else { cur & (WRITER | WRITER_WAITING) == 0 };
        if free {
            let new = if exclusive { (cur | WRITER) & !WRITER_WAITING } else { cur + 1 };
            if w.compare_exchange(cur, new, Ordering::Acquire, Ordering::Relaxed).is_ok() { return; }
            continue;
        }
        // Contended: say so in the word, then sleep in the host until it changes. Nothing spins.
        let want = cur | WAITERS | if exclusive { WRITER_WAITING } else { 0 };
        if want != cur && w.compare_exchange(cur, want, Ordering::Relaxed, Ordering::Relaxed).is_err() { continue; }
        self.backend().wait(idx, want);                       // the vm_wait service
    }
}

fn unlock_word(&self, idx: usize, exclusive: bool) {
    let (old, last) = if exclusive { (w.fetch_and(!(WRITER | WAITERS), Ordering::Release), true) }
                      else { /* decrement the readers, clearing WAITERS with the last; last: was this the last reader? */ };
    if old & WAITERS != 0 && last { self.backend().wake(idx); }   // the vm_wake service
}
```

A contended cursor sleeps rather than spins, because the lock's holder may itself be asleep in Linux while allocating a page table. The waiter's whole virtual CPU sleeps with it, which costs no more than spinning on a machine's page-table lock would.

The slow path is a futex, Linux's "sleep only if this word still holds this value" primitive. It is rebuilt for carriers because Linux's futex keys on a user address in the caller's address space and this word lives in kernel memory. A waiter sets the `WAITERS` bit and calls `vm_wait(space, word, expected)`; the endovisor takes the space's wait-queue lock, reads the word, returns at once if it no longer equals `expected`, and otherwise puts the carrier to sleep, killably. A releasing cursor clears the bit with one atomic read-modify-write and, if it was set and no reader remains, calls `vm_wake`, which wakes every waiter under the same lock.

No wake-up can be lost, by the same argument as for [`vcpu_idle`](tasks-and-virtual-cpus.md#idling): one side marks, then checks; the other changes, then checks the mark; so one of the two always sees the other. Here the mark is the `WAITERS` bit, the check is the read under the lock, and the change is the single read-modify-write on release.

A cursor that waits behind a sleeping lock holder sleeps too, and takes the lock after the release without a single kernelet task switch: `make -C poc mem-conc` has one virtual CPU hold a cursor while `vm_alloc_page_tables` sleeps (a test hook makes it), and the other virtual CPU's cursor on the same region sleeps in `vm_wait` and takes the lock after the release.

## A page without read permission

Suppose a process makes a page inaccessible with `mprotect(PROT_NONE)` and later restores read access.
The page must fault on access in the meantime, but its contents and ownership must survive.
The processor's present bit answers whether it can translate the address. The cursor also needs to know whether the slot still owns a frame.

vOSTD uses Linux's x86 encoding for this case. It clears the present and user bits, sets the `PROTNONE` marker and inverts the PFN bits.
Restoring read access toggles the same bits again.

*Unchanged from `vostd/src/mm/page_table.rs`: part of `with_permissions`.*

```rust
    // Like Linux's flip_protnone_guard(), invert only the PFN on a
    // transition. The slot still owns its frame while access is disabled.
    if flags.contains(PageFlags::R) != (old & pte::PRESENT != 0) {
        new ^= abi::pte_pfn_mask() | pte::PRESENT | pte::USER | pte::PROTNONE;
    }
```

`leaf_of` undoes the inversion when decoding a protected leaf.
As a result, `query`, `find_next` and `unmap` all see the same frame throughout both permission changes.
When a dirty mapping loses write permission, vOSTD keeps the dirty state in a software bit. A read-only entry with the hardware dirty bit set would have a special meaning on x86 as a shadow stack.

## A space that is dropped at the wrong moment

Each virtual CPU holds an `Arc<VmSpace>` for its active space.
With virtual interrupts masked, `activate` switches the carrier before replacing that reference.
Dropping the old reference can therefore destroy the last `Arc` when sleeping is forbidden, but `vm_destroy` can sleep.

`VmSpace::new` preallocates a node for a per-kernelet retire list.
`Drop` moves the backend into the node and pushes it onto the list without allocating or calling a service.
A virtual CPU can drain the list at a sleeping service or `vcpu_idle` when virtual interrupts are enabled and it holds no preemption guard or spin lock.
Only one virtual CPU drains the list at a time.

A full unmap marks the space clear. A new insertion resets that flag before publishing the leaf.
If any mappings may remain, the drainer releases them with the same batched unmap before asking Linux to tear down the tables.

*Unchanged from `vostd/src/mm/vm_space.rs`: part of `destroy`.*

```rust
    fn destroy(mut node: Node) {
        let backend = node.backend.take().unwrap();
        if !backend.was_cleared() {
            unmap_mapped(&backend, 0..MAX_USERSPACE_VADDR);
        }
        backend.destroy();
    }
```

## The rule about sleeping

Linux may put a carrier to sleep in a memory service while the caller holds a guest spin lock or preemption guard.
For example, a TCP copy can fault on a cold user page while holding a socket lock.
The guest fault handler may need Linux to allocate an L1 table before vOSTD can install the page.

A guest guard leaves Linux's preemption state unchanged, so Linux can sleep in the service under its usual rules. Throughout a host sleep the guest keeps its guards and resumes the same task on the same virtual CPU. Other virtual CPUs can wait longer for a lock, and pending virtual interrupts can be delayed while the carrier sleeps. The guest scheduler's atomic-mode checks still apply to attempts to block or switch guest tasks.

Sleeping memory services require virtual interrupts to be enabled. This condition also applies when the caller chose a spin lock that masks interrupts. The guest enters idle or user mode only after releasing its spin locks. Deferred address-space destruction waits until the caller has released its guards and enabled interrupts.

`make -C poc mem-func` checks a map under a preemption guard. `make -C poc mem-r2` requests a real host sleep during a map under a guest spin lock, checks that the mapping succeeded and that the guest did not switch tasks, and checks the host log for atomic-sleep warnings.

<div class="recap">

**Recap.** The cursor's range lock stabilizes the page-table walk. A kernel copy uses the active user address, so the same synchronous flush protects both kernel and user accesses before a frame is released. A protected leaf keeps its reference, and a retired space keeps its backend until the host can safely sleep.

</div>
