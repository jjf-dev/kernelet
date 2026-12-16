// SPDX-License-Identifier: MPL-2.0

//! CPU-local storage for virtual CPUs.
//!
//! Real OSTD gives each processor a private copy of a CPU-local variable through
//! the `gs` segment, so that access is one instruction. Here `gs` belongs to the
//! host's own per-processor area, and a vCPU is a host task rather than a
//! processor, so vOSTD keeps one slot per virtual CPU in an ordinary array and
//! indexes it by [`CpuId::current_racy`]. The macro surface is real OSTD's.
//!
//! The guest preemption word lives in the vCPU record. Its count and
//! reschedule bit share a word, so each update uses one instruction.

use core::cell::UnsafeCell;

use super::{CpuId, MAX_CPUS};
use crate::util::id_set::Id;

/// One independently initialized value per virtual CPU.
/// A local IRQ guard permits borrowing the current slot. When `T: Sync`,
/// callers can also borrow another CPU's slot with [`Self::get_on_cpu`].
pub struct CpuLocal<T> {
    slots: UnsafeCell<[T; MAX_CPUS]>,
}

// SAFETY: each virtual CPU only ever touches its own slot, and a caller must
// hold a guard that pins it to that virtual CPU.
unsafe impl<T: Send> Sync for CpuLocal<T> {}

impl<T> CpuLocal<T> {
    /// Creates the variable from an array of per-vCPU initial values.
    pub const fn new(slots: [T; MAX_CPUS]) -> Self {
        Self {
            slots: UnsafeCell::new(slots),
        }
    }

    /// Returns this virtual CPU's copy.
    pub fn get_with<'a>(&'a self, guard: &'a crate::irq::DisabledLocalIrqGuard) -> &'a T {
        let index = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: the guard pins the current task to this virtual CPU, so
        // nothing else touches this slot.
        unsafe { &(*self.slots.get())[index] }
    }
}

/// A statically allocated per-vCPU variable.
pub type StaticCpuLocal<T> = CpuLocal<T>;

impl<T: Sync> CpuLocal<T> {
    /// Borrows a slot that can safely be shared across CPUs.
    pub fn get_on_cpu(&self, cpu: CpuId) -> &T {
        // SAFETY: the CPU ID is in bounds and T permits shared access.
        unsafe { &(*self.slots.get())[cpu.as_usize()] }
    }
}

/// One copyable value per virtual CPU.
pub struct CpuLocalCell<T: Copy> {
    slots: UnsafeCell<[T; MAX_CPUS]>,
}

// SAFETY: as for `CpuLocal`.
unsafe impl<T: Copy + Send> Sync for CpuLocalCell<T> {}

impl<T: Copy> CpuLocalCell<T> {
    /// Creates the variable with `init` on every virtual CPU.
    pub const fn new(init: T) -> Self {
        Self {
            slots: UnsafeCell::new([init; MAX_CPUS]),
        }
    }

    #[inline(always)]
    fn with_slot<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        // A generic copy can span several instructions. Exclude local IRQ
        // handlers as well as guest migration until the copy is complete.
        crate::task::preempt::cpu_local::with_irqs_masked(|| {
            let index = CpuId::current_racy().as_usize();
            // SAFETY: This vCPU owns the slot and cannot be reentered.
            f(unsafe { (self.slots.get() as *mut T).add(index) })
        })
    }

    /// Reads this virtual CPU's copy.
    pub fn load(&self) -> T {
        // SAFETY: only the pinned caller can access this slot.
        self.with_slot(|slot| unsafe { slot.read() })
    }

    /// Writes this virtual CPU's copy.
    pub fn store(&self, value: T) {
        // SAFETY: only the pinned caller can access this slot.
        self.with_slot(|slot| unsafe { slot.write(value) });
    }

    /// Reads the current slot under a guard already held by the caller.
    pub(crate) fn load_with(&self, guard: &crate::irq::DisabledLocalIrqGuard) -> T {
        let cpu = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: the guard pins the caller and excludes local interrupt handlers.
        unsafe { (*self.slots.get())[cpu] }
    }

    /// Writes the current slot under a guard already held by the caller.
    pub(crate) fn store_with(&self, guard: &crate::irq::DisabledLocalIrqGuard, value: T) {
        let cpu = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: the guard pins the caller and excludes local interrupt handlers.
        unsafe { (*self.slots.get())[cpu] = value };
    }

    fn update(&self, f: impl FnOnce(T) -> T) {
        let guard = crate::irq::disable_local();
        self.store_with(&guard, f(self.load_with(&guard)));
    }

    /// Adds to the current vCPU's value.
    pub fn add_assign(&self, rhs: T)
    where
        T: core::ops::Add<Output = T>,
    {
        self.update(|value| value + rhs);
    }

    /// Subtracts from the current vCPU's value.
    pub fn sub_assign(&self, rhs: T)
    where
        T: core::ops::Sub<Output = T>,
    {
        self.update(|value| value - rhs);
    }

    /// Sets bits in the current vCPU's value.
    pub fn bitor_assign(&self, rhs: T)
    where
        T: core::ops::BitOr<Output = T>,
    {
        self.update(|value| value | rhs);
    }
}

/// Declares CPU-local variables reached through a pinning guard.
///
/// Each vCPU gets an independent evaluation of the initializer.
#[macro_export]
macro_rules! cpu_local {
    ($( $(#[$attr:meta])* $vis:vis static $name:ident : $t:ty = $init:expr; )*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::cpu::local::CpuLocal<$t> =
                $crate::cpu::local::CpuLocal::new(
                    [const { $init }; $crate::cpu::MAX_CPUS]
                );
        )*
    };
}

/// Declares copyable CPU-local values.
#[macro_export]
macro_rules! cpu_local_cell {
    ($( $(#[$attr:meta])* $vis:vis static $name:ident : $t:ty = $init:expr; )*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::cpu::local::CpuLocalCell<$t> =
                $crate::cpu::local::CpuLocalCell::new($init);
        )*
    };
}
