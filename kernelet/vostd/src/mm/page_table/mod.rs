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
mod cursor;
mod node;

use core::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

use common::{PageTableConfig, PageTableError, is_valid_range, load_pte, pte_index, store_pte};
pub(crate) use common::{PteScalar, PteTrait};
use cursor::{Cursor, CursorMut, PageTableFrag};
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
    task::{atomic_mode::InAtomicMode, disable_preempt},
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

    fn encode_table(paddr: Paddr) -> Paddr {
        meta::to_host(paddr).0
    }

    unsafe fn decode_table(address: Paddr) -> Paddr {
        // SAFETY: The caller retains the table link or its detached frame.
        unsafe { meta::from_host(HostPaddr(address)) }
    }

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

    // Group adjacent slots under a single native L1 cursor. A hole must
    // never allocate a table, even when the grant is completely full.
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
            let _guard = self.tables.read();
            let table = self.subtree(va, true).unwrap();
            let pin = disable_preempt();
            let off = va % REGION;
            let range = off..off + (limit - index) * PAGE_SIZE;
            let mut cursor = CursorMut::new(&table, &pin, &range, 1).unwrap();
            let mut item = Some(first);
            while index < limit {
                if let Some((frame, prop)) = item.take() {
                    assert_eq!(prop.cache, CachePolicy::Writeback);
                    let dest = (start + index * PAGE_SIZE) % REGION;
                    if cursor.virt_addr() != dest {
                        cursor.jump(dest).unwrap();
                    }
                    // SAFETY: The exclusive range lock and native cursor
                    // exclude writers. Only a live grant UFrame can enter.
                    unsafe { cursor.map((frame, PageProperty::new_user(prop.flags, prop.cache))) };
                    installed += 1;
                }
                index += 1;
                if index < limit {
                    item = take(index);
                }
            }
        }
        self.mapped.fetch_add(installed, Ordering::Relaxed);
        installed
    }

    // Clone a small window of leaves under one source cursor. Release that
    // cursor before locking any destination nodes, even for opposing copies.
    pub(super) fn copy_cow(&self, src: &Backend, range: Range<Vaddr>) -> (usize, usize) {
        let mut copied = 0;
        let mut protected = 0;
        let mut start = range.start;
        while let Some(first) = src.next_mapped(start, range.end) {
            let mut items = [const { None }; 32];
            let end = range
                .end
                .min(first + items.len() * PAGE_SIZE)
                .min((first | (LEAF_SPAN - 1)) + 1);
            let off = first % REGION;
            let span = off..off + (end - first);
            {
                let _guard = src.tables.read();
                let table = src.subtree(first, false).unwrap();
                let pin = disable_preempt();
                let mut cursor = CursorMut::new(&table, &pin, &span, 1).unwrap();
                while cursor.virt_addr() < span.end {
                    let remaining = span.end - cursor.virt_addr();
                    let Some(va) = cursor.find_next(remaining) else {
                        break;
                    };
                    let (frame, mut prop) = cursor.query().unwrap().1.unwrap();
                    let frame = (*frame).clone();
                    if prop.flags.contains(PageFlags::W) {
                        protected += 1;
                    }
                    // SAFETY: Both user ranges are reserved. The caller
                    // flushes the parent before the child can run.
                    unsafe {
                        cursor.protect_next(PAGE_SIZE, &mut |p| p.flags.remove(PageFlags::W))
                    }
                    .unwrap();
                    prop.flags.remove(PageFlags::W | PageFlags::DIRTY);
                    prop.flags.insert(PageFlags::ACCESSED);
                    items[(va - off) / PAGE_SIZE] = Some((frame, prop));
                }
            }
            copied += self.install(first, (end - first) / PAGE_SIZE, |i| items[i].take());
            start = end;
        }
        (copied, protected)
    }

    // Replace the leaf with a single atomic store. Do not expose a hole or
    // reclaim the enclosing table between the old and new COW mappings.
    pub(super) fn replace(&self, va: Vaddr, frame: UFrame, prop: PageProperty) {
        assert_eq!(prop.cache, CachePolicy::Writeback);
        let old = {
            let _guard = self.tables.read();
            let addr = leaf_table(self.root(), va).expect("replacement requires a mapped page");
            let pin = disable_preempt();
            // SAFETY: The table lock pins the live L1 node reached through
            // three typed links. The range lock pins the old leaf.
            let node =
                unsafe { PageTableNodeRef::<UserPtConfig>::borrow_paddr(meta::from_host(addr)) };
            let mut guard = node.lock(&pin);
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
                let raw = slot(&root, i * REGION, 4).swap(0, Ordering::AcqRel);
                if raw == 0 {
                    continue;
                }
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
        let table = self.subtree(va, false)?;
        let pin = disable_preempt();
        let off = va % REGION;
        // Starting at the PUD prevents a query from allocating missing tables.
        let mut cursor = Cursor::new(&table, &pin, &(off..off + PAGE_SIZE), 3).unwrap();
        let (frame, prop) = cursor.query().unwrap().1?;
        Some((frame.paddr(), prop))
    }

    pub(super) fn next_mapped(&self, mut va: Vaddr, end: Vaddr) -> Option<Vaddr> {
        let _guard = self.tables.read();
        // Skip holes before acquiring node locks. A large sparse query must
        // not allocate or lock every table between here and the next leaf.
        while va < end {
            let mut node = self.root();
            for level in (1..=4).rev() {
                match read(node, va, level) {
                    PteScalar::Absent => {
                        va = (va | (page_size::<Subtree>(level) - 1)) + 1;
                        break;
                    }
                    PteScalar::PageTable(child, _) => node = HostPaddr(child),
                    PteScalar::Mapped(..) => return Some(va),
                }
            }
        }
        None
    }

    pub(super) fn protect(&self, va: Vaddr, old: PageFlags, new: PageFlags) {
        let _guard = self.tables.read();
        let table = self.subtree(va, false).unwrap();
        let pin = disable_preempt();
        let off = va % REGION;
        let mut cursor = CursorMut::new(&table, &pin, &(off..off + PAGE_SIZE), 1).unwrap();
        // SAFETY: The exclusive cursor holds an existing user mapping.
        // Keep privileged bits and the mapped frame unchanged.
        let changed = old ^ new;
        unsafe {
            cursor.protect_next(PAGE_SIZE, &mut |prop| {
                prop.flags = (prop.flags & !changed) | (new & changed);
            })
        }
        .unwrap();
    }

    // Remove up to one L1 table. The outer range lock keeps the affected
    // addresses reserved until the hardware and copy readers have drained.
    pub(super) fn remove_batch(&self, start: Vaddr, end: Vaddr) -> (usize, Vaddr) {
        let Some(first) = self.next_mapped(start, end) else {
            return (0, end);
        };
        let base = first & !(LEAF_SPAN - 1);
        let begin = start.max(base);
        let limit = end.min(base + LEAF_SPAN);
        let mut leaves = [const { None }; 64];
        let mut tables = [None, None, None];
        let mut count = 0;
        let next;
        {
            // Pin the path while taking a fragment and checking ancestors.
            // No CPU can publish a child into a table being detached.
            let _guard = self.tables.write();
            let table = self.subtree(first, false).unwrap();
            let pin = disable_preempt();
            let offset = begin & !(REGION - 1);
            let range = (begin - offset)..(limit - offset);
            let mut cursor = CursorMut::new(&table, &pin, &range, 3).unwrap();
            while cursor.virt_addr() < range.end && count < leaves.len() {
                let len = range.end - cursor.virt_addr();
                // SAFETY: We retain each fragment through both waits below.
                let Some(frag) = (unsafe { cursor.take_next(len) }) else {
                    break;
                };
                match frag {
                    PageTableFrag::Mapped { item, va } => {
                        debug_assert!(range.contains(&va));
                        leaves[count] = Some(item);
                        count += 1;
                    }
                    PageTableFrag::StrayPageTable {
                        pt,
                        num_frames,
                        va,
                        len,
                    } => {
                        debug_assert_eq!(va..va + len, range);
                        // A complete L1 still owns all of its mapped frames.
                        tables[0] = Some(pt);
                        count = num_frames;
                        break;
                    }
                }
            }
            next = offset + cursor.virt_addr();
            drop(cursor);
            if prune(&table.root, first, &pin, &mut tables) {
                let root = self.root();
                let old = slot(&root, first, 4).swap(0, Ordering::AcqRel);
                assert_ne!(old, 0);
                // SAFETY: The removed PML4 slot transfers its reference to
                // the pending batch. The temporary table handle is separate.
                tables[2] = Some(RcuDrop::new(unsafe { Node::from_raw(table.root.paddr()) }));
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
            for leaf in leaves.into_iter().flatten() {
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
