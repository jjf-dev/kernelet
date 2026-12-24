// SPDX-License-Identifier: MPL-2.0

//! The image ABI: the only thing that couples the kernelet image to a host.
//!
//! Six `#[repr(C)]` structures, mirrored by `endovisor/kernelet.h`:
//!
//! - [`BootArgs`], what the endovisor tells the kernelet about the machine it
//!   was given;
//! - [`Services`], the host functions the kernelet may call;
//! - [`EntryTable`], the kernelet functions the host may call, exported as the
//!   single symbol `kernelet_entry_table`;
//! - [`VcpuRec`], the record per virtual CPU that both sides write;
//! - [`SpaceRec`], one per address space: its root and its range-lock words;
//! - [`MemStats`], counters of the host's memory paths, for the tests.
//!
//! vOSTD calls no Linux symbol.
//! Everything it needs from the host arrives through [`Services`] and the boot arguments.
//! A GS displacement in [`BootArgs`] lets vOSTD find its [`VcpuRec`] without a service call.

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

/// The interface version shared by the endovisor UAPI and the image ABI.
pub const KLET_VERSION: u64 = include!(concat!(env!("OUT_DIR"), "/klet_version.rs"));

/// The guest execution region responsible for returning a time slice grant.
///
/// The low bit of a nonzero grant identifies its return point.
#[repr(u64)]
pub(crate) enum GrantKind {
    Guard = 0,
    Dispatch = 1,
}

impl GrantKind {
    pub(crate) fn matches(self, grant: u64) -> bool {
        const KIND_MASK: u64 = 1;
        grant != 0 && grant & KIND_MASK == self as u64
    }
}

const KLET_BOOT_STABLE_TSC: u32 = 1 << 0;
const KLET_BOOT_FOUR_LEVEL_PT: u32 = 1 << 1;
const KLET_BOOT_AGENT_XFER: u32 = 1 << 2;
const KLET_BOOT_FLUSH_CURRENT: u32 = 1 << 3;
const KLET_BOOT_IRQ_STACK: u32 = 1 << 4;
const KLET_BOOT_DEFER_TLS: u32 = 1 << 5;
const KLET_BOOT_NO_PKU: u32 = 1 << 6;
const KLET_BOOT_SYSCALL_FRAME: u32 = 1 << 7;
const KLET_BOOT_FIXED_GRANT: u32 = 1 << 8;
const KLET_BOOT_DELEGATED_MM: u32 = 1 << 9;

/// Only for vm_flush. No active space means there is nothing to flush.
pub(crate) const KLET_SPACE_CURRENT: u64 = u64::MAX;

// Return values of the user_run service.
pub(crate) const KLET_RUN_SYSCALL: u64 = 0;
pub(crate) const KLET_RUN_EXCEPTION: u64 = 1;
pub(crate) const KLET_RUN_USER_EVENT: u64 = 2;
pub(crate) const KLET_RUN_KERNEL_EVENT: u64 = 3;

/// What the endovisor tells the kernelet about the machine it was given.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BootArgs {
    /// Must equal [`KLET_VERSION`].
    pub abi_version: u64,
    /// First sandbox physical address, also the base of the metadata array.
    pub grant_base: u64,
    /// The length of the grant in bytes.
    pub grant_len: u64,
    /// Address of Linux's descriptor for host PFN zero.
    pub vmemmap_base: u64,
    /// Stride of the host's `struct page` array, in bytes.
    pub sizeof_struct_page: u64,
    /// The base of the host's linear (direct) map: `vaddr = base + paddr`.
    pub linear_map_base: u64,
    /// The number of virtual CPUs the sandbox has.
    pub nr_vcpus: u64,
    /// Displacement of the current vCPU record pointer from Linux's kernel GS base.
    pub gs_vrec: u64,
    /// The size in bytes of a floating-point save area.
    pub fpu_area_size: u64,
    /// The alignment a floating-point save area must have.
    pub fpu_area_align: u64,
    /// The cycle counter's frequency in kHz, or 0 if the host has no invariant
    /// counter to offer.
    pub tsc_khz: u64,
    /// The sandbox's command line, from KLET_CREATE: what a bootloader's
    /// kernel command line is to a machine.
    pub cmdline_ptr: u64,
    pub cmdline_len: u64,
    /// The bounds of this image's text, as the host sees them. The upcall stub
    /// range-checks the interrupted instruction pointer against them before
    /// returning to it.
    pub image_text_lo: u64,
    pub image_text_hi: u64,
    /// The endovisor's array of [`SpaceRec`], one per space slot.
    pub space_recs: u64,
    /// How many records the array has.
    pub nr_space_recs: u64,
    /// The endovisor's [`MemStats`]: counters of the memory paths, for tests.
    pub mem_stats: u64,
    /// 4, or 5 if the host runs five-level paging: the depth vOSTD's lockless
    /// walk must follow.
    pub pgtable_levels: u64,
    /// Address and byte length of the immutable per-instance cpio snapshot.
    pub initramfs_ptr: u64,
    pub initramfs_len: u64,
    /// Nanoseconds since the Unix epoch at sandbox boot.
    pub realtime_ns: u64,
    /// TSC value sampled with the host wall clock.
    pub realtime_tsc: u64,
    /// Seed from the host cryptographic RNG, fresh for this instance.
    pub rng_seed: [u8; 32],
}

