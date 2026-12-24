// SPDX-License-Identifier: MPL-2.0

//! Kernelet's instrumentation and its one test hook. **Not OSTD API**: no
//! kernel proper of the Asterinas tree calls anything here, and the 100-line
//! kernel does not. The memory test kernel (`mem/`) uses it to take counter
//! deltas around a test, and to delay a cursor in the host so that the
//! range lock's slow path is exercised.

use core::sync::atomic::Ordering;

use crate::mm::{frame, rcu, vm_space};

#[cfg(feature = "track-idle-calls")]
crate::cpu_local_cell! {
    pub(crate) static IDLE_CALLS: u64 = 0;
}

/// Counts entries into the host idle service on this vCPU, including calls
/// that returned immediately. Only the scheduler test kernel tracks them.
#[cfg(feature = "track-idle-calls")]
pub fn idle_calls() -> u64 {
    IDLE_CALLS.load()
}

/// Whether this instruction runs on the local bootstrap or IRQ stack.
pub fn on_irq_stack() -> bool {
    let Some(rec) = crate::vcpu::try_vrec() else {
        return false;
    };
    let sp: usize;
    // SAFETY: only reads the stack pointer at this instruction.
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    rec.irq_stack_top.wrapping_sub(sp) <= rec.irq_stack_size
}

/// A snapshot of the host's counters of the memory paths (the endovisor's
/// `struct klet_mem_stats`), plus vOSTD's own.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemStats {
    /// User faults other than write protection.
    pub faults: u64,
    /// User write protection faults.
    pub mkwrites: u64,
    /// Faults recorded for the kernel proper as a tenant exception.
    pub reported: u64,
    pub maps: u64,
    pub unmaps: u64,
    pub unmapped: u64,
    pub protects: u64,
    pub protected: u64,
    pub flushes: u64,
    pub flush_alls: u64,
    pub waits: u64,
    pub wait_sleeps: u64,
    pub wakes: u64,
    pub spaces: u64,
    /// vOSTD: compare-and-swap retries and slow-path waits of the range lock.
    pub lock_cas_retries: u64,
    pub lock_waits: u64,
    /// vOSTD: grace periods, and those that found a reader to wait for.
    pub grace_periods: u64,
    pub grace_waits: u64,
    /// vOSTD: ownership checks when resolving a host page to a sandbox frame.
    /// Zero unless `track-owner-checks` is enabled. The checks always run.
    pub owner_checks: u64,
    /// vOSTD: dropped spaces pushed on the retire list, and drained from it.
    pub retired: u64,
    pub drained: u64,
    /// vOSTD: frames of the grant allocated now.
    pub frames_in_use: u64,
}

impl MemStats {
    /// `self - before`, field by field (`frames_in_use` is kept as is).
    pub fn since(&self, before: &MemStats) -> MemStats {
        macro_rules! d {
            ($($f:ident),*) => { MemStats { $($f: self.$f.wrapping_sub(before.$f),)* frames_in_use: self.frames_in_use } };
        }
        d!(
            faults,
            mkwrites,
            reported,
            maps,
            unmaps,
            unmapped,
            protects,
            protected,
            flushes,
            flush_alls,
            waits,
            wait_sleeps,
            wakes,
            spaces,
            lock_cas_retries,
            lock_waits,
            grace_periods,
            grace_waits,
            owner_checks,
            retired,
            drained
        )
    }
}

/// Reads every counter.
pub fn mem_stats() -> MemStats {
    let mut m = MemStats::default();
    if let Some(h) = crate::abi::mem_stats() {
        let r = |a: &core::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        m.faults = r(&h.faults);
        m.mkwrites = r(&h.mkwrites);
        m.reported = r(&h.reported);
        m.flushes = r(&h.flushes);
        m.flush_alls = r(&h.flush_alls);
        m.waits = r(&h.waits);
        m.wait_sleeps = r(&h.wait_sleeps);
        m.wakes = r(&h.wakes);
        m.spaces = r(&h.spaces);
    }
    let l = |a: &core::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
    m.maps = l(&vm_space::MAPS);
    m.unmaps = l(&vm_space::UNMAPS);
    m.unmapped = l(&vm_space::UNMAPPED);
    m.protects = l(&vm_space::PROTECTS);
    m.protected = m.protects;
    m.lock_cas_retries = l(&vm_space::LOCK_CAS_RETRIES);
    m.lock_waits = l(&vm_space::LOCK_WAITS);
    m.grace_periods = l(&rcu::GRACE_PERIODS);
    m.grace_waits = l(&rcu::GRACE_WAITS);
    m.owner_checks = l(&frame::meta::OWNER_CHECKS);
    m.retired = l(&vm_space::RETIRED);
    m.drained = l(&vm_space::DRAINED);
    m.frames_in_use = frame::allocator::frames_in_use() as u64;
    m
}

/// The contended-cursor test: each map sleeps in the host for
/// `klet_test_sleep_ms` (needs the endovisor loaded with `klet_test_hooks=1`).
pub fn set_map_test_sleep(on: bool) {
    vm_space::MAP_TEST_SLEEP.store(on, Ordering::Relaxed);
}

/// Returns the time Linux kept the current carrier off CPU in guest kernel code.
/// Hold a guest guard when comparing two samples from the same vCPU.
pub fn stolen_ns() -> u64 {
    if !crate::vcpu::is_up() {
        return 0;
    }
    let _pin = crate::task::disable_preempt();
    // SAFETY: The pin keeps this task on the same vCPU during the lookup.
    // Linux updates the aligned counter before resuming its carrier.
    unsafe { core::ptr::read_volatile(crate::vcpu::vrec().stolen_ns.get()) }
}
