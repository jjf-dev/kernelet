// SPDX-License-Identifier: MPL-2.0

//! Virtual memory (VM).

pub(crate) mod backend;
pub mod dma;
#[path = "../../../../ostd/src/mm/fault/mod.rs"]
pub mod fault;
pub mod frame;
pub mod heap;
pub mod io;
pub(crate) mod page_prop;
pub(crate) mod page_table;
pub mod tlb;
pub mod vm_space;

use core::fmt::Debug;

pub use self::{
    frame::{
        Frame, FrameRef,
        allocator::FrameAllocOptions,
        segment::{Segment, USegment},
        unique::UniqueFrame,
        untyped::{AnyUFrameMeta, UFrame},
    },
    io::{
        Fallible, FallibleVmRead, FallibleVmWrite, Infallible, PodAtomic, PodOnce, VmIo, VmIoFill,
        VmIoOnce, VmReader, VmWriter,
    },
    page_prop::{CachePolicy, PageFlags, PageProperty},
    vm_space::{Cursor, CursorMut, VmQueriedItem, VmSpace},
};
use crate::arch::mm::{__memcpy_fallible as memcpy_from_kernel, PagingConsts};

/// Virtual addresses.
pub type Vaddr = usize;

/// Sandbox physical addresses, identical to their grant virtual addresses.
pub type Paddr = usize;

/// A physical address encoded in Linux's hardware page tables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HostPaddr(pub(crate) usize);

/// The end of the user-space virtual address range, exclusive.
pub const MAX_USERSPACE_VADDR: Vaddr = 0x0000_8000_0000_0000 - PAGE_SIZE;

/// Returns whether `vaddr` and `len` specify a user-space virtual address range.
pub fn is_in_user_space(vaddr: Vaddr, len: usize) -> bool {
    vaddr.saturating_add(len) <= MAX_USERSPACE_VADDR
}

/// The level of a page table node or a frame.
pub type PagingLevel = u8;

/// A minimal set of constants that determines the paging system.
///
/// Only `BASE_PAGE_SIZE` is read here; the rest are the shape real OSTD gives
/// the trait, and the page-table walk hard-codes the four-level x86-64 one.
#[allow(dead_code)]
pub(crate) trait PagingConstsTrait: Clone + Debug + Send + Sync + 'static {
    /// The smallest page size.
    const BASE_PAGE_SIZE: usize;
    /// The number of levels in the page table.
    const NR_LEVELS: PagingLevel;
    /// The highest level that a PTE can be directly used to translate a VA.
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel;
    /// The size of a PTE.
    const PTE_SIZE: usize;
    /// The address width.
    const ADDRESS_WIDTH: usize;
    /// Whether virtual addresses are sign-extended.
    const VA_SIGN_EXT: bool;
}

/// The page size.
pub const PAGE_SIZE: usize = PagingConsts::BASE_PAGE_SIZE;

/// Addresses in a device's address space.
pub type Daddr = usize;

mod mem_obj;
pub use mem_obj::{HasDaddr, HasPaddr, HasPaddrRange, HasSize, Split};

/// Returns the virtual address of a byte in the grant.
#[inline]
pub(crate) fn paddr_to_vaddr(paddr: Paddr) -> Vaddr {
    paddr
}

/// Returns the sandbox address of a byte in a heap allocation.
#[inline]
pub(crate) fn vaddr_to_paddr(vaddr: Vaddr) -> Paddr {
    vaddr
}

/// Reaches a host page through Linux's direct map.
#[inline]
pub(crate) fn host_paddr_to_vaddr(paddr: HostPaddr) -> Vaddr {
    crate::abi::linear_map_base() + paddr.0
}

/// Canonical upper half on the x86-64 host.
pub const KERNEL_VADDR_RANGE: core::ops::Range<Vaddr> = 0xffff_8000_0000_0000..usize::MAX;