/// The range lock's words per space.
pub const SPACE_LOCK_WORDS: usize = 16;

/// One space's shared record. Mirrors `struct klet_space_rec`.
#[repr(C)]
pub struct SpaceRec {
    /// The physical address of the space's hardware page table root.
    pub root_paddr: AtomicU64,
    /// Bumped by every `vm_create` of this slot.
    pub r#gen: AtomicU64,
    /// The range lock's words: the kernelet's, written with compare-and-swap.
    /// Writer bit 63, waiters bit 62, writer-waiting bit 61, the reader count
    /// below.
    pub lock: [AtomicU64; SPACE_LOCK_WORDS],
}

/// Counters of the host's memory paths. Mirrors `struct klet_mem_stats`. They
/// are instrumentation for the tests, read through [`crate::klet`], and no part
/// of the design: a kernel proper never needs them.
#[repr(C)]
#[derive(Debug)]
pub struct MemStats {
    pub faults: AtomicU64,
    pub mkwrites: AtomicU64,
    pub reported: AtomicU64,
    pub flushes: AtomicU64,
    pub flush_alls: AtomicU64,
    pub waits: AtomicU64,
    pub wait_sleeps: AtomicU64,
    pub wakes: AtomicU64,
    pub spaces: AtomicU64,
}

/// The host functions the kernelet may call.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Services {
    /// Must equal [`KLET_VERSION`].
    pub abi_version: u64,
    /// Writes one line of the kernel log: vOSTD's own lines. No trailing
    /// newline.
    pub log_write: unsafe extern "C" fn(ptr: *const u8, len: u64),
    /// Jump target for user entry. Never call this as a Rust or C function.
    /// RDI holds the raw context and RSI the continuation on the guest stack.
    /// The continuation receives the reason in RAX.
    ///
    /// Returns 0 for a system call, 1 for an exception (with `trap_num`,
    /// `error_code` and `fault_addr` filled in), 2 for an interrupt of guest
    /// userspace, or 3 for one pending during guest kernel preparation.
    pub user_run: unsafe extern "C" fn() -> !,
    /// Creates a delegated Linux mm. Returns a positive id or a negated error. Sleeps.
    pub vm_create: unsafe extern "C" fn() -> i64,
    /// Drops the endovisor's reference on the space. Sleeps.
    pub vm_destroy: unsafe extern "C" fn(space: u64) -> i64,
    /// Records the vCPU's current space (0: none), which the carrier adopts on
    /// its way to user mode. Never sleeps.
    pub vm_activate: unsafe extern "C" fn(space: u64) -> i64,
    /// Delays a cursor for contention tests only. May sleep.
    pub test_map_delay: unsafe extern "C" fn(),
    /// Flushes a range (`len == u64::MAX`: everything) on every processor in
    /// the space's CPU mask, synchronously. Never sleeps.
    pub vm_flush: unsafe extern "C" fn(space: u64, va: u64, len: u64) -> i64,
    /// The range lock's slow path: sleeps unless lock word `stripe` of the
    /// space's record no longer holds `expected`. On a kill it does not return.
    pub vm_wait: unsafe extern "C" fn(space: u64, stripe: u32, expected: u64) -> i64,
    /// Wakes every carrier waiting on the space's lock words. Never sleeps.
    pub vm_wake: unsafe extern "C" fn(space: u64, stripe: u32) -> i64,
    /// Takes a kernelet stack out of the sandbox's pool and returns its lowest
    /// address, or 0. Its size in bytes is in [`VcpuRec::task_stack_size`].
    pub kstack_alloc: unsafe extern "C" fn() -> u64,
    /// Frees a kernelet stack from [`Services::kstack_alloc`].
    pub kstack_free: unsafe extern "C" fn(base: u64),
    /// Starts virtual CPU `id`, which enters the image at `vcpu_entry`.
    pub vcpu_boot: unsafe extern "C" fn(id: u64),
    /// Makes virtual CPU `id` take a KICK virtual interrupt as soon as it can.
    pub vcpu_kick: unsafe extern "C" fn(id: u64),
    /// Sleeps until this vCPU has a pending virtual interrupt, `deadline_ns`
    /// nanoseconds pass (0 means no deadline), or the sandbox is dying.
    pub vcpu_idle: unsafe extern "C" fn(deadline_ns: u64),
    /// Called by a spin lock that has spun for a long time: the holder may be
    /// a vCPU the host has descheduled.
    pub vcpu_on_spin: unsafe extern "C" fn(),
    /// Saves this host task's live floating-point registers into `area`.
    pub fpu_save: unsafe extern "C" fn(area: *mut u8, len: u64),
    /// Loads `area` into this host task's floating-point registers.
    pub fpu_load: unsafe extern "C" fn(area: *const u8, len: u64),
    /// Stops the instance. Never returns.
    pub stop: unsafe extern "C" fn(code: u64) -> !,
    /// Writes console bytes, including any caller-supplied newline.
    /// [`Services::log_write`] writes newline-delimited kernel log records.
    pub console_write: unsafe extern "C" fn(ptr: *const u8, len: u64),
    /// Takes one console input byte, or returns `-EAGAIN` if none is queued.
    pub console_read_byte: unsafe extern "C" fn() -> i64,
    /// Transfers bytes on one of the managed sandbox's nonblocking agent sockets.
    pub agent_xfer: unsafe extern "C" fn(u64, u64, *mut u8, u64) -> i64,
    /// Ends a matching carrier grant.
    ///
    /// A stale identifier has no effect.
    pub slice_yield: unsafe extern "C" fn(u64),
    /// Snapshots both live TLS bases with virtual interrupts masked.
    ///
    /// Returns the FS base and stores the GS base in [`VcpuRec::tls_gs`].
    pub(crate) tls_base: unsafe extern "C" fn() -> u64,
}

