// SPDX-License-Identifier: MPL-2.0

//! The paging system of x86-64, and what this virtual CPU has activated.

use core::sync::atomic::Ordering;

use crate::{
    abi,
    mm::{Paddr, PagingConstsTrait, PagingLevel},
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

/// Keep the vCPU lookup and any access to its space record together. An
/// upcall can switch spaces and release the previous id for reuse.
fn with_current_space<R>(f: impl FnOnce(u64) -> R) -> R {
    if !vcpu::is_up() {
        return f(0);
    }
    with_irqs_masked(|| {
        // SAFETY: this vCPU cannot run vm_activate while IRQs are masked.
        f(unsafe { core::ptr::read_volatile(vcpu::vrec().space.get()) })
    })
}

pub(crate) fn is_current_space(id: u64) -> bool {
    with_current_space(|current| current == id)
}

pub(crate) fn root_is_active(root: Paddr) -> bool {
    with_current_space(|id| {
        id != 0 && abi::space_rec(id).root_paddr.load(Ordering::Relaxed) as Paddr == root
    })
}
