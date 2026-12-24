// SPDX-License-Identifier: MPL-2.0

//! One metadata slot per grant page, including the pages occupied by the slots.

use core::{
    cell::UnsafeCell,
    mem::{MaybeUninit, offset_of},
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

pub(super) use super::metadata::get_slot;
pub use super::metadata::{AnyFrameMeta, GetFrameError};
use super::{MAX_PADDR, MIN_PADDR, allocator};
pub use crate::impl_frame_meta_for;
use crate::{
    abi::BootArgs,
    mm::{HostPaddr, PAGE_SIZE, Paddr, Vaddr},
};

/// Bytes available for type-specific metadata, including intrusive links.
pub const FRAME_METADATA_MAX_SIZE: usize = 40;
/// Maximum alignment of a metadata value.
pub const FRAME_METADATA_MAX_ALIGN: usize = 64;

pub(super) type ListId = u32;
pub(super) type AtomicListId = AtomicU32;
pub(super) const REF_COUNT_UNUSED: u32 = u32::MAX;
pub(super) const REF_COUNT_UNIQUE: u32 = u32::MAX - 1;
pub(super) const REF_COUNT_MAX: u32 = i32::MAX as u32;

// Mirrors struct klet_meta_slot. The endovisor owns the last word and
// never changes it while any carrier can still execute the image.
#[repr(C, align(64))]
pub(in crate::mm) struct MetaSlot {
    pub(super) storage: UnsafeCell<MaybeUninit<[u8; FRAME_METADATA_MAX_SIZE]>>,
    pub(super) ref_count: AtomicU32,
    pub(super) in_list: AtomicListId,
    pub(super) vtable_ptr: UnsafeCell<MaybeUninit<core::ptr::DynMetadata<dyn AnyFrameMeta>>>,
    page: Vaddr,
}

const _: () = {
    assert!(size_of::<MetaSlot>() == 64);
    assert!(offset_of!(MetaSlot, storage) == 0);
    assert!(offset_of!(MetaSlot, ref_count) == 40);
    assert!(offset_of!(MetaSlot, in_list) == 44);
    assert!(offset_of!(MetaSlot, vtable_ptr) == 48);
    assert!(offset_of!(MetaSlot, page) == 56);
};

impl MetaSlot {
    pub(super) fn reference_count(&self) -> u64 {
        let count = self.ref_count.load(Ordering::Relaxed);
        debug_assert!(count < REF_COUNT_MAX);
        count.into()
    }
}

struct Grant {
    base: Vaddr,
    vmemmap: Vaddr,
    page_stride: usize,
}

static GRANT: spin::Once<Grant> = spin::Once::new();
pub(crate) static OWNER_CHECKS: AtomicU64 = AtomicU64::new(0);

fn grant() -> &'static Grant {
    GRANT.get().expect("grant not initialized")
}

/// Installs the metadata array and gives only data pages to the allocator.
///
/// # Safety
///
/// Call once on vCPU 0 before any allocation.
/// The endovisor must supply zeroed, exclusively owned pages with stable
/// descriptor links and keep the grant mapped for the lifetime of the image.
pub(crate) unsafe fn init(args: &BootArgs) {
    let base = args.grant_base as usize;
    let len = args.grant_len as usize;
    let end = base.checked_add(len).expect("grant address overflow");
    assert!(base != 0 && base.is_multiple_of(PAGE_SIZE));
    assert!(len.is_multiple_of(PAGE_SIZE));
    let count = len / PAGE_SIZE;
    let reserved = (count * size_of::<MetaSlot>()).next_multiple_of(PAGE_SIZE);
    assert!(reserved < len);
    let page_stride = args.sizeof_struct_page as usize;
    assert!(page_stride >= BACK_PTR_OFFSET + size_of::<Vaddr>());
    assert!(page_stride.is_multiple_of(align_of::<Vaddr>()));
    GRANT.call_once(|| Grant {
        base,
        vmemmap: args.vmemmap_base as usize,
        page_stride,
    });

    // The host has zeroed in_list and initialized page. The other private
    // fields may remain uninitialized until the frame is first acquired.
    for i in reserved / PAGE_SIZE..count {
        // SAFETY: All slots lie in the reserved prefix and no other CPU
        // can access them yet. The prefix itself stays inaccessible to get_slot.
        let slot = unsafe { &*(base as *const MetaSlot).add(i) };
        slot.ref_count.store(REF_COUNT_UNUSED, Ordering::Relaxed);
    }
    MIN_PADDR.store(base + reserved, Ordering::Relaxed);
    MAX_PADDR.store(end, Ordering::Relaxed);
    allocator::get_global_frame_allocator().add_free_memory(base + reserved, len - reserved);
}