/// The kernelet functions the host may call.
#[repr(C)]
pub struct EntryTable {
    /// Must equal [`KLET_VERSION`].
    pub abi_version: u64,
    /// Initialises the instance and runs `__ostd_main`, on virtual CPU 0.
    pub kernelet_entry: unsafe extern "C" fn(boot: *const BootArgs, svc: *const Services),
    /// The entry point of virtual CPU `id` (OSTD's application-processor entry).
    pub vcpu_entry: unsafe extern "C" fn(id: u64),
    /// The virtual-interrupt stub. The endovisor points an interrupted
    /// instruction pointer here; the stub is never called.
    pub virq_entry: unsafe extern "C" fn(),
    /// Maximum vCPU count supported by this image.
    pub max_vcpus: u32,
    /// Host facilities required by this image. Bit zero requests a stable TSC.
    pub boot_requirements: u32,
    /// Bounds of the relocated template copied into each carrier.
    pub cpu_local_start: *const u8,
    /// The template ends here, followed by its alignment as a little-endian `u32`.
    pub cpu_local_end: *const u8,
}

// SAFETY: the table is read-only after link time and contains only function
// pointers, template bounds and integers.
unsafe impl Sync for EntryTable {}

/// One virtual CPU's record, embedded in its carrier.
///
/// Any host CPU can post a pending interrupt. Only the guest running on
/// this vCPU updates its preemption word after initialization.
#[repr(C, align(64))]
pub struct VcpuRec {
    /// This vCPU's index.
    pub vcpu_id: u32,
    /// How many vCPUs the sandbox has.
    pub nr_vcpus: u32,
    /// One batch of virtual interrupt handlers is active.
    pub(crate) dispatch: AtomicU32,
    /// OSTD's preemption word: bits 0..30 are the guard count, including spin
    /// locks, bit 31 is `!need_preempt`. A guard does *not* mask this vCPU's
    /// interrupts, exactly as a preemption guard on bare metal does not mask the
    /// processor's: it only forbids the task switch.
    pub preempt_info: UnsafeCell<u32>,
    /// Bit 31 masks delivery explicitly at startup and during upcalls.
    /// Bits 0..30 count outstanding local IRQ guards.
    /// Any nonzero value keeps virtual interrupts masked on this vCPU.
    pub irq_off: UnsafeCell<u32>,
    /// Set when the latest user bases still belong to the carrier.
    pub(crate) tls_live: AtomicU32,
    /// Where the endovisor interrupted the kernelet, for `virq_entry`.
    pub virq_ip: UnsafeCell<u64>,
    /// The address space this vCPU has activated: a space id, or 0 for none.
    /// Written by `vm_activate`, read by the endovisor when the carrier goes to
    /// user mode, to know which Linux address space to adopt.
    pub space: AtomicU64,
    /// The low bound of the kernelet stack the current OSTD task is on, written
    /// by vOSTD at every task switch. The endovisor will not push an upcall onto
    /// a stack with too little room left.
    pub stack_limit: UnsafeCell<u64>,
    /// A host-issued grant, or zero when inactive.
    ///
    /// Bit zero selects the IRQ dispatch or guard that may return it.
    pub(crate) grant: AtomicU64,
    /// Where an IRQ guard last changed this vCPU from unmasked to masked.
    pub(crate) last_irq_mask: core::sync::atomic::AtomicPtr<core::panic::Location<'static>>,
    /// Remote senders post interrupts on a separate cache line.
    pub pending: AtomicU32,
    /// Undelivered hardware timer samples taken outside guest userspace.
    pub kernel_ticks: AtomicU64,
    /// Undelivered hardware timer samples that interrupted guest userspace.
    pub user_ticks: AtomicU64,
    /// How long the host has kept this vCPU off a processor while it was running
    /// kernelet code. Written by the endovisor.
    pub stolen_ns: UnsafeCell<u64>,
    /// Exclusive upper bound of this carrier's bootstrap and IRQ stack.
    pub(crate) irq_stack_top: usize,
    /// Size in bytes of the bootstrap and IRQ stack.
    pub(crate) irq_stack_size: usize,
    /// Size in bytes of each allocation returned by `kstack_alloc`.
    pub(crate) task_stack_size: usize,
    /// The GS value from the same snapshot as the returned FS value.
    pub(crate) tls_gs: AtomicU64,
}

