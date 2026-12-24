// SPDX-License-Identifier: MPL-2.0

//! The Linux-owned PML4 is the only page outside the grant. Each user slot
//! owns one ordinary OSTD page table covering a 39-bit address space. The
//! native cursor sees offsets within that subtree. TLB requests always use
//! the full user address and the owning Linux mm.
//!
//! A guest range lock spans the public cursor, including host sleeps and
//! flushes. Native node locks are short lived. The table lock excludes
//! detachment during native cursor walks, including optimistic lookups of
//! empty slots. Lockless copies instead use the guest copy grace period.

mod common;
// The shared OSTD cursor also provides operations for other page sizes.
#[expect(dead_code, reason = "vOSTD only needs part of the native cursor API")]
mod cursor;
mod node;

use core::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

use common::{PageTableConfig, PageTableError, is_valid_range, load_pte, pte_index, store_pte};
pub(crate) use common::{PteScalar, PteTrait};
use cursor::{CursorMut, PageTableFrag};
use node::{Entry, PageTableGuard, PageTableNode, PageTableNodeRef, PteState, PteStateRef};

use super::{
    CachePolicy, FrameRef, HasPaddr, HostPaddr, MAX_USERSPACE_VADDR, PAGE_SIZE, Paddr, PageFlags,
    PageProperty, PageTableFlags, PagingConstsTrait, PagingLevel, UFrame, Vaddr,
    backend::Backend,
    frame::{meta, untyped::AnyUFrameMeta},
    host_paddr_to_vaddr, nr_subpage_per_huge, page_size, rcu,
};
use crate::{
    arch::mm::PageTableEntry,
    sync::RcuDrop,
    task::atomic_mode::{AsAtomicModeGuard, InAtomicMode},
};

#[derive(Clone, Debug)]
struct Subtree;

impl PagingConstsTrait for Subtree {
    const BASE_PAGE_SIZE: usize = PAGE_SIZE;
    const NR_LEVELS: PagingLevel = 3;
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel = 1;
    const PTE_SIZE: usize = 8;
    const ADDRESS_WIDTH: usize = 39;
    const VA_SIGN_EXT: bool = false;
}

const REGION: usize = page_size::<Subtree>(4);
const LEAF_SPAN: usize = page_size::<Subtree>(2);

// A hardware table link contains the host address of the grant frame.
fn encode_table(paddr: Paddr) -> Paddr {
    meta::to_host(paddr).0
}

/// # Safety
///
/// The link must refer to a live page table node in this grant.
unsafe fn decode_table(address: Paddr) -> Paddr {
    // SAFETY: The caller pins the node through its link or a read guard.
    unsafe { meta::from_host(HostPaddr(address)) }
}

#[derive(Clone, Debug)]
struct UserPtConfig;

// SAFETY: Only initialized grant tables and live UFrames can enter the
// tree. Both conversions use the immutable, reciprocal grant links.
// Each leaf retains one reference, including when PRESENT is clear.
unsafe impl PageTableConfig for UserPtConfig {
    const TOP_LEVEL_INDEX_RANGE: Range<usize> = 0..512;
    type E = PageTableEntry;
    type C = Subtree;
    type Item = (UFrame, PageProperty);
    type ItemRef<'a> = (FrameRef<'a, dyn AnyUFrameMeta>, PageProperty);

    fn item_raw_info(item: &Self::Item) -> (Paddr, PagingLevel, PageProperty) {
        (meta::to_host(item.0.paddr()).0, 1, item.1)
    }

    unsafe fn item_from_raw(address: Paddr, level: PagingLevel, prop: PageProperty) -> Self::Item {
        assert_eq!(level, 1);
        // SAFETY: Removal transfers the unique reference owned by this leaf.
        let frame = unsafe { UFrame::from_raw(meta::from_host(HostPaddr(address))) };
        (frame, prop)
    }

    unsafe fn item_ref_from_raw<'a>(
        address: Paddr,
        level: PagingLevel,
        prop: PageProperty,
    ) -> Self::ItemRef<'a> {
        assert_eq!(level, 1);
        // SAFETY: The caller keeps the leaf alive throughout the borrow.
        (
            unsafe { FrameRef::borrow_paddr(meta::from_host(HostPaddr(address))) },
            prop,
        )
    }
}

#[derive(Debug)]
struct PageTable<C: PageTableConfig> {
    root: PageTableNode<C>,
}

type Node = PageTableNode<UserPtConfig>;

