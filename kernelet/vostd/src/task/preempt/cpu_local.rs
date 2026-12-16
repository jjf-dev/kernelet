// SPDX-License-Identifier: MPL-2.0

//! Guest scheduling and virtual interrupt delivery are independent.
//! Bits 0..30 of `preempt_info` count guards and bit 31 is `!need_preempt`.
//! A tick can request a switch under a guard. Single-instruction updates
//! preserve the request until the guest scheduler can act on it.

use core::arch::asm;

use crate::vcpu;

const NEED_PREEMPT_MASK: u32 = 1 << 31;
const GUARD_COUNT_MASK: u32 = (1 << 31) - 1;

/// The initial value: no guards, no preemption wanted.
pub(crate) const PREEMPT_INFO_INIT: u32 = NEED_PREEMPT_MASK;

#[inline(always)]
fn load() -> u32 {
    if !vcpu::is_up() {
        return PREEMPT_INFO_INIT;
    }
    // SAFETY: This vCPU owns the aligned word. An IRQ can update it between reads.
    unsafe { core::ptr::read_volatile(vcpu::vrec().preempt_info.get()) }
}

macro_rules! one_instruction_rmw {
    ($name:ident, $op:literal) => {
        #[inline(always)]
        fn $name(value: u32) {
            if !vcpu::is_up() {
                return;
            }
            // SAFETY: one aligned read-modify-write of this vCPU's own word.
            unsafe {
                asm!(
                    concat!($op, " dword ptr [{p}], {v:e}"),
                    p = in(reg) vcpu::vrec().preempt_info.get(),
                    v = in(reg) value,
                    options(nostack),
                );
            }
        }
    };
}

one_instruction_rmw!(add_assign, "add");
one_instruction_rmw!(sub_assign, "sub");
one_instruction_rmw!(bitand_assign, "and");
one_instruction_rmw!(bitor_assign, "or");

/// Whether this vCPU's interrupts are masked.
#[inline(always)]
pub(crate) fn irq_is_off() -> bool {
    if !vcpu::is_up() {
        return false;
    }
    // SAFETY: The host sets this flag only when redirecting this carrier.
    unsafe { core::ptr::read_volatile(vcpu::vrec().irq_off.get()) != 0 }
}

/// Clears the mask while the current vCPU is pinned by that mask.
#[inline(always)]
pub(crate) fn unmask_without_delivery() {
    if vcpu::is_up() {
        // Complete all accesses to the protected slot before allowing reentry.
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
        // SAFETY: Interrupts are still masked until this aligned store.
        unsafe { core::ptr::write_volatile(vcpu::vrec().irq_off.get(), 0) }
    }
}

/// Returns whether the current task _should_ be preempted or not.
pub(crate) fn should_preempt() -> bool {
    load() == 0 && !irq_is_off()
}

pub(crate) fn need_preempt() -> bool {
    load() & NEED_PREEMPT_MASK == 0
}

pub(crate) fn set_need_preempt() {
    bitand_assign(!NEED_PREEMPT_MASK);
}

pub(crate) fn clear_need_preempt() {
    bitor_assign(NEED_PREEMPT_MASK);
}

pub(crate) fn get_guard_count() -> u32 {
    load() & GUARD_COUNT_MASK
}

/// Takes a preemption guard.
#[inline(always)]
pub(crate) fn inc_guard_count() {
    add_assign(1);
}

/// Dropping a guard leaves any reschedule request for the next guest
/// scheduling point. Interrupt delivery does not depend on this count.
#[inline(always)]
pub(crate) fn dec_guard_count() {
    debug_assert!(get_guard_count() > 0);
    sub_assign(1);
}

/// Masks this vCPU's interrupts. Called only when they were unmasked.
#[inline(always)]
pub(crate) fn irq_mask() {
    if vcpu::is_up() {
        // SAFETY: An intervening upcall restores the flag and returns to this vCPU.
        unsafe { core::ptr::write_volatile(vcpu::vrec().irq_off.get(), 1) };
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Acquire);
    }
}

/// Masks only the local copy or dispatch operation. Restoring the flag
/// must not recursively dispatch from within the dispatcher or scheduler.
#[inline(always)]
pub(crate) fn with_irqs_masked<R>(operation_fn: impl FnOnce() -> R) -> R {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            unmask_without_delivery();
        }
    }

    if irq_is_off() {
        return operation_fn();
    }
    irq_mask();
    let _restore = Restore;
    operation_fn()
}

/// Drains pending events even when a guest preemption guard is still held.
#[inline(always)]
pub(crate) fn irq_unmask() {
    vcpu::deliver_pending_no_switch();
    unmask_without_delivery();
}
