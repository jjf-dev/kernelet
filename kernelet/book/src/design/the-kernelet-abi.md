# The kernelet ABI

[The first kernel we will run](../introduction/the-first-kernel-we-will-run.md) shows the view from above the framework: a kernel that allocates frames, maps pages and enters user mode. This chapter is the view from below: what is in the image file that the holder registered, and how the code in it talks to the host. Nothing in it runs yet; it is the shape that the next chapters fill in.

A kernelet image is two layers of code compiled into one file, held together by a third thing, an interface.

1. **The kernel proper**, the hundred-line example kernel: safe Rust, never edited.
2. **vOSTD**, the Rust framework in `vostd/`. The teaching kernel imports it through `poc/kernels/ostd/lib.rs`, which re-exports its API as `ostd` and registers the OSDK frame and heap allocators.
3. **The image ABI** (an *application binary interface* is the exact layout of what two separately compiled pieces of code pass each other), a few C-layout structures that both vOSTD and the endovisor know: what the host tells the kernelet at start, which functions the kernelet may call, and which functions the host may call. It is in `vostd/src/abi.rs` on the Rust side and `endovisor/kernelet.h` on the C side, and the two must agree byte for byte.

The first two are the image's contents; the third is this chapter's subject.

Registering an image validates the restricted PIE format described in [the endovisor UAPI](the-endovisor-uapi.md#the-image-format-and-its-requirements). The build links the kernel proper and vOSTD into one self-contained `ET_DYN` image, whose program headers fix the relative layout of code and data. The image imports no host symbols; it calls Linux through the service table supplied at entry. The ELF header's `e_entry` identifies the entry-table object below, which the endovisor reads rather than executing as an instruction.

The registered kind owns one physical copy of the code and read-only data and a pristine template for writable data. Each sandbox gets a separate virtual mapping of that layout: shared physical pages for code and read-only data, fresh pages for writable data and zero-initialized storage. `R_X86_64_RELATIVE` relocations initialize its private pointers using its own load base. The entry table therefore contains addresses within that sandbox's code mapping. Multiple sandboxes of one kind can run concurrently; the code is shared, while globals, pointer tables and vOSTD's state are private.

<div class="background">

**Linux: modules and exported symbols.** A kernel module, code loaded into the running kernel with `insmod`, may call only the kernel functions that the kernel marks as **exported** (`EXPORT_SYMBOL` in the source); the rest are private to the kernel even though they are in the same address space. The endovisor is a module. A few functions it needs are not exported in a stock kernel, which is one of the two reasons for the patch in the next chapter.

</div>

## The three tables

The image ABI has three structures. Here they are, trimmed to what this chapter can explain; the fields left out belong to later chapters.

*Simplified from `vostd/src/abi.rs`: `BootArgs`, `Services`, `EntryTable`.*

```rust
/// What the endovisor tells the kernelet about the world it was given.
#[repr(C)]
pub struct BootArgs {
    pub abi_version: u64,
    pub grant_base: u64,         // first sandbox address, also the metadata array
    pub grant_len: u64,          // total bytes, including the metadata array
    pub vmemmap_base: u64,       // base of Linux's page descriptor array
    pub sizeof_struct_page: u64, // bytes per Linux page descriptor
    pub linear_map_base: u64,    // base of Linux's direct map
    pub nr_vcpus: u64,           // how many virtual CPUs the sandbox has
    pub gs_vrec: u64,           // GS displacement of the local record pointer
    // ... floating-point area size and alignment
    pub tsc_khz: u64,            // the cycle counter's frequency
    // ... command line and other host information
    pub initramfs_ptr: u64,      // immutable snapshot in this instance
    pub initramfs_len: u64,
    pub realtime_ns: u64,        // Unix time at the paired TSC sample
    pub realtime_tsc: u64,
    pub rng_seed: [u8; 32],
}

/// The host functions the kernelet may call. Its only way out.
#[repr(C)]
pub struct Services {
    pub abi_version: u64,
    pub log_write: unsafe extern "C" fn(ptr: *const u8, len: u64),
    pub user_run: unsafe extern "C" fn() -> !,
    pub vm_create: unsafe extern "C" fn() -> i64,
    // ... vm_destroy, vm_activate
    pub test_map_delay: unsafe extern "C" fn(),
    pub vm_flush: unsafe extern "C" fn(space: u64, va: u64, len: u64) -> i64,
    // ... vm_wait, vm_wake
    pub kstack_alloc: unsafe extern "C" fn() -> u64,
    pub kstack_free: unsafe extern "C" fn(base: u64),
    pub vcpu_boot: unsafe extern "C" fn(id: u64),
    pub vcpu_kick: unsafe extern "C" fn(id: u64),
    pub vcpu_idle: unsafe extern "C" fn(deadline_ns: u64),
    // ... vcpu_on_spin, fpu_save, fpu_load
    pub stop: unsafe extern "C" fn(code: u64) -> !,
    // ... console_write, console_read_byte, agent_xfer
    pub slice_yield: unsafe extern "C" fn(u64),
    pub(crate) tls_base: unsafe extern "C" fn() -> u64,
}

/// The kernelet functions the host may call.
#[repr(C)]
pub struct EntryTable {
    pub abi_version: u64,
    pub kernelet_entry: unsafe extern "C" fn(boot: *const BootArgs, svc: *const Services),
    pub vcpu_entry: unsafe extern "C" fn(id: u64),
    pub virq_entry: unsafe extern "C" fn(),
    pub max_vcpus: u32,
    pub boot_requirements: u32,
    pub cpu_local_start: *const u8,
    pub cpu_local_end: *const u8,
}
```

vOSTD is the only crate in the image that can reach the service table, which it keeps private, so only vOSTD can call a service.

Service arguments include space numbers, addresses, lengths and pointers to buffers. The host provides the hardware page table root through the space record. [vOSTD edits its user entries directly](tenant-memory-on-linux-page-tables.md#the-four-edits) and calls `vm_flush` for synchronous invalidation. The `test_map_delay` service delays publication only when the host test hook is enabled.

`user_run` is a jump target. The guest supplies the context in RDI, a continuation address in RSI and a 16-byte aligned stack pointer. The endovisor jumps to the continuation with the original stack pointer, the callee-saved registers restored and a [return reason](into-user-mode-and-back.md) in RAX. The other caller-saved registers may change. A normal C call to this entry is invalid.

Three services write to buffers supplied by vOSTD. `user_run` updates the user context, `fpu_save` fills the save area, and `agent_xfer` receives data into a caller-provided buffer. vOSTD must keep each buffer valid and writable for the duration of the call.

vOSTD defines the entry table under the symbol `kernelet_entry_table`; the final linker records its address in ELF's `e_entry` field:

*Simplified from `vostd/src/abi.rs`: `kernelet_entry_table`.*

```rust
#[unsafe(no_mangle)]
pub static kernelet_entry_table: EntryTable = EntryTable {
    abi_version: KLET_VERSION,
    kernelet_entry: crate::kernelet_entry,
    vcpu_entry: crate::vcpu_entry,
    virq_entry: crate::vcpu::klet_virq_entry,
    max_vcpus: crate::cpu::MAX_CPUS as u32,
    cpu_local_start: core::ptr::addr_of!(crate::cpu::local::__cpu_local_start),
    cpu_local_end: core::ptr::addr_of!(crate::cpu::local::__cpu_local_end),
    boot_requirements: KLET_BOOT_FOUR_LEVEL_PT | KLET_BOOT_AGENT_XFER
        | KLET_BOOT_FLUSH_CURRENT | KLET_BOOT_IRQ_STACK | KLET_BOOT_DEFER_TLS
        | KLET_BOOT_NO_PKU | KLET_BOOT_SYSCALL_FRAME | KLET_BOOT_FIXED_GRANT
        | if cfg!(feature = "require-stable-tsc") { KLET_BOOT_STABLE_TSC } else { 0 },
};
```

The image ABI and the [endovisor UAPI](the-endovisor-uapi.md#klet_get_api_version) share `KLET_VERSION`.
The endovisor defines it in `endovisor/uapi/endovisor.h`, and vOSTD and `runkl-sandbox` read it at build time.
During prototyping the version stays at `0` even when either interface changes incompatibly.
Two builds reporting `0` can disagree on table layouts or field meanings.
After either interface changes, rebuild the endovisor, host tools and kernelet images from the same revision.
The first stable version will be `1`. After that, only incompatible changes to either interface will increment the shared version.

The `slice_yield` service takes the identifier from the [virtual CPU record](tasks-and-virtual-cpus.md#the-virtual-cpu-record).
A matching call ends the current grant and can schedule the carrier on its Linux stack.
A stale identifier has no effect. The service and record layout are part of every build, even when `slice_extension=0`.

At registration the endovisor checks `abi_version` before requiring the full entry table.
A version mismatch returns `EPROTO` even if the table is shorter than expected.
The entire 56-byte table must lie in the file-backed part of the writable segment.
Registration returns `ENOEXEC` if any part of the table lies in the zero-filled tail, even when relocations would initialize it.
Registration fails with `ENOEXEC` if `max_vcpus` is zero or `boot_requirements` contains unknown bits.
All vOSTD images set bit 1, `KLET_BOOT_FOUR_LEVEL_PT`, because their guest page walker uses four levels.
They set bit 3, `KLET_BOOT_FLUSH_CURRENT`, to require [flushing the active space](tenant-memory-on-linux-page-tables.md) through `vm_flush`.
Bit 4, `KLET_BOOT_IRQ_STACK`, is mandatory. The host rejects images that assume the old fixed task stack size with `ENOEXEC`.
Before guest entry the host initializes three immutable fields in each vCPU record.
`task_stack_size` gives the size in bytes of every successful `kstack_alloc` allocation.
The interval from `irq_stack_top - irq_stack_size` up to but excluding `irq_stack_top` belongs to that vCPU until teardown.
The guest may restart at the top of this stack only after abandoning the bootstrap context and while no IRQ frames are live there.
Bit 5, `KLET_BOOT_DEFER_TLS`, indicates support for the appended `tls_base` service and the `tls_live` and `tls_gs` fields in the vCPU record.
When `tls_live` is set, the guest must import both bases before changing either one or switching tasks.
With virtual interrupts masked, `tls_base()` returns FS and places GS from the same snapshot in `tls_gs`.
After importing both, the guest clears `tls_live`.
An older guest continues to receive a full snapshot.

Bit 6, `KLET_BOOT_NO_PKU`, requires the host to disable user protection keys.
A user thread can change access permissions with `WRPKRU` without making a syscall.
The guest context has no field for these permissions, so the endovisor refuses to load when Linux enables them.
Older endovisors reject the unknown bit at image registration.

Bits 7, 8 and 9 are mandatory. `KLET_BOOT_SYSCALL_FRAME` selects the syscall frame layout. `KLET_BOOT_FIXED_GRANT` requires the [fixed grant](#the-grant-and-the-direct-map) and its boot fields. `KLET_BOOT_DELEGATED_MM` requires the delegated space record, memory counters and service table without per-page mapping calls. Registration returns `ENOEXEC` if any mandatory bit is missing.

The Asterinas image also sets bit 0, `KLET_BOOT_STABLE_TSC`.
The first carrier's exec requires a calibrated TSC, the host's constant-rate and nonstop TSC features, and a counter that Linux considers stable.
If any check fails, exec reports `EOPNOTSUPP`.

The last two entry fields delimit a half-open interval in the writable, file-backed load segment.
Both fields require relative relocations.
The template starts on a page boundary and spans at most 1 MiB.
The four bytes at `cpu_local_end` encode its alignment as a little-endian power of two from 1 through 4096.
Relocations may update pointers inside the template.
Registration returns `ENOEXEC` for invalid bounds, invalid alignment or a relocation that would overwrite any of those four bytes.

Each carrier gets an aligned copy of the relocated bytes immediately after its [virtual CPU record](tasks-and-virtual-cpus.md#the-virtual-cpu-record).
The endovisor publishes the record pointer at the kernel GS displacement in `gs_vrec` before guest execution.
The displacement belongs to the running host build.

## The grant and the direct map

The holder requests a **grant** of RAM with `memory_initial`. The endovisor rounds the request up to a multiple of 2 MiB and accepts grants up to 4 GiB. The first carrier obtains zeroed pages at startup and charges them to the sandbox's control group. The size stays fixed until [destruction](stopping-a-kernelet.md#the-shape-of-a-death).

<div class="background">

**Linux: two mappings of RAM.** In the x86-64 direct map, adding `__va(0)` to a host physical address gives the kernel address of that byte of RAM. Linux can also use `vmap()` to map a list of pages in order at consecutive kernel virtual addresses. The same bytes are accessible through both mappings, even when the host pages are scattered.

</div>

The endovisor uses `vmap()` for the grant. Its first kernel virtual address becomes the sandbox's first **physical** address, `grant_base`. vOSTD calls an address in this range a `Paddr`. To copy the example program with `segment.write_bytes(0, program)`, it uses the segment's `Paddr` directly. Two consecutive sandbox pages form a contiguous buffer even if their **host** physical addresses (`HostPaddr`) are far apart.

<div class="background">

**Linux: page descriptors.** A page frame number (PFN) is a host physical address divided by the page size, rounded down. With `CONFIG_SPARSEMEM_VMEMMAP`, Linux keeps a virtual array of page descriptors called `vmemmap`. Indexing it by PFN locates the page's `struct page`. The descriptor describes the page and occupies separate memory from its contents.

</div>

*Unchanged from `endovisor/sandbox.c`: part of `klet_sandbox_start`.*

```c
	inst->boot.abi_version = KLET_VERSION;
	inst->boot.grant_base = (unsigned long)inst->grant_meta;
	inst->boot.grant_len = inst->memory_initial;
	inst->boot.vmemmap_base = (unsigned long)vmemmap;
	inst->boot.sizeof_struct_page = sizeof(struct page);
	inst->boot.linear_map_base = (u64)(unsigned long)__va(0);
```

The first bytes of the grant hold a 64-byte `MetaSlot` for **every** 4 KiB page, including the pages occupied by the array itself. For example, a 2 MiB grant contains 512 pages. Its 512 slots occupy 32 KiB, leaving pages 8 through 511 for the frame allocator. Page 8 begins at `grant_base + 32 KiB`, and its slot begins at `grant_base + 8 × 64`.

*Unchanged from `endovisor/kernelet.h`: `klet_meta_slot`.*

```c
struct klet_meta_slot {
	u8 vostd[56];
	struct page *page;
};
```

The endovisor sets each slot's last word to the Linux page descriptor. It stores a pointer back to the slot in a word reserved for the page owner, `__folio_index` at offset 32 on the project's Linux 6.16 build. The endovisor checks that offset at compile time. The links stay fixed while the sandbox runs. vOSTD uses the first 56 bytes for frame metadata, including the reference count. A `Frame` points to its slot.

The endovisor keeps a private array of pointers to the Linux page descriptors outside the grant. It allocates pages in batches, falling back to smaller batches when necessary, and splits each run into individually owned pages. If allocation or mapping fails, it returns all pages acquired so far. It publishes the grant only once the mapping and both links for every page are ready.

For a [tenant mapping](tenant-memory-on-linux-page-tables.md#the-four-edits), vOSTD subtracts `vmemmap_base` from the descriptor address and divides by `sizeof_struct_page` to obtain the host PFN. Reading a tenant page table or copying through a tenant mapping uses Linux's direct map and a `HostPaddr`. The two conversions in vOSTD make the distinction explicit.

*Unchanged from `vostd/src/mm/mod.rs`: `paddr_to_vaddr`.*

```rust
pub(crate) fn paddr_to_vaddr(paddr: Paddr) -> Vaddr {
    paddr
}
```

*Unchanged from `vostd/src/mm/mod.rs`: `host_paddr_to_vaddr`.*

```rust
pub(crate) fn host_paddr_to_vaddr(paddr: HostPaddr) -> Vaddr {
    crate::abi::linear_map_base() + paddr.0
}
```

## Frames and the heap

At boot, `vostd/src/mm/frame/meta.rs` initializes the data pages' reference counts and passes their address range to the registered frame allocator. The OSDK buddy allocator keeps free blocks whose sizes are powers of two. It can split a block in half to satisfy a request. Two free blocks of the same size can merge if they are the two halves of a single aligned block.

Each virtual CPU caches runs of one to four pages and has a local buddy pool. The local pools exchange blocks with a shared buddy pool. If a cache refill fails, the allocator tries to allocate just the requested run.

With a fixed grant, the last free pages may be in an idle virtual CPU's cache. If allocation fails, the caller locks all local allocators in virtual CPU order and tries the request on each one. For example, a peer might have exactly three pages cached as a single run. That run can satisfy a three-page request even when the buddy pools have no aligned four-page block to split.

If no local allocator succeeds, the caller returns all cached runs and local free blocks to the shared pool. This lets free buddies from different pools merge. The caller retries the original request before releasing the local locks. If the retry fails, `FrameAllocOptions` reports `Error::NoMemory`.

The registered OSDK heap allocator uses these same frames for Rust objects such as `Vec`, `Box` and `Arc`. A slab divides a frame into equal-sized slots for small allocations. Larger allocations use whole pages. Allocating and freeing these objects requires no host service. Free pages remain mapped and charged to the sandbox until the endovisor releases the grant.

vOSTD stores the current and peak page counts in one atomic word. It counts a page as allocated while a caller, including the heap allocator, holds it. Refilling a frame cache or moving free blocks between pools leaves both counts unchanged.

## Three small services

**The console and the log.** `console_write` sends the bytes supplied by the kernel's `println!` and the guest TTY to the configured console file.
Consecutive writes can form a single line.
For input, a host write to the sandbox descriptor queues bytes and raises `KLET_VIRQ_CONSOLE` (bit 3) on vCPU 0. `console_read_byte()` returns the next byte or `-EAGAIN` when the queue is empty. Asterinas drains the queue in a guest thread and feeds its serial TTY line discipline.
vOSTD sends diagnostic records, including panic messages, to `log_write`, which adds a newline to each log record.
The endovisor queues both streams for a host worker so that a call made under a guest spin lock can return without blocking on the destination.
When the holder omits an output file, the endovisor uses Linux's kernel log for that stream.

**Temporary guest agent channels.** vOSTD sets bit 2 (`KLET_BOOT_AGENT_XFER`) in `boot_requirements` to require the `agent_xfer(channel, send, buf, size)` service. The endovisor connects channel 0 to the runtime's control stream and channel 1 to its stdio stream. The call transfers up to 4096 bytes and returns the number transferred. A receive returns zero at EOF. Either direction can return `-EAGAIN`, and an unconfigured channel returns `-ENODEV`. Asterinas checks that the caller is PID 1 each time it opens, reads, or writes its guest device. The separate control stream lets PID 1 service keepalive and signal requests while workload output is blocked. The temporary guest devices support nonblocking transfers and report `POLLERR` for polling. A guest-local control ioctl lets PID 1 distinguish a child that committed exec from a child that died before exec. Asterinas answers that query without a new endovisor service.

**Power-off.** `poweroff` is the service `stop`, which never returns. The endovisor ends the sandbox with it, never the host.

## How the kernelet starts

The endovisor enters the image at `kernelet_entry` with the two tables. vOSTD records them, sets up what the chapter has described, and calls the kernel proper's `main`.

*Simplified from `vostd/src/lib.rs`: `kernelet_entry`.*

```rust
pub(crate) unsafe extern "C" fn kernelet_entry(boot: *const BootArgs, svc: *const Services) {
    let args = unsafe {
        abi::init_tables(boot, svc);
        &*boot
    };
    cpu::init(args.nr_vcpus as usize);
    task::preempt::cpu_local::unmask_without_delivery();
    time::init(args.tsc_khz);
    unsafe { mm::frame::meta::init(args) };
    arch::cpu::context::init_fpu(args.fpu_area_size as usize);
    // Decode the command line and archive slice from the boot arguments.
    boot::init(cmdline, initramfs, args);
    // Initialize logging and synchronization.
    unsafe { constructors::invoke() };
    unsafe { __ostd_main() }
}
```

`__ostd_main` calls `main` and then `Task::yield_now()`, which, since `main` started a task, switches to it and never returns. That is how the hundred-line kernel goes from piece 1 to piece 3: `main` built a task and returned, and the framework's scheduler ran it.

What remains unexplained is where `kernelet_entry` is *called from*: on which Linux task, on which stack, and how that task later enters user mode for the kernelet. Those are the next four chapters.

<div class="recap">

**Recap.** The host supplies boot arguments and a service table, then calls `kernelet_entry` through the image's entry table. vOSTD sets aside the grant's metadata array and makes the rest available for frames and the heap before entering the kernel proper. Sandbox addresses access the grant directly. Linux page tables contain host physical addresses.

</div>
