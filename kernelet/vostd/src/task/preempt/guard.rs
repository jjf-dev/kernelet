// SPDX-License-Identifier: MPL-2.0

//! A guest preemption guard keeps a task on its virtual CPU.

use crate::{sync::GuardTransfer, task::atomic_mode::InAtomicMode};

/// A guard for disabled preemption.
#[clippy::has_significant_drop]
#[must_use]
#[derive(Debug)]
pub struct DisabledPreemptGuard {
    _private: (),
}

impl !Send for DisabledPreemptGuard {}
impl !Sync for DisabledPreemptGuard {}

// SAFETY: The guest scheduler cannot switch tasks while the depth is nonzero.
unsafe impl InAtomicMode for DisabledPreemptGuard {}

impl GuardTransfer for DisabledPreemptGuard {
    fn transfer_to(&mut self) -> Self {
        disable_preempt()
    }
}

impl Drop for DisabledPreemptGuard {
    fn drop(&mut self) {
        super::cpu_local::dec_guard_count();
    }
}

/// Prevents guest task switches while allowing unmasked virtual interrupts.
/// Linux may still preempt or migrate the carrier.
pub fn disable_preempt() -> DisabledPreemptGuard {
    super::cpu_local::inc_guard_count();
    DisabledPreemptGuard { _private: () }
}
