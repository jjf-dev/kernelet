// SPDX-License-Identifier: MPL-2.0

//! Virtual memory space management.
//!
//! Each space owns the user half of a delegated hardware page table.
//! The guest uses the following mechanisms to manage its mappings.
//!
//! - striped range locks that remain held across host calls. Native cursors
//!   take shorter node locks inside these ranges.
//! - OSTD leaf entries that retain their frame even without read permission.
//!   Unmapping releases frames and detached tables after TLB invalidation
//!   and a guest copy grace period.
//! - the **retire list** of dropped spaces, drained where sleeping is
//!   allowed, because the last reference can go inside the post-schedule
//!   handler with interrupts off.

use alloc::{boxed::Box, sync::Arc};
use core::{
    cell::Cell,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
};

use super::{
    CachePolicy, HostPaddr, MAX_USERSPACE_VADDR, PAGE_SIZE, PageFlags, PageProperty, UFrame, Vaddr,
    backend::Backend,
    frame::{FrameRef, untyped::AnyUFrameMeta},
    io::{Fallible, VmReader, VmWriter},
    is_in_user_space,
    tlb::{FlushTarget, TlbFlusher},
};
use crate::{
    Error, abi,
    irq::DisabledLocalIrqGuard,
    prelude::Result,
    task::{DisabledPreemptGuard, atomic_mode::AsAtomicModeGuard, disable_preempt},
};

// ---------------------------------------------------------------------------
// The test hook and the counters (read through `crate::klet`)
// ---------------------------------------------------------------------------

/// Delay a publication while the cursor holds the range lock.
pub(crate) static MAP_TEST_SLEEP: AtomicBool = AtomicBool::new(false);

pub(crate) static MAPS: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAPS: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static PROTECTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOCK_CAS_RETRIES: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOCK_WAITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static RETIRED: AtomicU64 = AtomicU64::new(0);
pub(crate) static DRAINED: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// The range lock
// ---------------------------------------------------------------------------

const WRITER: u64 = 1 << 63;
const WAITERS: u64 = 1 << 62;
/// New readers defer to a waiting writer, so that a writer cannot starve.
const WRITER_WAITING: u64 = 1 << 61;
const READERS: u64 = WRITER_WAITING - 1;
const STRIPE_SHIFT: usize = 21; // 2 MiB
const NR_WORDS: usize = abi::SPACE_LOCK_WORDS;

/// The distinct words a range covers, as a bit mask. A 2 MiB region maps to a
/// word by its index modulo the array, so regions alias; the words are taken
/// in ascending *word* order, which is a total order, where ascending address
/// order with aliasing is not.
fn stripe_mask(range: &Range<Vaddr>) -> u32 {
    let first = range.start >> STRIPE_SHIFT;
    let last = (range.end - 1) >> STRIPE_SHIFT;
    if last - first + 1 >= NR_WORDS {
        return (1u32 << NR_WORDS) - 1;
    }
    let mut mask = 0u32;
    for r in first..=last {
        mask |= 1 << (r % NR_WORDS);
    }
    mask
}

