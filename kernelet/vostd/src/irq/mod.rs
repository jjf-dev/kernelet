// SPDX-License-Identifier: MPL-2.0

//! Local interrupt control, and where in the machine we are.
//!
//! A kernelet cannot disable the host processor's interrupts, and must not: the
//! host's timer, its IPIs and its device interrupts are none of the sandbox's
//! business. A separate flag in the vCPU record masks virtual interrupt
//! delivery. Both kinds of guard pin a guest task to its vCPU. Only an
//! IRQ guard excludes virtual interrupt handlers.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{sync::GuardTransfer, task::atomic_mode::InAtomicMode, util::id_set::Id};

/// Disables this virtual CPU's interrupts.
///
/// Returns a guard that re-enables them when dropped, correctly when nested.
#[track_caller]
pub fn disable_local() -> DisabledLocalIrqGuard {
    DisabledLocalIrqGuard::new()
}

/// Diagnostics: who last masked each vCPU's interrupts.
pub(crate) static LAST_MASK: [core::sync::atomic::AtomicPtr<core::panic::Location<'static>>;
    crate::cpu::MAX_CPUS] =
    [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) }; crate::cpu::MAX_CPUS];

pub(crate) fn last_mask() -> Option<&'static core::panic::Location<'static>> {
    let v = crate::cpu::CpuId::current_racy().as_usize();
    let p = LAST_MASK[v].load(Ordering::Relaxed);
    // SAFETY: only `&'static Location`s are stored.
    if p.is_null() {
        None
    } else {
        Some(unsafe { &*p })
    }
}

/// A guard for disabled virtual interrupts.
#[clippy::has_significant_drop]
#[must_use]
#[derive(Debug)]
pub struct DisabledLocalIrqGuard {
    _private: (),
}

impl !Send for DisabledLocalIrqGuard {}
impl !Sync for DisabledLocalIrqGuard {}

// The low bit records whether the outermost guard masked an enabled vCPU.
// The remaining bits count live guards, including guards transferred across a switch.
const RESTORE_ENABLED: usize = 1;
const GUARD_HOLD: usize = 1 << 1;
static MASK_STATE: [AtomicUsize; crate::cpu::MAX_CPUS] =
    [const { AtomicUsize::new(0) }; crate::cpu::MAX_CPUS];

pub(crate) fn has_local_guard() -> bool {
    MASK_STATE[crate::cpu::CpuId::current_racy().as_usize()].load(Ordering::Relaxed) >= GUARD_HOLD
}

// SAFETY: every live guard contributes a hold on this vCPU's interrupt mask.
unsafe impl InAtomicMode for DisabledLocalIrqGuard {}

impl DisabledLocalIrqGuard {
    #[track_caller]
    fn new() -> Self {
        let enabled = crate::arch::irq::is_local_enabled();
        if enabled {
            crate::arch::irq::disable_local();
        }
        let v = crate::cpu::CpuId::current_racy().as_usize();
        MASK_STATE[v].fetch_add(GUARD_HOLD + usize::from(enabled), Ordering::Relaxed);
        if enabled {
            LAST_MASK[v].store(
                core::panic::Location::caller() as *const _ as *mut _,
                Ordering::Relaxed,
            );
        }
        Self { _private: () }
    }

    /// Takes ownership of the guard forgotten by the scheduler on this vCPU.
    ///
    /// # Safety
    ///
    /// Exactly one live guard must have been transferred through the context switch.
    pub(crate) unsafe fn from_switch() -> Self {
        Self { _private: () }
    }
}

impl GuardTransfer for DisabledLocalIrqGuard {
    fn transfer_to(&mut self) -> Self {
        Self::new()
    }
}

impl Drop for DisabledLocalIrqGuard {
    fn drop(&mut self) {
        let state = &MASK_STATE[crate::cpu::CpuId::current_racy().as_usize()];
        if state.fetch_sub(GUARD_HOLD, Ordering::Relaxed) == GUARD_HOLD | RESTORE_ENABLED {
            state.store(0, Ordering::Relaxed);
            crate::arch::irq::enable_local();
        }
    }
}

mod level;
pub use level::InterruptLevel;

pub(crate) fn enter(f: impl FnOnce(), privilege: crate::cpu::PrivilegeLevel) {
    level::enter(f, privilege);
}

type BottomHalf = fn(DisabledLocalIrqGuard, u8) -> DisabledLocalIrqGuard;
static BOTTOM_HALF: spin::Once<BottomHalf> = spin::Once::new();

// The guest software interrupt dispatcher uses the x86 timer vector for ticks.
const TIMER_VECTOR: u8 = 0x20;

/// Installs the instance-wide timer bottom half for every vCPU.
/// The first registration supplies the handler for the lifetime of the instance.
pub fn register_bottom_half_handler_l1(handler_fn: BottomHalf) {
    BOTTOM_HALF.call_once(|| handler_fn);
}

/// Ignores the second-level bottom-half callback.
/// The endovisor serializes virtual interrupts on each vCPU.
pub fn register_bottom_half_handler_l2(_handler_fn: fn(u8)) {}

pub(crate) fn finish_tick() {
    if let Some(handler_fn) = BOTTOM_HALF.get() {
        drop(handler_fn(disable_local(), TIMER_VECTOR));
    }
}
