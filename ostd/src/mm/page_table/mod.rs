// SPDX-License-Identifier: MPL-2.0

#![cfg_attr(
    any(
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "aarch64"
    ),
    expect(dead_code)
)]

use core::ops::Range;
#[cfg(ktest)]
use core::sync::atomic::Ordering;

#[cfg(ktest)]
use super::page_prop::PageProperty;
use super::{
    HasPaddr, Paddr, PagingConstsTrait, PagingLevel, Vaddr, kspace::KernelPtConfig,
    nr_subpage_per_huge, page_size, vm_space::UserPtConfig,
};
use crate::{
    arch::mm::{PageTableEntry, PagingConsts},
    irq::DisabledLocalIrqGuard,
    mm::page_prop::PageTableFlags,
    task::{atomic_mode::AsAtomicModeGuard, disable_preempt},
};

mod common;
pub(super) use common::vaddr_range;
pub(crate) use common::{PageTableConfig, PageTableError, PteScalar, PteTrait};
use common::{is_valid_range, load_pte, pte_index, store_pte};
mod cursor;
mod node;

pub(crate) use cursor::{Cursor, CursorMut, PageTableFrag};
use node::*; // FIXME: Remove glob imports.

#[cfg(ktest)]
mod test;

pub(crate) mod boot_pt;

// A hardware table link contains the frame's own physical address in OSTD.
fn encode_table(paddr: Paddr) -> Paddr {
    paddr
}

/// # Safety
///
/// The link must refer to a live page table node.
unsafe fn decode_table(address: Paddr) -> Paddr {
    address
}

/// Returns the highest supported page level whose size fits in `len` bytes, or level 1.
///
/// This bounds the level of any page in the range, regardless of alignment.
pub(crate) fn max_page_level<C: PagingConstsTrait>(len: usize) -> PagingLevel {
    (1..=C::HIGHEST_TRANSLATION_LEVEL)
        .rev()
        .find(|&level| page_size::<C>(level) <= len)
        .unwrap_or(1)
}

/// Splits the address range into largest page table items.
///
/// Each of the returned items is a tuple of the physical address and the
/// paging level. It is helpful when you want to map a physical address range
/// into the provided virtual address.
///
/// For example, on x86-64, `C: PageTableConfig` may specify level 1 page as
/// 4KiB, level 2 page as 2MiB, and level 3 page as 1GiB. Suppose that the
/// supplied physical address range is from `0x3fdff000` to `0x80002000`,
/// and the virtual address is also `0x3fdff000`, the following 5 items will
/// be returned:
///
/// ```text
/// 0x3fdff000                                                 0x80002000
/// start                                                             end
///   |----|----------------|--------------------------------|----|----|
///    4KiB      2MiB                       1GiB              4KiB 4KiB
/// ```
///
/// # Panics
///
/// Panics if:
///  - any of `va`, `pa`, or `len` is not aligned to the base page size;
///  - the range `va..(va + len)` is not valid for the page table.
pub(crate) fn largest_pages<C: PageTableConfig>(
    mut va: Vaddr,
    mut pa: Paddr,
    mut len: usize,
) -> impl Iterator<Item = (Paddr, PagingLevel)> {
    assert_eq!(va % C::BASE_PAGE_SIZE, 0);
    assert_eq!(pa % C::BASE_PAGE_SIZE, 0);
    assert_eq!(len % C::BASE_PAGE_SIZE, 0);
    assert!(is_valid_range::<C>(&(va..(va + len))));

    core::iter::from_fn(move || {
        if len == 0 {
            return None;
        }

        let mut level = C::HIGHEST_TRANSLATION_LEVEL;
        while page_size::<C>(level) > len
            || !va.is_multiple_of(page_size::<C>(level))
            || !pa.is_multiple_of(page_size::<C>(level))
        {
            level -= 1;
        }

        let item_start = pa;
        va += page_size::<C>(level);
        pa += page_size::<C>(level);
        len -= page_size::<C>(level);

        Some((item_start, level))
    })
}

/// A handle to a page table.
///
/// A page table can track the lifetime of the mapped physical pages.
#[derive(Debug)]
pub(crate) struct PageTable<C: PageTableConfig> {
    root: PageTableNode<C>,
}

impl<C: PageTableConfig> PageTableNode<C> {
    /// Activates the page table assuming it is a root page table.
    ///
    /// Here we ensure not dropping an active page table by making a
    /// processor a page table owner. When activating a page table, the
    /// reference count of the last activated page table is decremented.
    /// And that of the current page table is incremented.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the page table to be activated has
    /// proper mappings for the kernel and has the correct const parameters
    /// matching the current CPU.
    ///
    /// # Panics
    ///
    /// Only top-level page tables can be activated using this function.
    unsafe fn activate(&self, _irq_guard: &DisabledLocalIrqGuard) {
        use crate::arch::mm::{activate_page_table, current_page_table_paddr};

        assert_eq!(self.level(), C::NR_LEVELS);

        let last_activated_paddr = current_page_table_paddr();
        if last_activated_paddr == self.paddr() {
            return;
        }

        // SAFETY: The safety is upheld by the caller.
        unsafe { activate_page_table(self.clone().into_raw()) };

        // Restore and drop the last activated page table.
        // SAFETY: The physical address is valid and points to a forgotten page table node.
        // Local IRQs are disabled, so no other activation on this CPU can restore
        // the same node between reading and replacing the active page table.
        drop(unsafe { Self::from_raw(last_activated_paddr) });
    }