impl VmSpace {
    fn lock_word(&self, idx: usize, exclusive: bool) {
        let w = &self.backend().words()[idx];
        loop {
            let cur = w.load(Ordering::Acquire);
            let free = if exclusive {
                cur & (WRITER | READERS) == 0
            } else {
                cur & (WRITER | WRITER_WAITING) == 0
            };
            if free {
                let new = if exclusive {
                    (cur | WRITER) & !WRITER_WAITING
                } else {
                    cur + 1
                };
                if w.compare_exchange(cur, new, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
                LOCK_CAS_RETRIES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // Contended: say so in the word, then sleep in the host until it
            // changes. Nothing spins.
            let want = cur | WAITERS | if exclusive { WRITER_WAITING } else { 0 };
            if want != cur
                && w.compare_exchange(cur, want, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
            {
                LOCK_CAS_RETRIES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            LOCK_WAITS.fetch_add(1, Ordering::Relaxed);
            self.backend().wait(idx, want);
        }
    }

    /// One atomic read-modify-write that releases and clears the waiters bit,
    /// returning the old value; a wake-up only if the bit was set.
    fn unlock_word(&self, idx: usize, exclusive: bool) {
        let w = &self.backend().words()[idx];
        let woke = if exclusive {
            w.fetch_and(!(WRITER | WAITERS), Ordering::Release) & WAITERS != 0
        } else {
            let mut old = w.load(Ordering::Relaxed);
            loop {
                let dec = old - 1;
                let new = if dec & READERS == 0 {
                    dec & !WAITERS
                } else {
                    dec
                };
                match w.compare_exchange_weak(old, new, Ordering::Release, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(cur) => old = cur,
                }
            }
            old & WAITERS != 0 && (old - 1) & READERS == 0
        };
        if woke {
            self.backend().wake(idx);
        }
    }

    fn lock_range(&self, range: &Range<Vaddr>, exclusive: bool) -> u32 {
        let mask = stripe_mask(range);
        for i in 0..NR_WORDS {
            if mask & (1 << i) != 0 {
                self.lock_word(i, exclusive);
            }
        }
        mask
    }

    fn unlock_range(&self, mask: u32, exclusive: bool) {
        for i in (0..NR_WORDS).rev() {
            if mask & (1 << i) != 0 {
                self.unlock_word(i, exclusive);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// VmSpace
// ---------------------------------------------------------------------------

/// A virtual address space for user-mode tasks.
pub struct VmSpace {
    backend: Option<Backend>,
    /// Allocated here, in task context, so that `Drop` allocates nothing.
    retire: Option<Box<retire::Node>>,
}

impl core::fmt::Debug for VmSpace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VmSpace")
            .field("backend", &self.backend)
            .finish()
    }
}

impl FlushTarget for VmSpace {
    fn flush(&self, va: Vaddr, len: usize) {
        self.backend().flush(va, len);
    }
}

impl VmSpace {
    /// Creates a delegated address space with an empty hardware user tree.
    pub fn new() -> Self {
        Self {
            backend: Some(Backend::new()),
            retire: Some(Box::new(retire::Node::empty())),
        }
    }

    #[inline(always)]
    fn backend(&self) -> &Backend {
        self.backend.as_ref().unwrap()
    }

    #[inline]
    fn root(&self) -> HostPaddr {
        self.backend().root()
    }

    /// Gets an immutable cursor in the virtual address range. Takes the range
    /// lock shared for its lifetime; may sleep in the host if contended.
    pub fn cursor<'a, G: AsAtomicModeGuard>(
        &'a self,
        _guard: &'a G,
        va: &Range<Vaddr>,
    ) -> Result<Cursor<'a>> {
        check_range(va)?;
        let mask = self.lock_range(va, false);
        Ok(Cursor {
            core: Core {
                space: self,
                va: va.start,
                range: va.clone(),
                mask,
                exclusive: false,
            },
        })
    }

    /// Gets a mutable cursor in the virtual address range. Takes the range
    /// lock exclusively for its lifetime; may sleep in the host if contended.
    pub fn cursor_mut<'a, G: AsAtomicModeGuard>(
        &'a self,
        _guard: &'a G,
        va: &Range<Vaddr>,
    ) -> Result<CursorMut<'a>> {
        check_range(va)?;
        let mask = self.lock_range(va, true);
        Ok(CursorMut {
            core: Core {
                space: self,
                va: va.start,
                range: va.clone(),
                mask,
                exclusive: true,
            },
            flusher: TlbFlusher::new(self, disable_preempt()),
        })
    }

    /// Activates the space on this virtual CPU. The IRQ guard excludes
    /// another activation until the host record and the owner agree.
    pub fn activate(self: &Arc<Self>, guard: &DisabledLocalIrqGuard) {
        if self.backend().is_active() {
            return;
        }
        // Keep the old space alive until vm_activate publishes the new id.
        // The caller's Arc keeps the new one alive across the service.
        self.backend().activate();
        ACTIVE_SPACE_OWNER
            .get_with(guard)
            .set(Some(Arc::clone(self)));
    }

    fn check_active(&self, vaddr: Vaddr, len: usize) -> Result<()> {
        if !self.backend().is_active() || !is_in_user_space(vaddr, len) {
            return Err(Error::AccessDenied);
        }
        Ok(())
    }

    /// Creates a reader to read data from the user space of the current task.
    #[inline]
    pub fn reader(&self, vaddr: Vaddr, len: usize) -> Result<VmReader<'_, Fallible>> {
        self.check_active(vaddr, len)?;
        // SAFETY: The range was checked above. The reader borrows this
        // space, which keeps the root alive even across a context switch.
        Ok(unsafe { VmReader::<Fallible>::from_space(self.root(), vaddr, len) })
    }

    /// Creates a writer to write data into the user space.
    #[inline]
    pub fn writer(&self, vaddr: Vaddr, len: usize) -> Result<VmWriter<'_, Fallible>> {
        self.check_active(vaddr, len)?;
        // SAFETY: The checked range and the borrow of this space cover the writer.
        Ok(unsafe { VmWriter::<Fallible>::from_space(self.root(), vaddr, len) })
    }

