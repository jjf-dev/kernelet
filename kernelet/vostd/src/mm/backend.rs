// SPDX-License-Identifier: MPL-2.0

//! The endovisor creates and switches delegated Linux address spaces.
//! vOSTD owns the hardware user entries and requests synchronous invalidation.
//!
//! A host memory service can sleep while the caller retains its guest spin
//! locks and preemption guards. Sleeping memory services require virtual
//! interrupts to be enabled.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::{HostPaddr, Vaddr};
use crate::{
    abi,
    abi::svc,
    sync::{RwLock, r2},
};

/// Every sleeping service's stub: the sleeping contract's assertion, and then
/// a drain point for the retire list if the caller holds no guard (see
/// [`crate::mm::vm_space::retire`]).
#[inline]
#[track_caller]
fn sleeping(name: &str) {
    r2::assert_irqs_enabled(name);
    crate::mm::vm_space::retire::drain_if_safe();
}

/// One Linux-native address space: its id and its shared record.
pub(crate) struct Backend {
    id: u64,
    rec: &'static abi::SpaceRec,
    // Hold shared while publishing links or walking holes under a cursor.
    // Exclusive removal prevents a publisher from linking into a detached table.
    pub(super) tables: RwLock<()>,
    // Exact when the full address range is reserved for teardown.
    pub(super) mapped: AtomicUsize,
}

impl core::fmt::Debug for Backend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Space({})", self.id)
    }
}

impl Backend {
    /// `vm_create`: a delegated Linux address space.
    pub(crate) fn new() -> Self {
        sleeping("vm_create");
        // SAFETY: the service makes a Linux address space and touches nothing
        // of the kernelet's.
        let id = unsafe { (svc().vm_create)() };
        assert!(id > 0, "vm_create failed with {}", id);
        Self {
            id: id as u64,
            rec: abi::space_rec(id as u64),
            tables: RwLock::new(()),
            mapped: AtomicUsize::new(0),
        }
    }

    /// The physical address of the hardware page table root.
    #[inline]
    pub(crate) fn root(&self) -> HostPaddr {
        HostPaddr(self.rec.root_paddr.load(Ordering::Relaxed) as usize)
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        crate::arch::mm::is_current_space(self.id)
    }

    /// The range lock's words, in the space's shared record.
    pub(crate) fn words(&self) -> &[AtomicU64; abi::SPACE_LOCK_WORDS] {
        &self.rec.lock
    }

    pub(super) fn test_map_delay(&self) {
        sleeping("test_map_delay");
        // SAFETY: This service takes no arguments and can only delay the carrier.
        unsafe { (svc().test_map_delay)() };
    }

    /// `len == usize::MAX`: everything. Never sleeps.
    pub(crate) fn flush(&self, va: Vaddr, len: usize) {
        Self::flush_space(self.id, va, len);
    }

    /// Resolve the target inside the service, where a guest IRQ cannot
    /// replace the active space between selecting it and taking a reference.
    pub(crate) fn flush_current(va: Vaddr, len: usize) {
        Self::flush_space(abi::KLET_SPACE_CURRENT, va, len);
    }

    fn flush_space(space: u64, va: Vaddr, len: usize) {
        let len = if len == usize::MAX {
            u64::MAX
        } else {
            len as u64
        };
        // SAFETY: a TLB flush of this kernelet's space.
        let r = unsafe { (svc().vm_flush)(space, va as u64, len) };
        assert!(r == 0, "vm_flush failed with {}", r);
    }

    /// Makes this the space the current virtual CPU's carrier adopts on its
    /// way to user mode. Never sleeps.
    pub(crate) fn activate(&self) {
        // SAFETY: records the vCPU's current space.
        let r = unsafe { (svc().vm_activate)(self.id) };
        assert!(r == 0, "vm_activate failed with {}", r);
    }

    /// The range lock's slow path: returns when word `stripe` may have
    /// changed.
    pub(crate) fn wait(&self, stripe: usize, expected: u64) {
        sleeping("vm_wait");
        // SAFETY: names a word of this space's record by index.
        let r = unsafe { (svc().vm_wait)(self.id, stripe as u32, expected) };
        assert!(r == 0, "vm_wait failed with {}", r);
    }

    /// Wakes the waiters of word `stripe`. Never sleeps.
    pub(crate) fn wake(&self, stripe: usize) {
        // SAFETY: as above.
        let r = unsafe { (svc().vm_wake)(self.id, stripe as u32) };
        assert!(r == 0, "vm_wake failed with {}", r);
    }

    /// `vm_destroy`: gives the endovisor's reference on the address space back.
    pub(crate) fn destroy(self) {
        sleeping("vm_destroy");
        // SAFETY: the space has no cursor, no mapping and no frame left.
        let r = unsafe { (svc().vm_destroy)(self.id) };
        assert!(r == 0, "vm_destroy failed with {}", r);
    }
}
