# The kernelet ABI

[The first kernel we will run](../introduction/the-first-kernel-we-will-run.md) shows the view from above the framework: a kernel that allocates frames, maps pages and enters user mode. This chapter is the view from below: what is in the image file that the holder registered, and how the code in it talks to the host. Nothing in it runs yet; it is the shape that the next chapters fill in.

A kernelet image is two layers of code compiled into one file, held together by a third thing, an interface.

1. **The kernel proper**, the hundred-line example kernel: safe Rust, never edited.
2. **vOSTD**, a Rust crate whose library name is `ostd`, so that the kernel proper's `use ostd::...` lines resolve to it. It offers every type and function the kernel proper uses, with the same names and signatures as the real OSTD. It is in `vostd/`.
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
    pub grant_pages_ptr: u64,    // pointer to sorted host physical page addresses
    pub grant_len: u64,          // total bytes in the grant
    pub linear_map_base: u64,    // where Linux maps all of physical memory
    pub nr_vcpus: u64,           // how many virtual CPUs the sandbox has
    // ... how to find the virtual CPU record, and the floating-point area's size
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
    pub mem_alloc: unsafe extern "C" fn(size: u64, align: u64) -> *mut u8,
    pub mem_free: unsafe extern "C" fn(ptr: *mut u8, size: u64, align: u64),
    pub user_run: unsafe extern "C" fn(ctx: *mut RawUserContext) -> u64,
    pub vm_create: unsafe extern "C" fn() -> i64,
    // ... vm_destroy, vm_activate
    pub vm_map: unsafe extern "C" fn(space: u64, va: u64, paddr: u64, prot: u32) -> i64,
    // ... vm_unmap, vm_protect, vm_flush, vm_wait, vm_wake
    pub kstack_alloc: unsafe extern "C" fn() -> u64,
    pub kstack_free: unsafe extern "C" fn(base: u64),
    pub vcpu_boot: unsafe extern "C" fn(id: u64),
    pub vcpu_kick: unsafe extern "C" fn(id: u64),
    pub vcpu_idle: unsafe extern "C" fn(deadline_ns: u64),
    // ... vcpu_on_spin, fpu_save, fpu_load
    pub stop: unsafe extern "C" fn(code: u64) -> !,
    // ... console_write, console_read_byte, agent_xfer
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
}
```

vOSTD is the only crate in the image that can reach the service table, which it keeps private, so only vOSTD can call a service.

Service arguments are integers or pointers into the kernelet's own memory: a space number, a virtual address, a physical address, a buffer to log. The one exception is `mem_free`, whose pointer is into host memory that `mem_alloc` returned, below; the endovisor checks it against a table of the blocks it handed out, kept where the kernelet cannot reach, reads the block's number below the pointer with a read that tolerates a fault, and refuses what it does not recognize (a stale pointer to a block that was freed and handed out again at the same address is the one case it cannot tell apart).

Three services write to buffers supplied by vOSTD. `user_run` updates the user context, `fpu_save` fills the save area, and `agent_xfer` receives data into a caller-provided buffer. vOSTD must keep each buffer valid and writable for the duration of the call.

vOSTD defines the entry table under the symbol `kernelet_entry_table`; the final linker records its address in ELF's `e_entry` field:

*Simplified from `vostd/src/abi.rs`: `kernelet_entry_table`.*

```rust
#[no_mangle]
pub static kernelet_entry_table: EntryTable = EntryTable {
    abi_version: KLET_ABI_VERSION,
    kernelet_entry: crate::kernelet_entry,
    vcpu_entry: crate::vcpu_entry,
    virq_entry: crate::vcpu::klet_virq_entry,
    max_vcpus: crate::cpu::MAX_CPUS as u32,
    boot_requirements: KLET_BOOT_FOUR_LEVEL_PT | KLET_BOOT_AGENT_XFER | KLET_BOOT_FLUSH_CURRENT | if cfg!(feature = "require-stable-tsc") { KLET_BOOT_STABLE_TSC } else { 0 },
};
```

The endovisor and vOSTD both use image ABI version 10. The endovisor checks `abi_version` at registration and reports `EPROTO` on a mismatch.
Registration fails with `ENOEXEC` if `max_vcpus` is zero or `boot_requirements` contains unknown bits.
All vOSTD images set bit 1, `KLET_BOOT_FOUR_LEVEL_PT`, because their guest page walker uses four levels.
They set bit 3, `KLET_BOOT_FLUSH_CURRENT`, to require [flushing the active space](tenant-memory-on-linux-page-tables.md) through `vm_flush`.
The Asterinas image also sets bit 0, `KLET_BOOT_STABLE_TSC`.
The first carrier's exec requires a calibrated TSC, the host's constant-rate and nonstop TSC features, and a counter that Linux considers stable.
If any check fails, exec reports `EOPNOTSUPP`.

## The grant and the direct map

The holder requests a **grant** of RAM with `memory_initial`. The endovisor rounds the request up to a multiple of 2 MiB and accepts grants through 4 GiB. On the first carrier's arrival it charges the sandbox's control group and obtains zeroed pages from Linux. It prefers adjacent pages and accepts smaller runs when the host is fragmented. `BootArgs::grant_pages_ptr` supplies a pointer to a sorted array containing the physical address of every granted page. The endovisor retains the array for the lifetime of the instance and checks membership before inserting a frame into a tenant's address space.

*Simplified from `endovisor/sandbox.c`: `klet_sandbox_start`.*

```c
int klet_sandbox_start(struct klet_inst *inst)
{
    /* Sample the clock and prepare private image memory and grant pages. */
    int err = klet_alloc_instance_memory(inst);
    if (err)
        return err;

    inst->boot.abi_version = KLET_ABI_VERSION;
    inst->boot.grant_pages_ptr = (unsigned long)inst->grant_pages;
    inst->boot.grant_len = inst->memory_initial;
    inst->boot.linear_map_base = (u64)(unsigned long)__va(0);
    /* Publish the remaining boot fields before entering the image. */
    return 0;
}
```

<div class="background">

**Linux: the direct map.** Linux maps *all* of physical memory, in order, into one region of the kernel's address space, called the direct map or linear map. Turning a physical address into a pointer the kernel can dereference is therefore one addition: `__va(paddr)` is `paddr + base`. `kmalloc` and the page allocator hand out direct-map memory, so for them a kernel pointer and a physical address are two names for the same bytes; `vmalloc`, from which the endovisor takes kernelet stacks, is the exception, because it maps scattered pages into a separate region. The line `__va(0)` above is simply the base.

</div>

vOSTD tracks references and allocation for each 4 KiB frame in the grant.
A bitmap tracks free pages and records the first nonempty word. To allocate a segment, the allocator also verifies that the candidate pages are adjacent in host physical memory. The peak count records how many grant frames were simultaneously in use.

And the translation from a frame's physical address to something the kernelet can read and write is the same one addition Linux uses, with the base the boot arguments supplied:

*Unchanged from `vostd/src/mm/mod.rs`: `paddr_to_vaddr`.*

```rust
pub(crate) fn paddr_to_vaddr(paddr: Paddr) -> usize {
    crate::abi::linear_map_base() + paddr
}
```

This is how the hundred-line kernel's `segment.write_bytes(0, program)` lands in RAM: vOSTD adds the base to the segment's physical address and copies there. No page table is touched, because Linux mapped that memory before the kernelet existed.

## Three small services

Three of the services need no more than a sentence each, and the hundred-line kernel uses all three.

**The heap.** Rust's `Vec`, `Box` and `Arc` need a heap. vOSTD's is the host's: a global allocator that forwards each allocation to the services `mem_alloc` and `mem_free`, which the endovisor implements with Linux's `kvmalloc` and `kvfree`.

*Simplified from `vostd/src/mm/heap.rs`: `HostHeap`.*

```rust
struct HostHeap;