    /// Creates a reader/writer pair over the same range.
    #[inline]
    pub fn reader_writer(
        &self,
        vaddr: Vaddr,
        len: usize,
    ) -> Result<(VmReader<'_, Fallible>, VmWriter<'_, Fallible>)> {
        self.check_active(vaddr, len)?;
        // SAFETY: Both handles borrow this space and use the checked range.
        Ok(unsafe {
            (
                VmReader::<Fallible>::from_space(self.root(), vaddr, len),
                VmWriter::<Fallible>::from_space(self.root(), vaddr, len),
            )
        })
    }
}

impl Default for VmSpace {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VmSpace {
    /// Must neither sleep nor cross: it may run inside the post-schedule
    /// handler with interrupts off. It only pushes the space onto the retire
    /// list, lock-free and without allocating.
    fn drop(&mut self) {
        if let (Some(backend), Some(mut node)) = (self.backend.take(), self.retire.take()) {
            node.backend = Some(backend);
            retire::push(node);
        }
    }
}

crate::cpu_local! {
    /// Owns the active space. Readers use the vCPU record for its identity.
    static ACTIVE_SPACE_OWNER: Cell<Option<Arc<VmSpace>>> = Cell::new(None);
}

fn check_range(va: &Range<Vaddr>) -> Result<()> {
    if !va.start.is_multiple_of(PAGE_SIZE)
        || !va.end.is_multiple_of(PAGE_SIZE)
        || va.start >= va.end
    {
        return Err(Error::InvalidArgs);
    }
    if !is_in_user_space(va.start, va.end - va.start) {
        return Err(Error::AccessDenied);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// What both cursors share
// ---------------------------------------------------------------------------

struct Core<'a> {
    space: &'a VmSpace,
    va: Vaddr,
    range: Range<Vaddr>,
    mask: u32,
    exclusive: bool,
}

impl Core<'_> {
    fn end_for(&self, len: usize) -> Vaddr {
        assert!(len.is_multiple_of(PAGE_SIZE), "unaligned cursor length");
        assert!(
            len <= self.range.end - self.va,
            "length exceeds cursor range"
        );
        self.va + len
    }

    fn slot(&self, va: Vaddr) -> Option<VmQueriedItem<'_>> {
        debug_assert!(self.range.contains(&va));
        let (paddr, prop) = self.space.backend().lookup(va)?;
        Some(VmQueriedItem::MappedRam {
            // SAFETY: Even an inaccessible leaf owns a UFrame reference. The
            // range lock keeps it there while the cursor is borrowed.
            frame: unsafe { FrameRef::borrow_paddr(paddr) },
            prop,
        })
    }

    fn next_mapped(&self, va: Vaddr, end: Vaddr) -> Option<Vaddr> {
        self.space.backend().next_mapped(va, end).map(|(va, _)| va)
    }

    fn query(&mut self) -> Result<(Range<Vaddr>, Option<VmQueriedItem<'_>>)> {
        let va = self.va;
        if va >= self.range.end {
            return Err(Error::InvalidArgs);
        }
        Ok((va..va + PAGE_SIZE, self.slot(va)))
    }

    fn find_next(&mut self, len: usize) -> Option<Vaddr> {
        let end = self.end_for(len);
        match self.next_mapped(self.va, end) {
            Some(v) => {
                self.va = v;
                Some(v)
            }
            None => {
                self.va = end;
                None
            }
        }
    }