// All callers retain the mm and protect lower tables with either the
// table lock or a copy read section. Never form a reference to the PML4.
fn slot(node: &HostPaddr, va: Vaddr, level: PagingLevel) -> &AtomicUsize {
    assert!(va < MAX_USERSPACE_VADDR);
    let idx = pte_index::<Subtree>(va, level);
    let base = host_paddr_to_vaddr(*node) as *const AtomicUsize;
    // SAFETY: Each slot is an aligned word in this live table. The full
    // address check above confines level four to indices 0 through 255.
    unsafe { &*base.add(idx) }
}

fn read(node: HostPaddr, va: Vaddr, level: PagingLevel) -> PteScalar {
    let raw = slot(&node, va, level).load(Ordering::Acquire);
    PageTableEntry::from_usize(raw).to_repr(level)
}

pub(crate) struct Leaf {
    pub(crate) host_paddr: HostPaddr,
    pub(crate) flags: PageFlags,
}

// Callers hold the table lock or a copy read guard while using the result.
fn leaf_table(mut node: HostPaddr, va: Vaddr) -> Option<HostPaddr> {
    if node.0 == 0 || va >= MAX_USERSPACE_VADDR {
        return None;
    }
    for level in (2..=4).rev() {
        let PteScalar::PageTable(addr, _) = read(node, va, level) else {
            return None;
        };
        node = HostPaddr(addr);
    }
    Some(node)
}

// Software user copies must check hardware accessibility as well as the
// requested permission. OSTD considers a PROT_NONE leaf logically mapped.
pub(super) fn walk(root: HostPaddr, va: Vaddr) -> Option<Leaf> {
    let node = leaf_table(root, va)?;
    let PteScalar::Mapped(addr, prop) = read(node, va, 1) else {
        return None;
    };
    prop.flags.contains(PageFlags::R).then_some(Leaf {
        host_paddr: HostPaddr(addr),
        flags: prop.flags,
    })
}

/// Locks the final node of a walk without reacquiring the ancestor locks.
///
/// # Safety
///
/// `addr` must name a live L1 reached by a user page table walk. Hold the space's
/// table lock from that walk until the guard and all its borrows are gone.
unsafe fn lock_leaf(addr: HostPaddr, pin: &dyn InAtomicMode) -> PageTableGuard<'_, UserPtConfig> {
    // SAFETY: The caller pins the link and its grant frame for the borrow.
    let node = unsafe { PageTableNodeRef::<UserPtConfig>::borrow_paddr(meta::from_host(addr)) };
    node.lock(pin)
}