    /// Activates the (root) page table assuming it is the first activation.
    ///
    /// It will not try dropping the last activate page table. It is the same
    /// with [`Self::activate()`] in other senses.
    unsafe fn first_activate(&self) {
        use crate::arch::mm::activate_page_table;

        // SAFETY: The safety is upheld by the caller.
        unsafe { activate_page_table(self.clone().into_raw()) };
    }
}

impl PageTable<UserPtConfig> {
    pub(in crate::mm) fn activate(&self, irq_guard: &DisabledLocalIrqGuard) {
        // SAFETY: The user mode page table is safe to activate since the kernel
        // mappings are shared.
        unsafe {
            self.root.activate(irq_guard);
        }
    }
}

impl PageTable<KernelPtConfig> {
    /// Creates a new kernel page table.
    pub(in crate::mm) fn new_kernel_page_table() -> Self {
        let kpt = Self::empty();

        // Make shared the page tables mapped by the root table in the kernel space.
        {
            let preempt_guard = disable_preempt();
            let mut root_node = kpt.root.borrow().lock(&preempt_guard);

            for i in KernelPtConfig::TOP_LEVEL_INDEX_RANGE {
                let mut root_entry = root_node.entry(i);
                let _ = root_entry.alloc_if_none(&preempt_guard).unwrap();
            }
        }

        kpt
    }

    /// Creates a new user page table.
    ///
    /// This should be the only way to create the user page table, that is to
    /// duplicate the kernel page table with all the kernel mappings shared.
    pub(in crate::mm) fn create_user_page_table(&'static self) -> PageTable<UserPtConfig> {
        let new_root = PageTableNode::alloc(PagingConsts::NR_LEVELS);

        let preempt_guard = disable_preempt();
        let mut root_node = self.root.borrow().lock(&preempt_guard);
        let mut new_node = new_root.borrow().lock(&preempt_guard);

        const {
            assert!(!KernelPtConfig::TOP_LEVEL_CAN_UNMAP);
            assert!(
                UserPtConfig::TOP_LEVEL_INDEX_RANGE.end
                    <= KernelPtConfig::TOP_LEVEL_INDEX_RANGE.start
            );
        }

        for i in KernelPtConfig::TOP_LEVEL_INDEX_RANGE {
            let root_entry = root_node.entry(i);
            let child = root_entry.to_ref();
            let PteStateRef::PageTable(pt) = child else {
                panic!("The kernel page table doesn't contain shared nodes");
            };

            // We do not add additional reference count specifically for the
            // shared kernel page tables. It requires user page tables to
            // outlive the kernel page table, which is trivially true.
            // See also `<PageTablePageMeta as AnyFrameMeta>::on_drop`.
            let pt_addr = pt.paddr();
            let pte = PageTableEntry::from_repr(
                &PteScalar::PageTable(pt_addr, PageTableFlags::empty()),
                UserPtConfig::NR_LEVELS,
            );
            // SAFETY: The index is within the bounds and the PTE is at the
            // correct paging level. However, neither it's a `UserPtConfig`
            // child nor the node has the ownership of the child. It is
            // still safe because `UserPtConfig::TOP_LEVEL_INDEX_RANGE`
            // guarantees that the cursor won't access it.
            unsafe { new_node.write_pte(i, pte) };
        }
        drop(new_node);

        PageTable::<UserPtConfig> { root: new_root }
    }
}

impl<C: PageTableConfig> PageTable<C> {
    /// Creates a new empty page table.
    ///
    /// Useful for the IOMMU page tables only.
    pub(crate) fn empty() -> Self {
        PageTable {
            root: PageTableNode::<C>::alloc(C::NR_LEVELS),
        }
    }

    pub(in crate::mm) unsafe fn first_activate_unchecked(&self) {
        // SAFETY: The safety is upheld by the caller.
        unsafe { self.root.first_activate() };
    }

    /// Returns the physical address of the root page table.
    ///
    /// Obtaining the physical address of the root page table is safe, however, using it or
    /// providing it to the hardware will be unsafe since the page table node may be dropped,
    /// resulting in UAF.
    pub(crate) fn root_paddr(&self) -> Paddr {
        self.root.paddr()
    }