    fn jump(&mut self, va: Vaddr) -> Result<()> {
        assert!(va.is_multiple_of(PAGE_SIZE), "jump to an unaligned address");
        if !self.range.contains(&va) {
            return Err(Error::InvalidArgs);
        }
        self.va = va;
        Ok(())
    }
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        self.space.unlock_range(self.mask, self.exclusive);
    }
}

// ---------------------------------------------------------------------------
// Cursor
// ---------------------------------------------------------------------------

/// The cursor for querying over the VM space without modifying it. Holds the
/// range lock shared: a relaxation of the tree, whose read cursors lock
/// exclusively too, and a safe one, because a `Cursor` changes nothing.
pub struct Cursor<'a> {
    core: Core<'a>,
}

impl Cursor<'_> {
    /// Queries the mapping at the current virtual address.
    pub fn query(&mut self) -> Result<(Range<Vaddr>, Option<VmQueriedItem<'_>>)> {
        self.core.query()
    }

    /// Moves the cursor forward to the next mapped virtual address within
    /// `len` bytes, or past them.
    pub fn find_next(&mut self, len: usize) -> Option<Vaddr> {
        self.core.find_next(len)
    }

    /// Jumps to the virtual address.
    pub fn jump(&mut self, va: Vaddr) -> Result<()> {
        self.core.jump(va)
    }

    /// The virtual address of the current slot.
    pub fn virt_addr(&self) -> Vaddr {
        self.core.va
    }
}

// ---------------------------------------------------------------------------
// CursorMut
// ---------------------------------------------------------------------------

/// The cursor for modifying the mappings in VM space. Holds the range lock
/// exclusively.
pub struct CursorMut<'a> {
    // Dropped in this order: pending flushes are dispatched before the range
    // lock (in `core`) is released.
    flusher: TlbFlusher<'a, DisabledPreemptGuard>,
    core: Core<'a>,
}

impl<'a> CursorMut<'a> {
    /// Queries the mapping at the current virtual address.
    pub fn query(&mut self) -> Result<(Range<Vaddr>, Option<VmQueriedItem<'_>>)> {
        self.core.query()
    }

    /// Moves the cursor forward to the next mapped virtual address.
    pub fn find_next(&mut self, len: usize) -> Option<Vaddr> {
        self.core.find_next(len)
    }

    /// Jumps to the virtual address.
    pub fn jump(&mut self, va: Vaddr) -> Result<()> {
        self.core.jump(va)
    }

    /// The virtual address of the current slot.
    pub fn virt_addr(&self) -> Vaddr {
        self.core.va
    }