impl Backend {
    // The caller holds the table lock. The PML4 link retains its reference
    // while each short-lived cursor uses a separate handle to the same PUD.
    fn subtree(&self, va: Vaddr, create: bool) -> Option<PageTable<UserPtConfig>> {
        let root = self.root();
        let link = slot(&root, va, 4);
        let mut raw = link.load(Ordering::Acquire);
        if raw == 0 && create {
            let candidate = Node::alloc(3);
            let addr = meta::to_host(candidate.paddr()).0;
            let bits =
                PageTableEntry::from_repr(&PteScalar::PageTable(addr, PageTableFlags::empty()), 4)
                    .as_usize();
            match link.compare_exchange(0, bits, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    let _ = candidate.clone().into_raw();
                    return Some(PageTable { root: candidate });
                }
                Err(actual) => raw = actual,
            }
        }
        if raw == 0 {
            return None;
        }
        let PteScalar::PageTable(addr, _) = PageTableEntry::from_usize(raw).to_repr(4) else {
            unreachable!()
        };
        // SAFETY: Only a published PUD can occupy this slot. The table
        // lock prevents removal until the temporary handle is dropped.
        let frame = unsafe {
            PageTableNodeRef::<UserPtConfig>::borrow_paddr(meta::from_host(HostPaddr(addr)))
        };
        Some(PageTable {
            root: frame.clone(),
        })
    }

    // A batch never crosses an L1 boundary. Use the native cursor to
    // allocate a missing path only after finding a frame to install.
    pub(super) fn install(
        &self,
        start: Vaddr,
        count: usize,
        mut take: impl FnMut(usize) -> Option<(UFrame, PageProperty)>,
    ) -> usize {
        let mut installed = 0;
        let mut index = 0;
        while index < count {
            let va = start + index * PAGE_SIZE;
            let Some(first) = take(index) else {
                index += 1;
                continue;
            };
            assert!((0x10000..MAX_USERSPACE_VADDR).contains(&va));
            let limit = count.min(index + (LEAF_SPAN - va % LEAF_SPAN) / PAGE_SIZE);
            let table_lock = self.tables.read();
            let pin = table_lock.as_atomic_mode_guard();
            let entries = core::iter::once((index, first))
                .chain((index + 1..limit).filter_map(|i| take(i).map(|item| (i, item))))
                .map(|(i, (frame, prop))| {
                    assert_eq!(prop.cache, CachePolicy::Writeback);
                    (
                        start + i * PAGE_SIZE,
                        (frame, PageProperty::new_user(prop.flags, prop.cache)),
                    )
                });
            if let Some(addr) = leaf_table(self.root(), va) {
                // SAFETY: The shared table lock pins this L1 across the batch.
                let mut leaf = unsafe { lock_leaf(addr, pin) };
                for (dest, item) in entries {
                    let mut entry = leaf.entry(pte_index::<Subtree>(dest, 1));
                    assert!(matches!(entry.to_ref(), PteStateRef::Absent));
                    let old = entry.replace(PteState::Mapped(RcuDrop::new(item)));
                    debug_assert!(old.is_absent());
                    installed += 1;
                }
            } else {
                let table = self.subtree(va, true).unwrap();
                let off = va % REGION;
                let range = off..off + (limit - index) * PAGE_SIZE;
                let mut cursor = CursorMut::new(&table, pin, &range, 1).unwrap();
                for (dest, item) in entries {
                    if cursor.virt_addr() != dest % REGION {
                        cursor.jump(dest % REGION).unwrap();
                    }
                    // SAFETY: The exclusive range lock and native cursor
                    // exclude writers. Only a live grant UFrame can enter.
                    unsafe { cursor.map(item) };
                    installed += 1;
                }
            }
            index = limit;
        }
        self.mapped.fetch_add(installed, Ordering::Relaxed);
        installed
    }

    // Clone a small window of leaves under one source node lock. Release
    // it before locking any destination nodes, even for opposing copies.
    pub(super) fn copy_cow(&self, src: &Backend, range: Range<Vaddr>) -> (usize, usize) {
        let mut copied = 0;
        let mut protected = 0;
        let mut start = range.start;
        while start < range.end {
            let mut items = [const { None }; 32];
            let (first, len) = {
                let table_lock = src.tables.read();
                let Some((first, addr, _)) = src.find_leaf(start, range.end) else {
                    break;
                };
                let len = items
                    .len()
                    .min((range.end - first) / PAGE_SIZE)
                    .min((LEAF_SPAN - first % LEAF_SPAN) / PAGE_SIZE);
                let pin = table_lock.as_atomic_mode_guard();
                // SAFETY: The shared table lock pins the L1 returned by find_leaf.
                let mut leaf = unsafe { lock_leaf(addr, pin) };
                let base = pte_index::<Subtree>(first, 1);
                for (i, slot) in items[..len].iter_mut().enumerate() {
                    let mut entry = leaf.entry(base + i);
                    let PteStateRef::Mapped((frame, mut prop)) = entry.to_ref() else {
                        continue;
                    };
                    let frame = (*frame).clone();
                    if prop.flags.contains(PageFlags::W) {
                        entry.protect(&mut |p| p.flags.remove(PageFlags::W));
                        protected += 1;
                    }
                    prop.flags.remove(PageFlags::W | PageFlags::DIRTY);
                    prop.flags.insert(PageFlags::ACCESSED);
                    *slot = Some((frame, prop));
                }
                (first, len)
            };
            copied += self.install(first, len, |i| items[i].take());
            start = first + len * PAGE_SIZE;
        }
        (copied, protected)
    }

    // Replace the leaf with a single atomic store. Do not expose a hole or
    // reclaim the enclosing table between the old and new COW mappings.
    pub(super) fn replace(&self, va: Vaddr, frame: UFrame, prop: PageProperty) {
        assert_eq!(prop.cache, CachePolicy::Writeback);
        let old = {
            let table_lock = self.tables.read();
            let addr = leaf_table(self.root(), va).expect("replacement requires a mapped page");
            let pin = table_lock.as_atomic_mode_guard();
            // SAFETY: The table lock pins the live L1 node reached through
            // three typed links. The range lock pins the old leaf.
            let mut guard = unsafe { lock_leaf(addr, pin) };
            let mut entry = guard.entry(pte_index::<Subtree>(va, 1));
            assert!(matches!(entry.to_ref(), PteStateRef::Mapped(_)));
            let prop = PageProperty::new_user(prop.flags, prop.cache);
            let PteState::Mapped(old) =
                entry.replace(PteState::Mapped(RcuDrop::new((frame, prop))))
            else {
                unreachable!()
            };
            old
        };
        self.flush(va, PAGE_SIZE);
        rcu::synchronize();
        // SAFETY: The old leaf is unreachable and prior users have drained.
        unsafe { release(old) };
    }

    // All stripes are held exclusively or the space has already retired.
    // Each detached PUD retains its entire subtree through one shootdown.
    #[inline(never)]
    pub(super) fn clear_user(&self) -> usize {
        let mut detached = [const { None }; 256];
        let count;
        {
            let _guard = self.tables.write();
            count = self.mapped.swap(0, Ordering::Relaxed);
            if count == 0 {
                return 0;
            }
            let root = self.root();
            for (i, entry) in detached.iter_mut().enumerate() {
                let link = slot(&root, i * REGION, 4);
                if link.load(Ordering::Acquire) == 0 {
                    continue;
                }
                let raw = link.swap(0, Ordering::AcqRel);
                let PteScalar::PageTable(addr, _) = PageTableEntry::from_usize(raw).to_repr(4)
                else {
                    unreachable!()
                };
                // SAFETY: The removed entry transfers its owning reference.
                *entry = Some(unsafe { Node::from_raw(meta::from_host(HostPaddr(addr))) });
            }
        }
        self.flush(0, usize::MAX);
        rcu::synchronize();
        drop(detached);
        count
    }

    // A fault-around window usually fits within a single L1 table.
    pub(super) fn query_mapped(&self, mut va: Vaddr, mut output: &mut [bool]) {
        while !output.is_empty() {
            let len = output.len().min((LEAF_SPAN - va % LEAF_SPAN) / PAGE_SIZE);
            let (slots, remaining) = output.split_at_mut(len);
            let _guard = self.tables.read();
            if let Some(node) = leaf_table(self.root(), va) {
                for (i, slot) in slots.iter_mut().enumerate() {
                    *slot = matches!(read(node, va + i * PAGE_SIZE, 1), PteScalar::Mapped(..));
                }
            } else {
                slots.fill(false);
            }
            va += len * PAGE_SIZE;
            output = remaining;
        }
    }

    pub(super) fn lookup(&self, va: Vaddr) -> Option<(Paddr, PageProperty)> {
        let _guard = self.tables.read();
        let leaf = leaf_table(self.root(), va)?;
        let PteScalar::Mapped(addr, prop) = read(leaf, va, 1) else {
            return None;
        };
        // SAFETY: The caller reserves this slot, including PROT_NONE mappings.
        Some((unsafe { meta::from_host(HostPaddr(addr)) }, prop))
    }

    pub(super) fn next_mapped(&self, va: Vaddr, end: Vaddr) -> Option<(Vaddr, PageProperty)> {
        let _guard = self.tables.read();
        self.find_leaf(va, end).map(|(va, _, prop)| (va, prop))
    }

    // Hold the table lock until the returned L1 address is no longer needed.
    // Skip absent branches and scan consecutive PTEs without restarting at the PML4.
    fn find_leaf(&self, mut va: Vaddr, end: Vaddr) -> Option<(Vaddr, HostPaddr, PageProperty)> {
        'walk: while va < end {
            let mut node = self.root();
            for level in (2..=4).rev() {
                let PteScalar::PageTable(child, _) = read(node, va, level) else {
                    va = (va | (page_size::<Subtree>(level) - 1)) + 1;
                    continue 'walk;
                };
                node = HostPaddr(child);
            }
            let limit = end.min((va | (LEAF_SPAN - 1)) + 1);
            while va < limit {
                if let PteScalar::Mapped(_, prop) = read(node, va, 1) {
                    return Some((va, node, prop));
                }
                va += PAGE_SIZE;
            }
        }
        None
    }

    pub(super) fn protect(&self, va: Vaddr, old: PageFlags, new: PageFlags) {
        let table_lock = self.tables.read();
        let addr = leaf_table(self.root(), va).unwrap();
        let pin = table_lock.as_atomic_mode_guard();
        // SAFETY: The shared table lock pins this populated L1.
        let mut leaf = unsafe { lock_leaf(addr, pin) };
        // Preserve hardware updates to bits the caller did not change.
        let changed = old ^ new;
        leaf.entry(pte_index::<Subtree>(va, 1))
            .protect(&mut |prop| {
                prop.flags = (prop.flags & !changed) | (new & changed);
            });
    }

    // Remove up to one L1 table. The outer range lock keeps the affected
    // addresses reserved until the hardware and copy readers have drained.
    pub(super) fn remove_batch(&self, start: Vaddr, end: Vaddr) -> (usize, Vaddr) {
        let mut leaves = [const { None }; 64];
        let mut tables = [None, None, None];
        let mut count = 0;
        let (first, next);
        {
            let table_lock = self.tables.write();
            let Some((va, addr, _)) = self.find_leaf(start, end) else {
                return (0, end);
            };
            first = va;
            let base = first & !(LEAF_SPAN - 1);
            let limit = end.min(base + LEAF_SPAN);
            let mut table = None;
            let pin = table_lock.as_atomic_mode_guard();
            let prune_path = if start <= base && limit == base + LEAF_SPAN {
                // An aligned, populated 2 MiB range contains exactly one L1.
                let off = base % REGION;
                let range = off..off + LEAF_SPAN;
                table = self.subtree(first, false);
                let mut cursor = CursorMut::new(table.as_ref().unwrap(), pin, &range, 3).unwrap();
                // SAFETY: The detached table retains all leaf references
                // through the shootdown and copy grace period below.
                let Some(PageTableFrag::StrayPageTable {
                    pt,
                    num_frames,
                    va,
                    len,
                }) = (unsafe { cursor.take_next(LEAF_SPAN) })
                else {
                    unreachable!()
                };
                debug_assert_eq!(va..va + len, range);
                tables[0] = Some(pt);
                count = num_frames;
                next = limit;
                true
            } else {
                // SAFETY: Removal holds the exclusive table lock. Drop
                // this guard before pruning the path from the parent.
                let mut leaf = unsafe { lock_leaf(addr, pin) };
                let mut va = first;
                while va < limit && count < leaves.len() {
                    if va != first && matches!(read(addr, va, 1), PteScalar::Absent) {
                        va += PAGE_SIZE;
                        continue;
                    }
                    let mut entry = leaf.entry(pte_index::<Subtree>(va, 1));
                    match entry.replace(PteState::Absent) {
                        PteState::Mapped(item) => {
                            leaves[count] = Some(item);
                            count += 1;
                        }
                        PteState::Absent => {}
                        PteState::PageTable(_) => unreachable!(),
                    }
                    va += PAGE_SIZE;
                }
                next = va;
                leaf.nr_children() == 0
            };
            if prune_path {
                let table = table.unwrap_or_else(|| self.subtree(first, false).unwrap());
                if prune(&table.root, first, pin, &mut tables) {
                    let root = self.root();
                    let old = slot(&root, first, 4).swap(0, Ordering::AcqRel);
                    assert_ne!(old, 0);
                    // SAFETY: The removed PML4 slot transfers its reference to
                    // the pending batch. The temporary table handle is separate.
                    tables[2] = Some(RcuDrop::new(unsafe { Node::from_raw(table.root.paddr()) }));
                }
            }
        }
        if tables.iter().any(Option::is_some) {
            self.flush(0, usize::MAX);
        } else {
            self.flush(first, next - first);
        }
        rcu::synchronize();
        // SAFETY: No native cursor can still refer to the removed nodes.
        // The host has invalidated old translations and the guest copy
        // grace period has elapsed. Avoid allocating deferred callbacks.
        unsafe {
            for leaf in leaves.into_iter().take(count).flatten() {
                release(leaf);
            }
            for table in tables.into_iter().flatten() {
                release(table);
            }
        }
        self.mapped.fetch_sub(count, Ordering::Relaxed);
        (count, next)
    }
}

// The exclusive table lock excludes every native cursor, including
// optimistic readers. Acquire parent before child, then unlink bottom up.
fn prune(
    node: &Node,
    va: Vaddr,
    pin: &dyn InAtomicMode,
    tables: &mut [Option<RcuDrop<Node>>; 3],
) -> bool {
    let mut guard = node.borrow().lock(pin);
    let level = guard.level();
    if level > 1 {
        let mut link = guard.entry(pte_index::<Subtree>(va, level));
        if let PteStateRef::PageTable(child) = link.to_ref()
            && prune(&child, va, pin, tables)
        {
            let PteState::PageTable(detached) = link.replace(PteState::Absent) else {
                unreachable!()
            };
            tables[level as usize - 2] = Some(detached);
        }
    }
    guard.nr_children() == 0
}

// SAFETY: The caller has completed both hardware and software synchronization.
unsafe fn release<T: Send + 'static>(item: RcuDrop<T>) {
    // SAFETY: The caller guarantees all previous readers have finished.
    let (value, guard) = unsafe { RcuDrop::into_inner(item) };
    guard.forget();
    drop(value);
}