pub(super) mod mapping {
    use super::{MetaSlot, grant};
    use crate::mm::{Paddr, PagingConstsTrait, Vaddr};

    pub(in crate::mm::frame) fn frame_to_meta<C: PagingConstsTrait>(paddr: Paddr) -> Vaddr {
        let base = grant().base;
        base + (paddr - base) / C::BASE_PAGE_SIZE * size_of::<MetaSlot>()
    }

    pub(in crate::mm::frame) fn meta_to_frame<C: PagingConstsTrait>(vaddr: Vaddr) -> Paddr {
        let base = grant().base;
        base + (vaddr - base) / size_of::<MetaSlot>() * C::BASE_PAGE_SIZE
    }
}

/// Returns the host address of a live frame within the grant.
pub(in crate::mm) fn to_host(paddr: Paddr) -> HostPaddr {
    let grant = grant();
    let slot = get_slot(paddr).expect("mapping outside the data pages");
    let offset = slot
        .page
        .checked_sub(grant.vmemmap)
        .expect("invalid Linux page");
    // The usual 64-byte struct page needs only a mask and a shift.
    // Accept larger and non-power-of-two layouts supplied by Linux too.
    let stride = grant.page_stride;
    let pfn = if stride.is_power_of_two() {
        assert_eq!(offset & (stride - 1), 0);
        offset >> stride.trailing_zeros()
    } else {
        assert!(offset.is_multiple_of(stride));
        offset / stride
    };
    HostPaddr(pfn * PAGE_SIZE)
}

// The endovisor statically checks offsetof(struct page, __folio_index).
const BACK_PTR_OFFSET: usize = 32;

/// Recovers a sandbox address from a live grant frame.
///
/// # Safety
///
/// The caller must hold the mapping stable or protect the frame with a
/// read-side guard. Only frames from this grant have a valid descriptor
/// with a back pointer owned by this sandbox.
pub(in crate::mm) unsafe fn from_host(host: HostPaddr) -> Paddr {
    let grant = grant();
    let page = grant.vmemmap + host.0 / PAGE_SIZE * grant.page_stride;
    // SAFETY: The caller guarantees a live descriptor and the host owns
    // this word exclusively from grant initialization through teardown.
    let back = unsafe { *((page + BACK_PTR_OFFSET) as *const Vaddr) };
    let offset = back
        .checked_sub(grant.base)
        .expect("invalid grant back pointer");
    assert!(offset.is_multiple_of(size_of::<MetaSlot>()));
    let index = offset / size_of::<MetaSlot>();
    assert!(index < (super::max_paddr() - grant.base) / PAGE_SIZE);
    let paddr = grant.base + index * PAGE_SIZE;
    let slot = get_slot(paddr).expect("leaf maps reserved metadata");
    assert_eq!(slot.page, page, "inconsistent grant links");
    assert!((1..REF_COUNT_MAX).contains(&slot.ref_count.load(Ordering::Acquire)));
    #[cfg(feature = "track-owner-checks")]
    OWNER_CHECKS.fetch_add(1, Ordering::Relaxed);
    paddr
}