    /// The dedicated TLB flusher for this cursor.
    pub fn flusher(&mut self) -> &mut TlbFlusher<'a, DisabledPreemptGuard> {
        &mut self.flusher
    }

    /// Copies one matching range and advances both cursors. The parent
    /// must be flushed before the child can run.
    pub fn try_copy_cow_from(&mut self, src: &mut CursorMut<'_>, len: usize) -> Option<usize> {
        assert_eq!(src.core.va, self.core.va);
        let end = src.core.end_for(len);
        let mut ranges = [(src.core.va..end, 0)];
        self.try_copy_cow_ranges_from(src, &mut ranges);
        src.core.va = end;
        self.core.va = end;
        Some(ranges[0].1)
    }

    /// Write-protects sorted, disjoint ranges and clones their leaves into
    /// empty slots. Both cursors stay in place. All native leaf states can
    /// be copied, including PROT_NONE. The caller batches the parent flush.
    pub fn try_copy_cow_ranges_from(
        &mut self,
        src: &mut CursorMut<'_>,
        ranges: &mut [(Range<Vaddr>, usize)],
    ) -> bool {
        assert!(!core::ptr::eq(src.core.space, self.core.space));
        let mut prev = src.core.range.start.max(self.core.range.start);
        let limit = src.core.range.end.min(self.core.range.end);
        for (range, _) in ranges.iter() {
            assert!(prev <= range.start && range.start <= range.end && range.end <= limit);
            assert!(range.start.is_multiple_of(PAGE_SIZE) && range.end.is_multiple_of(PAGE_SIZE));
            assert!(self.core.next_mapped(range.start, range.end).is_none());
            prev = range.end;
        }
        let mut total_copied = 0;
        let mut total_protected = 0;
        for (range, count) in ranges {
            let (copied, protected) = self
                .core
                .space
                .backend()
                .copy_cow(src.core.space.backend(), range.clone());
            *count = copied;
            total_copied += copied;
            total_protected += protected;
        }
        MAPS.fetch_add(total_copied as u64, Ordering::Relaxed);
        PROTECTS.fetch_add(total_protected as u64, Ordering::Relaxed);
        true
    }

    /// Reports occupancy, including inaccessible leaves, without advancing.
    pub fn query_mapped(&self, mapped: &mut [bool]) {
        let start = self.core.va;
        assert!(mapped.len() <= (self.core.range.end - start) / PAGE_SIZE);
        self.core.space.backend().query_mapped(start, mapped);
    }

    /// Installs each supplied frame, skipping holes and advancing by the
    /// entire slice. The exclusive range reservation covers publication.
    #[must_use]
    pub fn map_batch(&mut self, frames: &mut [Option<UFrame>], prop: PageProperty) -> usize {
        let start = self.core.va;
        assert!(frames.len() <= (self.core.range.end - start) / PAGE_SIZE);
        if MAP_TEST_SLEEP.load(Ordering::Relaxed) {
            self.core.space.backend().test_map_delay();
        }
        let installed = self.core.space.backend().install(start, frames.len(), |i| {
            frames[i].take().map(|frame| (frame, prop))
        });
        self.core.va += frames.len() * PAGE_SIZE;
        MAPS.fetch_add(installed as u64, Ordering::Relaxed);
        installed
    }

    /// Replaces an existing leaf and drains readers of the old mapping.
    pub fn replace_page(&mut self, frame: UFrame, prop: PageProperty) {
        let end = self.core.end_for(PAGE_SIZE);
        self.core.space.backend().replace(self.core.va, frame, prop);
        self.flusher.dispatch_tlb_flush();
        self.core.va = end;
    }

    /// Maps a frame into the current slot and moves to the next one.
    ///
    /// # Panics
    ///
    /// Panics if the slot is occupied or the grant cannot supply a table.
    pub fn map(&mut self, frame: UFrame, prop: PageProperty) {
        assert_eq!(self.map_batch(&mut [Some(frame)], prop), 1);
    }

    /// Clears the mappings in the next `len` bytes and returns how many there
    /// were. Flushes before it returns, as the tree's does; the frames are
    /// released after the flush and a grace period.
    pub fn unmap(&mut self, len: usize) -> usize {
        let start = self.core.va;
        let end = self.core.end_for(len);
        let space = self.core.space;

        let n = unmap_range(space.backend(), start..end);
        // Also dispatch any permission changes queued before the unmap.
        self.flusher.dispatch_tlb_flush();
        self.core.va = end;
        n
    }

    /// Applies `op` to the next mapped slot in the next `len` bytes, and only
    /// that one, which `fork` relies on. Returns the slot's range, or `None`
    /// if there is none (the cursor then stops at the end). Does not flush.
    pub fn protect_next(
        &mut self,
        len: usize,
        mut op: impl FnMut(&mut PageFlags, &mut CachePolicy),
    ) -> Option<Range<Vaddr>> {
        let end = self.core.end_for(len);
        let space = self.core.space;
        let Some((va, old)) = space.backend().next_mapped(self.core.va, end) else {
            self.core.va = end;
            return None;
        };
        let mut new = old;
        op(&mut new.flags, &mut new.cache);
        assert_eq!(new.cache, CachePolicy::Writeback);
        if new != old {
            space.backend().protect(va, old.flags, new.flags);
            PROTECTS.fetch_add(1, Ordering::Relaxed);
        }
        self.core.va = va + PAGE_SIZE;
        Some(va..va + PAGE_SIZE)
    }
}

/// Removes all mapped leaves while the caller holds the exclusive range lock
/// or owns the entire retired space.
fn unmap_range(backend: &Backend, range: Range<Vaddr>) -> usize {
    if range == (0..MAX_USERSPACE_VADDR) {
        let count = backend.clear_user();
        if count != 0 {
            UNMAPS.fetch_add(1, Ordering::Relaxed);
            UNMAPPED.fetch_add(count as u64, Ordering::Relaxed);
        }
        return count;
    }
    let mut total = 0;
    let mut start = range.start;
    while start < range.end {
        let (count, end) = backend.remove_batch(start, range.end);
        if count == 0 {
            break;
        }
        UNMAPS.fetch_add(1, Ordering::Relaxed);
        UNMAPPED.fetch_add(count as u64, Ordering::Relaxed);
        total += count;
        start = end;
    }
    total
}

