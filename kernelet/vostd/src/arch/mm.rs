// SPDX-License-Identifier: MPL-2.0

//! The paging system of x86-64, and what this virtual CPU has activated.

use core::sync::atomic::Ordering;

#[path = "entry.rs"]
mod entry;
pub(crate) use entry::PageTableEntry;

// The host owns PAT. The endovisor verifies write-back at indices 0 and 4.
mod pat {
    use super::entry::PteFlags;
    use crate::mm::CachePolicy;

    pub(super) fn flags_to_cache_policy(flags: PteFlags) -> CachePolicy {
        assert!(!flags.intersects(PteFlags::NO_CACHE | PteFlags::WRITE_THROUGH));
        CachePolicy::Writeback
    }

    pub(super) fn cache_policy_to_flags(cache: CachePolicy) -> PteFlags {
        assert_eq!(cache, CachePolicy::Writeback);
        PteFlags::empty()
    }
}

use crate::{
    abi,
    mm::{HostPaddr, PagingConstsTrait, PagingLevel},
    task::preempt::cpu_local::with_irqs_masked,
    vcpu,
};

/// The constants of the 4-level x86-64 paging system.
#[derive(Clone, Debug)]
pub(crate) struct PagingConsts {}

impl PagingConstsTrait for PagingConsts {
    const BASE_PAGE_SIZE: usize = 4096;
    const NR_LEVELS: PagingLevel = 4;
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel = 1;
    const PTE_SIZE: usize = 8;
    const ADDRESS_WIDTH: usize = 48;
    const VA_SIGN_EXT: bool = true;
}

/// Keep the vCPU lookup and any access to its space record together.
/// The previous id may be reused after a space switch.
fn with_current_space<R>(inspect_fn: impl FnOnce(u64) -> R) -> R {
    if !vcpu::is_up() {
        return inspect_fn(0);
    }
    with_irqs_masked(|| {
        // This vCPU cannot run vm_activate while IRQs are masked.
        inspect_fn(vcpu::vrec().space.load(Ordering::Relaxed))
    })
}

pub(crate) fn is_current_space(id: u64) -> bool {
    // Callers retain the backend being compared. An IRQ returns to
    // the same vCPU, and there is no scheduling point before the load.
    // Only compare the scalar. Looking up a root by id still needs the
    // masked section above to protect the slot against reuse.
    vcpu::try_vrec().map_or(0, |rec| rec.space.load(Ordering::Relaxed)) == id
}

pub(crate) fn root_is_active(root: HostPaddr) -> bool {
    with_current_space(|id| {
        id != 0 && abi::space_rec(id).root_paddr.load(Ordering::Relaxed) == root.0 as u64
    })
}