unsafe impl GlobalAlloc for HostHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        (svc().mem_alloc)(layout.size() as u64, layout.align() as u64)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        (svc().mem_free)(ptr, layout.size() as u64, layout.align() as u64)
    }
}

#[global_allocator]
static HEAP: HostHeap = HostHeap;
```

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
    abi::init_tables(boot, svc);          // keep the pointers; check the ABI version
    let args = &*boot;
    cpu::init(args.nr_vcpus as usize);
    time::init(args.tsc_khz);
    let pages = core::slice::from_raw_parts(args.grant_pages_ptr as *const usize,
                                            args.grant_len as usize / mm::PAGE_SIZE);
    mm::frame::allocator::init(pages);
    mm::heap::init();
    // Decode the command line and archive slice from the boot arguments.
    boot::init(cmdline, initramfs, args);
    // Initialize logging and synchronization, then call each function in
    // the relocated .init_array once on the bootstrap vCPU.
    __ostd_main()                          // generated by #[ostd::main]: calls main(), then yields
}
```

`__ostd_main` calls `main` and then `Task::yield_now()`, which, since `main` started a task, switches to it and never returns. That is how the hundred-line kernel goes from piece 1 to piece 3: `main` built a task and returned, and the framework's scheduler ran it.

What remains unexplained is where `kernelet_entry` is *called from*: on which Linux task, on which stack, and how that task later enters user mode for the kernelet. Those are the next four chapters.

<div class="recap">

**Recap.** A kernelet talks to the host through three C-layout tables: boot arguments in, a service table of function pointers out, and an entry table the host calls. Its memory is a grant whose frames it reaches through Linux's direct map, its heap uses host allocations through a service, and its console and log go to files the holder sets, or to `printk` if it sets none. The endovisor starts it by calling `kernelet_entry`, which ends in the kernel proper's `main`.

</div>