/// The result of a query over the VM space.
pub enum VmQueriedItem<'a> {
    /// The slot is mapped to a frame of RAM.
    MappedRam {
        /// The mapped frame, borrowed for the cursor's lifetime.
        frame: FrameRef<'a, dyn AnyUFrameMeta>,
        /// The property of the slot.
        prop: PageProperty,
    },
}

impl VmQueriedItem<'_> {
    /// Returns the page property of the mapped item.
    pub fn prop(&self) -> &PageProperty {
        match self {
            Self::MappedRam { prop, .. } => prop,
        }
    }
}

// ---------------------------------------------------------------------------
// The retire list
// ---------------------------------------------------------------------------

/// Dropped spaces wait here to be destroyed. vOSTD cannot own a task on this
/// host to do it (a task spawned before the kernel proper injects its scheduler
/// installs OSTD's default and the injection panics; one spawned after is not
/// a thread the kernel proper's scheduler will enqueue),
/// so the list is drained at the next point on any virtual CPU that may sleep:
/// the stubs of `vm_create` and `vcpu_idle`, and every sleeping service's stub
/// whose caller holds no guard and has interrupts on.
pub(crate) mod retire {
    use super::*;

    pub(crate) struct Node {
        next: *mut Node,
        pub(super) backend: Option<Backend>,
    }

    // SAFETY: a node is owned by exactly one party at a time: the space, then
    // the list, then the drainer.
    unsafe impl Send for Node {}
    // SAFETY: the raw link is touched only by the party that owns the node.
    unsafe impl Sync for Node {}

    impl Node {
        pub(super) fn empty() -> Self {
            Self {
                next: core::ptr::null_mut(),
                backend: None,
            }
        }
    }

    static HEAD: AtomicPtr<Node> = AtomicPtr::new(core::ptr::null_mut());
    static DRAINING: AtomicBool = AtomicBool::new(false);

    /// Lock-free push; neither sleeps nor crosses.
    pub(super) fn push(node: Box<Node>) {
        let node = Box::into_raw(node);
        let mut head = HEAD.load(Ordering::Relaxed);
        loop {
            // SAFETY: the node is ours until the exchange publishes it.
            unsafe { (*node).next = head };
            match HEAD.compare_exchange_weak(head, node, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => break,
                Err(h) => head = h,
            }
        }
        RETIRED.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the caller may sleep here: a virtual CPU's task (or bootstrap)
    /// context, no guard, no spin lock, virtual interrupts enabled.
    fn safe() -> bool {
        crate::vcpu::is_up()
            && crate::task::preempt::cpu_local::get_guard_count() == 0
            && !crate::task::preempt::cpu_local::irq_is_off()
            && crate::sync::r2::held() == 0
    }

    /// Drains the list if this is a point where sleeping is allowed, and no
    /// other virtual CPU (nor this one, further up the stack) is draining.
    pub(crate) fn drain_if_safe() {
        if HEAD.load(Ordering::Relaxed).is_null() || !safe() {
            return;
        }
        if DRAINING.swap(true, Ordering::Acquire) {
            return;
        }
        let mut p = HEAD.swap(core::ptr::null_mut(), Ordering::Acquire);
        while !p.is_null() {
            // SAFETY: the swap took the whole list; each node came from
            // `Box::into_raw` in `push`.
            let node = unsafe { Box::from_raw(p) };
            p = node.next;
            destroy(*node);
            DRAINED.fetch_add(1, Ordering::Relaxed);
        }
        DRAINING.store(false, Ordering::Release);
    }

    /// Drain the user tree before releasing the Linux address space.
    fn destroy(mut node: Node) {
        let backend = node.backend.take().unwrap();
        if unmap_range(&backend, 0..MAX_USERSPACE_VADDR) == 0 {
            // No batch waited for readers of the old page table.
            super::super::rcu::synchronize();
        }
        backend.destroy();
    }
}
