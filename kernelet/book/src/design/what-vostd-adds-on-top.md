# What vOSTD adds on top

The [delegated mm](tenant-memory-on-linux-page-tables.md) gives vOSTD exclusive software access to the user entries. It still has to coordinate its own cursors, lockless copies and the processor's page walks.

## Reading the table

Each occupied user PML4 slot owns one three-level OSTD page table. An OSTD cursor uses the low 39 bits of the address within that table. The outer `VmSpace` cursor retains the full address for range checks, sparse searches and TLB invalidation. It can cross a 512 GiB boundary without exposing the shared top-level page to the kernel proper.

The same OSTD sources implement the node locks, child counts, cursor operations and x86 entry encoding in both builds. The guest configuration translates the grant address of a table or frame into the host physical address that the processor needs. A lookup checks the reciprocal link from the Linux page descriptor back to the grant metadata before reconstructing a frame handle.

Two publishers can race to install the first PUD. Each initializes a zeroed table, then tries to replace the empty PML4 entry atomically. The winner transfers a reference into the entry. The loser drops its candidate and uses the published table. Both hold the shared side of the space's table lock, which keeps a concurrent unmap from detaching their path.

A user copy uses a shorter walk. It reads each entry atomically under a [copy read guard](#freeing-a-frame-a-copy-may-be-reading). Every upper user entry permits user access, so the leaf determines permissions. A software-valid leaf without read permission cannot supply an address for the copy.

## Copying to and from the tenant

<div class="background">

**Linux: copying from user memory.** Linux's `copy_from_user` rests on two mechanisms. The processor feature SMAP, supervisor-mode access prevention, faults any kernel-mode access to a user page unless the kernel has opened a window for it with `stac`, which it closes again with `clac`. And the copying instruction is listed in the *exception table*, the list of instructions allowed to fault and where to resume, so that a fault inside it resumes at a fixup that returns an error; Linux keeps a table for its own code and for each module's.

</div>

The carrier may still be running with process A's hardware page table after the guest selects process B. A direct load could silently return A's data. A kernel-mode fault would also bypass the guest's user fault callback. vOSTD therefore walks the intended space explicitly for each page of a copy.

To copy from a tenant address, vOSTD walks the page table, adds the direct-map base to the leaf's `HostPaddr`, then adds the offset within the page. This gives a kernel address for the copy. The copy can use this alias without looking up the frame's sandbox address.

If the walk finds a missing page or insufficient permissions, vOSTD leaves the read section before calling the kernel proper's registered fault handler.
For the active address space, Asterinas can fault in a page or make a private copy for writing.
If the handler succeeds, vOSTD retries the same address.
If the address space is inactive, the handler is absent, or the handler rejects the access, the caller receives a page-fault error and the number of bytes copied before the failure.

*Simplified from `vostd/src/mm/io.rs`: `copy_regions`, `copy_opaque`.*

```rust
fn copy_regions(dst: &mut Region, src: &mut Region) -> Result<usize, (Error, usize)> {
    let total = dst.remain().min(src.remain());
    let mut copied = 0;
    while copied < total {
        let step = rcu::read(|| {
            let (dptr, dlen) = dst.resolve(Access::Write)?;
            let (sptr, slen) = src.resolve(Access::Read)?;
            let n = dlen.min(slen).min(total - copied);
            unsafe { copy_opaque(dptr, sptr, n) };
            Ok(n)
        });
        let n = match step {
            Ok(n) => n,
            Err(fault) if fault.handle() => continue,
            Err(_) => return Err((Error::PageFault, copied)),
        };
        dst.advance(n);
        src.advance(n);
        copied += n;
    }
    Ok(copied)
}

unsafe fn copy_opaque(dst: *mut u8, src: *const u8, n: usize) {
    asm!("rep movsb", inout("rcx") n => _, inout("rdi") dst => _, inout("rsi") src => _);
}
```

The copy is one `rep movsb` in assembly rather than a Rust copy, so that the compiler cannot assume tenant memory holds still. Tenant memory may change under the copy, since another virtual CPU's thread may be writing it; a plain copy of memory that changes is a data race in Rust's terms, and the optimizer is then free to assume the source did not change. It could, for instance, compile "copy a length out, check it, use it" into a check of the copy and a *re-read of the source* for the use, and a tenant that changed the length in between would have passed the check with a value it never had. An assembly copy is opaque to the compiler, so the code after the copy can read only the destination, never the source again.

## Who holds the frame

Each mapped leaf owns one `UFrame` reference. A cursor can borrow it while the range reservation holds. On removal, vOSTD keeps the reference until both hardware access and guest copies through the old mapping have ended.

For an aligned 2 MiB unmap the native cursor can detach an entire L1 table with one parent entry update. The table still owns the references to its 512 possible leaves. A partial unmap instead retains up to 64 individual leaves per batch. Removing the last child also unlinks empty ancestors, up to the corresponding PML4 entry.

```text
with the affected range reserved:
    with exclusive access to the space's table structure:
        take the next fragment and unlink empty ancestors
    invalidate the owning mm, including cached walks if a table was removed
    wait for guest copies that could have observed the old entries
    release the detached tables and mapping references
```

The exclusive lock drains native cursor walks before detachment. The waits run outside it. A whole L1 table shares one TLB invalidation and one guest grace period. Dropping the table still visits its leaves. A frame shared with a child process stays live through the child's reference.

`make -C poc mem-func` exhausts the grant and removes 512 leaves first as a whole table and then in a separate run one page at a time. Both runs recover the lower tables before destroying the space. The per-page run also checks that all three tables remain allocated until the last leaf is gone.

For an entire address space, vOSTD detaches the occupied user PML4 entries into a fixed array. Each entry keeps its subtree alive. The full range reservation makes the space's mapping count stable, so the caller gets the exact number of removed leaves without building a list of frame addresses. One full invalidation and one guest grace period cover the whole array. The host never needs to collect guest frames during Linux unmap.

## Batching fault-around and fork

Asterinas uses `query_mapped` to find holes in a fault-around window and `map_batch` to fill selected slots. The exclusive range reservation keeps the occupancy snapshot valid. vOSTD walks to each L1 table once per query window and installs consecutive entries through one native cursor per table.

At fork, Asterinas can let the child fault in eligible mappings later. For ranges that require copying, vOSTD collects up to 32 leaves at a time, removes write permission in the parent and installs read-only references in the child. The two spaces never hold each other's node locks. The parent dispatches its accumulated flush and waits for prior copies before the child runs.

When a private write needs a new frame, `replace_page` swaps the leaf with one atomic store. vOSTD invalidates the old translation and waits for readers before releasing the old reference. Other mappings of that frame remain valid.

## Freeing a frame a copy may be reading

`unmap` waits for every copy in progress before it frees a frame. A copy takes no cursor, since that would serialize every copy against every cursor, so it may still be reading the frame whose entry the `unmap` just cleared. The wait is a minimal RCU (*read-copy-update*: readers take no lock, and a writer waits until every reader in progress has finished before it frees anything): the `rcu::read` around each page of a copy, and the `rcu::synchronize()` in `unmap` before the frames are freed, which waits a *grace period*, until every reader in progress has finished.

Each virtual CPU publishes an odd sequence number while it copies a page with local virtual interrupts masked.
After clearing an entry or restricting its permissions, the writer calls `synchronize` outside a read section.
It scans every virtual CPU, including its own.
If it finds an odd sequence number, it waits for the number to change before moving on.
Scanning every slot also covers a caller that migrates during the scan.

The wait is short, one page's walk and copy, unless Linux has descheduled the reader's carrier; then the waiter spins, telling the host through `vcpu_on_spin`, until that carrier runs again.

The grace period holds in the test: `make -C poc mem-conc` runs copies without pause on one virtual CPU against map-and-unmap cycles on the other and finds no torn page, that is, no copy still reading a frame when the test rewrote it after its `unmap` returned (the rewrite stands in for reuse). A second phase frees the frames for real while copies write into the space, reallocates them, and finds none overwritten; in this run no grace period of that phase found a copy to wait for.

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

A cursor can hold its reservation across a sleeping host service. A contending cursor waits through `vm_wait` instead of spinning until the holder runs again.

The slow path is a futex, Linux's "sleep only if this word still holds this value" primitive. It is rebuilt for carriers because Linux's futex keys on a user address in the caller's address space and this word lives in kernel memory. A waiter sets the `WAITERS` bit and calls `vm_wait(space, word, expected)`; the endovisor takes the space's wait-queue lock, reads the word, returns at once if it no longer equals `expected`, and otherwise puts the carrier to sleep, killably. A releasing cursor clears the bit with one atomic read-modify-write and, if it was set and no reader remains, calls `vm_wake`, which wakes every waiter under the same lock.

No wake-up can be lost, by the same argument as for [`vcpu_idle`](tasks-and-virtual-cpus.md#idling): one side marks, then checks; the other changes, then checks the mark; so one of the two always sees the other. Here the mark is the `WAITERS` bit, the check is the read under the lock, and the change is the single read-modify-write on release.

In `make -C poc mem-conc`, the `test_map_delay` hook suspends the holder before publication. The other virtual CPU sleeps in `vm_wait` and takes the lock after release. The test also races publication and removal of two L1 tables under the same PML4 entry.

## A page without read permission

The x86 OSTD encoding uses bit 7 of a 4 KiB leaf to distinguish a mapped page from an empty slot. The hardware present bit grants read access. Clearing that bit for `PROT_NONE` leaves the frame address, software validity and parent child count intact. Restoring read permission updates the same leaf. A software copy checks read permission before using the physical address.

<div class="background">

**x86: page attribute table.** Bit 7 also selects a cache attribute. For ordinary write-back memory the endovisor checks that indices 0 and 4 both select write-back before accepting this layout. Linux retains control of the processor's cache settings.

</div>

## A space that is dropped at the wrong moment

Each vCPU owns one `Arc<VmSpace>` for its active space. With local virtual interrupts masked, `activate` records the new space in the endovisor before replacing that reference. A task switch or a virtual interrupt can therefore drop the last reference with interrupts off, where `Drop` cannot sleep. Yet `vm_destroy` sleeps.

A guest preemption guard alone lets an interrupt change that selection. To check whether a user-copy fault belongs to the active space, vOSTD briefly masks local virtual interrupts while reading the space id and its page-table root. The check borrows no pointer from the vCPU's `Arc` and ends before the fault handler runs.

A helper task to do the work later is not available. A task spawned before the kernel proper calls `inject_scheduler` would make OSTD install its default scheduler, and the injection would then fail. A task spawned afterwards is never run by a kernel proper like Asterinas's, whose scheduler enqueues only its own threads; a kernel proper that did accept it would still schedule it by its own policy, at no moment vOSTD can choose, so a busy higher-priority task could hold the frames and the Linux address space indefinitely.

At creation, each space reserves a node for the retire list. Its destructor moves the backend into that node and pushes it onto the list without sleeping or allocating.

The wrappers for sleeping memory services and `vcpu_idle` check the list. A virtual CPU can drain it when virtual interrupts are enabled and it holds no preemption guard or spin lock. Only one virtual CPU drains the list at a time. A sandbox that never reaches such a point keeps its retired spaces, bounded by its address-space pool.

The drain removes every mapped leaf, including inaccessible ones. If the tree was empty, it still waits for prior readers before calling `vm_destroy`. The host then [revokes the user entries](tenant-memory-on-linux-page-tables.md#releasing-the-space) and releases its reference.

## The rule about sleeping

A guest fault handler can update a leaf locally. Creating or destroying an address space and waiting for a contended range can still put the carrier to sleep in Linux.

A guest guard leaves Linux's preemption state unchanged, so Linux can sleep in the service under its usual rules. Throughout a host sleep the guest keeps its guards and resumes the same task on the same virtual CPU. Other virtual CPUs can wait longer for a lock, and pending virtual interrupts can be delayed while the carrier sleeps. The guest scheduler's atomic-mode checks still apply to attempts to block or switch guest tasks.

Sleeping memory services require virtual interrupts to be enabled. This condition also applies when the caller chose a spin lock that masks interrupts. The guest enters idle or user mode only after releasing its spin locks. Deferred address-space destruction waits until the caller has released its guards and enabled interrupts.

`make -C poc mem-func` checks a map under a preemption guard. `make -C poc mem-r2` requests a real host sleep during a map under a guest spin lock, checks that the mapping succeeded and that the guest did not switch tasks, and checks the host log for atomic-sleep warnings.

<div class="recap">

**Recap.** Native OSTD nodes and cursors own the user mappings. Range reservations serialize conflicting operations, and a short table lock protects changes to the tree. Removed frames become reusable only after Linux has invalidated stale translations and guest copies have finished.

</div>