    /// Queries about the mapping of a single byte at the given virtual address.
    ///
    /// Note that this function may fail reflect an accurate result if there are
    /// cursors concurrently accessing the same virtual address range, just like what
    /// happens for the hardware MMU walk.
    #[cfg(ktest)]
    pub(in crate::mm) fn page_walk(&self, vaddr: Vaddr) -> Option<(Paddr, PageProperty)> {
        // SAFETY: The root node is a valid page table node so the address is valid.
        unsafe { page_walk::<C>(self.root_paddr(), vaddr) }
    }

    /// Creates a cursor exclusively accessing the virtual address range for mapping.
    ///
    /// Uses fine-grained locking. For huge pages, use [`Self::cursor_mut_with_min_level`].
    /// If another cursor is already accessing the range, waits until it is dropped.
    pub(crate) fn cursor_mut<'rcu, G: AsAtomicModeGuard>(
        &'rcu self,
        guard: &'rcu G,
        va: &Range<Vaddr>,
    ) -> Result<CursorMut<'rcu, C>, PageTableError> {
        self.cursor_mut_with_min_level(guard, va, 1)
    }

    /// Creates a mapping cursor that locks at `min_level` or higher.
    ///
    /// Use the highest page level to be mapped. The range or existing mappings may
    /// require a higher lock level. Higher levels can serialize disjoint accesses.
    ///
    /// # Panics
    ///
    /// Panics if `min_level` is outside `1..=C::NR_LEVELS`.
    pub(crate) fn cursor_mut_with_min_level<'rcu, G: AsAtomicModeGuard>(
        &'rcu self,
        guard: &'rcu G,
        va: &Range<Vaddr>,
        min_level: PagingLevel,
    ) -> Result<CursorMut<'rcu, C>, PageTableError> {
        CursorMut::new(self, guard.as_atomic_mode_guard(), va, min_level)
    }

    /// Creates a new cursor exclusively accessing the virtual address range for querying.
    ///
    /// If another cursor is already accessing the range, the new cursor may wait until the
    /// previous cursor is dropped. The modification to the mapping by the cursor may also
    /// block or be overridden by the mapping of another cursor.
    pub(crate) fn cursor<'rcu, G: AsAtomicModeGuard>(
        &'rcu self,
        guard: &'rcu G,
        va: &Range<Vaddr>,
    ) -> Result<Cursor<'rcu, C>, PageTableError> {
        Cursor::new(self, guard.as_atomic_mode_guard(), va, 1)
    }

    /// Creates a new reference to the same page table.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the kernel page table is not copied.
    /// This is only useful for IOMMU page tables. Think twice before using it in other cases.
    pub(crate) unsafe fn shallow_copy(&self) -> Self {
        PageTable {
            root: self.root.clone(),
        }
    }
}

/// Performs a software emulation of the MMU address translation process.
///
/// This method returns the physical address of the given virtual address and
/// the page property if a valid mapping exists for the given virtual address.
///
/// # Safety
///
/// The caller must ensure that the `root_paddr` is a pointer to a valid root
/// page table node.
///
/// # Notes on the page table use-after-free problem
///
/// Neither the hardware MMU nor the software page walk method acquires the page
/// table locks while reading. They can enter a to-be-recycled page table node
/// and read the page table entries after the node is recycled and reused.
///
/// For the hardware MMU page walk, we mitigate this problem by dropping the page
/// table nodes only after the TLBs have been flushed on all the CPUs that
/// activate the page table.
///
/// For the software page walk, we only need to disable preemption at the beginning
/// since the page table nodes won't be recycled in the RCU critical section.
#[cfg(ktest)]
pub(super) unsafe fn page_walk<C: PageTableConfig>(
    root_paddr: Paddr,
    vaddr: Vaddr,
) -> Option<(Paddr, PageProperty)> {
    use super::paddr_to_vaddr;

    let _rcu_guard = disable_preempt();

    let mut pt_addr = paddr_to_vaddr(root_paddr);
    for cur_level in (1..=C::NR_LEVELS).rev() {
        let offset = pte_index::<C>(vaddr, cur_level);
        // SAFETY:
        //  - The page table node is alive because (1) the root node is alive and
        //    (2) all child nodes cannot be recycled because we're in the RCU critical section.
        //  - The index is inside the bound, so the page table entry is valid.
        //  - All page table entries are aligned and accessed with atomic operations only.
        let cur_pte = unsafe { load_pte((pt_addr as *mut C::E).add(offset), Ordering::Acquire) };

        match cur_pte.to_repr(cur_level) {
            PteScalar::Absent => return None,
            PteScalar::PageTable(next_pt_addr, _) => {
                pt_addr = paddr_to_vaddr(next_pt_addr);
                continue;
            }
            PteScalar::Mapped(frame_paddr, prop) => {
                debug_assert!(cur_level <= C::HIGHEST_TRANSLATION_LEVEL);
                return Some((
                    frame_paddr + (vaddr & (page_size::<C>(cur_level) - 1)),
                    prop,
                ));
            }
        }
    }

    unreachable!("All present PTEs at the level 1 must be last-level PTEs");
}