// SAFETY: every field the kernelet writes belongs to the one virtual CPU that
// owns the record, and every update is a single instruction, so the endovisor —
// the only other party — never sees a torn value. `UnsafeCell` is
// `repr(transparent)`, so the layout the endovisor's C mirror describes is
// unchanged.
unsafe impl Sync for VcpuRec {}

const _: () = {
    assert!(core::mem::offset_of!(VcpuRec, grant) == 48);
    assert!(core::mem::offset_of!(VcpuRec, pending) == 64);
    assert!(core::mem::offset_of!(VcpuRec, irq_stack_top) == 96);
    assert!(core::mem::size_of::<VcpuRec>() == 128);
};

/// Virtual interrupt lines.
pub const VIRQ_TICK: u32 = 1 << 0;
pub const VIRQ_KICK: u32 = 1 << 1;
/// The summary bit for device lines. No device currently raises it.
pub const VIRQ_LINES: u32 = 1 << 2;
/// Console input is available to read. Delivered to the boot vCPU.
pub const VIRQ_CONSOLE: u32 = 1 << 3;

/// The one symbol the endovisor resolves in the kernelet image.
#[unsafe(no_mangle)]
pub static kernelet_entry_table: EntryTable = EntryTable {
    abi_version: KLET_VERSION,
    kernelet_entry: crate::kernelet_entry,
    vcpu_entry: crate::vcpu_entry,
    virq_entry: crate::vcpu::klet_virq_entry,
    max_vcpus: crate::cpu::MAX_CPUS as u32,
    cpu_local_start: core::ptr::addr_of!(crate::cpu::local::__cpu_local_start),
    cpu_local_end: core::ptr::addr_of!(crate::cpu::local::__cpu_local_end),
    boot_requirements: KLET_BOOT_FOUR_LEVEL_PT
        | KLET_BOOT_AGENT_XFER
        | KLET_BOOT_FLUSH_CURRENT
        | KLET_BOOT_IRQ_STACK
        | KLET_BOOT_DEFER_TLS
        | KLET_BOOT_NO_PKU
        | KLET_BOOT_SYSCALL_FRAME
        | KLET_BOOT_FIXED_GRANT
        | KLET_BOOT_DELEGATED_MM
        | if cfg!(feature = "require-stable-tsc") {
            KLET_BOOT_STABLE_TSC
        } else {
            0
        },
};

