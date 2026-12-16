// SPDX-License-Identifier: MPL-2.0

//! Recoverable user-copy faults delivered to the guest memory manager.

use crate::arch::cpu::context::{CpuException, PageFaultErrorCode, RawPageFaultInfo};

/// Guest memory policy invoked when a kernel copy faults on a guest virtual address.
pub type UserPageFaultHandler = fn(&CpuException) -> Result<(), ()>;
static HANDLER: spin::Once<UserPageFaultHandler> = spin::Once::new();

/// Registers the guest handler once per instance.
pub fn inject_user_page_fault_handler(handler: UserPageFaultHandler) {
    HANDLER.call_once(|| handler);
}

#[derive(Clone, Copy)]
pub(super) enum Access {
    Read,
    Write,
}

pub(super) struct Fault {
    pub root: usize,
    pub address: usize,
    pub present: bool,
    pub access: Access,
}

impl Fault {
    pub(super) fn handle(&self) -> bool {
        let Some(handler) = HANDLER.get() else {
            return false;
        };
        if !crate::arch::mm::root_is_active(self.root) {
            return false;
        }
        let mut flags = PageFaultErrorCode::from_bits_truncate(0);
        if self.present {
            flags = flags | PageFaultErrorCode::PRESENT;
        }
        if matches!(self.access, Access::Write) {
            flags = flags | PageFaultErrorCode::WRITE;
        }
        handler(&CpuException::PageFault(RawPageFaultInfo {
            addr: self.address,
            error_code: flags,
        }))
        .is_ok()
    }
}