static SERVICES: AtomicUsize = AtomicUsize::new(0);
static LINEAR_MAP_BASE: AtomicUsize = AtomicUsize::new(0);
static SPACE_RECS: AtomicUsize = AtomicUsize::new(0);
static NR_SPACE_RECS: AtomicUsize = AtomicUsize::new(0);
static MEM_STATS: AtomicUsize = AtomicUsize::new(0);

/// Records the tables handed to [`crate::kernelet_entry`].
///
/// # Safety
///
/// `boot` and `svc` must point to valid tables that outlive the instance.
pub(crate) unsafe fn init_tables(boot: *const BootArgs, svc: *const Services) {
    // SAFETY: The caller guarantees both tables remain valid for the instance.
    let (boot, services) = unsafe { (&*boot, &*svc) };
    assert_eq!(services.abi_version, KLET_VERSION);
    assert_eq!(boot.abi_version, KLET_VERSION);
    LINEAR_MAP_BASE.store(boot.linear_map_base as usize, Ordering::Relaxed);
    // The walk is four-level; refuse a five-level host rather than misread it.
    assert_eq!(
        boot.pgtable_levels, 4,
        "the host uses {}-level page tables; this vOSTD walks four",
        boot.pgtable_levels
    );
    SPACE_RECS.store(boot.space_recs as usize, Ordering::Relaxed);
    NR_SPACE_RECS.store(boot.nr_space_recs as usize, Ordering::Relaxed);
    MEM_STATS.store(boot.mem_stats as usize, Ordering::Relaxed);
    SERVICES.store(svc as usize, Ordering::Release);
    // Last: this is what makes the vCPU record reachable.
    crate::vcpu::init_host_offsets(boot);
}

/// The service table.
#[inline]
pub(crate) fn svc() -> &'static Services {
    let ptr = SERVICES.load(Ordering::Acquire);
    debug_assert!(ptr != 0);
    // SAFETY: `init_tables` stored a pointer to a table that outlives us.
    unsafe { &*(ptr as *const Services) }
}

/// The base of the host's linear map.
#[inline]
pub(crate) fn linear_map_base() -> usize {
    LINEAR_MAP_BASE.load(Ordering::Relaxed)
}

/// The shared record of space `id` (1-based), in the endovisor's memory.
pub(crate) fn space_rec(id: u64) -> &'static SpaceRec {
    let base = SPACE_RECS.load(Ordering::Relaxed);
    let n = NR_SPACE_RECS.load(Ordering::Relaxed);
    assert!(
        base != 0 && id >= 1 && (id as usize) <= n,
        "no record for space {}",
        id
    );
    // SAFETY: the endovisor allocated `n` records at `base` for the instance's
    // lifetime, and every field is atomic.
    unsafe { &*((base as *const SpaceRec).add(id as usize - 1)) }
}

/// The host's memory-path counters, if it publishes them.
pub(crate) fn mem_stats() -> Option<&'static MemStats> {
    let p = MEM_STATS.load(Ordering::Relaxed);
    if p == 0 {
        None
    } else {
        // SAFETY: the endovisor allocated the counters for the instance's
        // lifetime, and every field is atomic.
        Some(unsafe { &*(p as *const MemStats) })
    }
}
