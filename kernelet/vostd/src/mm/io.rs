// SPDX-License-Identifier: MPL-2.0

//! Abstractions for reading and writing virtual memory (VM) objects.
//!
//! A tenant reader or writer carries a page-table root and a user virtual
//! address. vOSTD walks the tenant's hardware page table and copies each chunk
//! through the direct-map alias of its frame.
//!
//! The walk and copy share an RCU read section ([`super::rcu`]). A concurrent
//! unmap waits for readers before releasing the frame. If a mapping is missing
//! or lacks the requested permissions, vOSTD leaves the section before
//! invoking the guest fault handler. A successful handler allows the copy to
//! retry, while an unresolved fault preserves the progress already made.

mod once;
mod traits;
pub mod util;
mod word;

use core::marker::PhantomData;

pub use once::PodOnce;
use ostd_pod::Pod;
pub use traits::{FallibleVmRead, FallibleVmWrite, VmIo, VmIoFill, VmIoOnce};

use super::{
    HostPaddr, PAGE_SIZE, Vaddr,
    fault::{Access, Fault},
    host_paddr_to_vaddr, page_table,
};
use crate::{Error, prelude::Result};

/// A marker type for infallible memory accesses (kernel memory).
pub struct Infallible;

/// A marker type for fallible memory accesses (tenant memory).
pub struct Fallible;

/// Where the bytes are.
#[derive(Clone, Copy)]
enum Region {
    /// A run of kernel virtual addresses, including sandbox memory.
    Kernel { cursor: usize, end: usize },
    /// A run of tenant virtual addresses, to be walked through the page table
    /// whose root is `root`.
    User {
        root: HostPaddr,
        cursor: Vaddr,
        end: Vaddr,
    },
}

impl Region {
    fn address(&self) -> usize {
        match *self {
            Region::Kernel { cursor, .. } | Region::User { cursor, .. } => cursor,
        }
    }

    fn root(&self) -> Option<HostPaddr> {
        match *self {
            Self::Kernel { .. } => None,
            Self::User { root, .. } => Some(root),
        }
    }

    fn limit(&mut self, len: usize) {
        match self {
            Region::Kernel { cursor, end } | Region::User { cursor, end, .. } => {
                *end = (*end).min(cursor.saturating_add(len));
            }
        }
    }

    fn remain(&self) -> usize {
        match *self {
            Region::Kernel { cursor, end } => end - cursor,
            Region::User { cursor, end, .. } => end - cursor,
        }
    }

    /// Resolves the head of the region to a host virtual address and the number
    /// of bytes that are contiguous there.
    fn resolve(&self, access: Access) -> core::result::Result<(*mut u8, usize), Fault> {
        match *self {
            Region::Kernel { cursor, end } => Ok((cursor as *mut u8, end - cursor)),
            Region::User { root, cursor, end } => {
                let leaf = page_table::walk(root, cursor & !(PAGE_SIZE - 1));
                let flags = match access {
                    Access::Read => super::PageFlags::R,
                    Access::Write => super::PageFlags::W,
                };
                let fault = Fault {
                    address: cursor,
                    root,
                    access,
                    present: leaf.is_some(),
                };
                let leaf = leaf
                    .filter(|entry| entry.flags.contains(flags))
                    .ok_or(fault)?;
                let offset = cursor % PAGE_SIZE;
                Ok((
                    (host_paddr_to_vaddr(leaf.host_paddr) + offset) as *mut u8,
                    (PAGE_SIZE - offset).min(end - cursor),
                ))
            }
        }
    }

    fn advance(&mut self, n: usize) {
        match self {
            Region::Kernel { cursor, .. } => *cursor += n,
            Region::User { cursor, .. } => *cursor += n,
        }
    }
}

/// Copies `n` bytes with `rep movsb`, which the compiler cannot see through.
///
/// Tenant memory may change under the copy (another virtual CPU's tenant
/// thread, or a frame an unmap is about to release), so a plain
/// `copy_nonoverlapping` is a data race the optimizer may exploit: it is free to
/// serve a later load from the destination by loading the source again, after
/// the read section has ended. OSTD copies user memory with an
/// assembly routine for the same reason.
///
/// # Safety
///
/// `dst` must be valid for writes and `src` for reads of `n` bytes.
#[inline]
unsafe fn copy_opaque(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: the caller's; the direction flag is clear, as the ABI promises.
    unsafe {
        core::arch::asm!(
            "rep movsb",
            inout("rcx") n => _,
            inout("rdi") dst => _,
            inout("rsi") src => _,
            options(nostack, preserves_flags),
        );
    }
}

/// Clears a span without exposing concurrent user accesses to the compiler.
///
/// # Safety
///
/// The caller must keep all `n` bytes at `dst` writable until this returns.
#[inline]
unsafe fn zero_opaque(dst: *mut u8, n: usize) {
    use core::arch::asm;

    // SAFETY: each store covers exactly the requested bytes. The ABI
    // requires the direction flag to be clear on entry.
    unsafe {
        match n {
            1 => asm!("mov byte ptr [{}], 0", in(reg) dst, options(nostack, preserves_flags)),
            2 => asm!("mov word ptr [{}], 0", in(reg) dst, options(nostack, preserves_flags)),
            4 => asm!("mov dword ptr [{}], 0", in(reg) dst, options(nostack, preserves_flags)),
            8 => asm!("mov qword ptr [{}], 0", in(reg) dst, options(nostack, preserves_flags)),
            _ => asm!(
                "rep stosb",
                inout("rcx") n => _,
                inout("rdi") dst => _,
                in("al") 0u8,
                options(nostack, preserves_flags),
            ),
        }
    }
}

/// Copies from `src` to `dst`, up to the smaller of the two remainders.
///
/// Returns the byte count and whether the full copy completed.
fn copy_regions(dst: &mut Region, src: &mut Region) -> Result<usize, (Error, usize)> {
    let total = dst.remain().min(src.remain());
    let mut copied = 0;

    let user = matches!(dst, Region::User { .. }) || matches!(src, Region::User { .. });
    while copied < total {
        let left = total - copied;
        let copy_chunk_fn = || -> core::result::Result<usize, Fault> {
            let (dptr, dlen) = dst.resolve(Access::Write)?;
            let (sptr, slen) = src.resolve(Access::Read)?;
            let n = dlen.min(slen).min(left);
            // SAFETY: both pointers are linear-map aliases of frames that stay
            // allocated for the read section (a frame an unmap removes waits for
            // the grace period). Kernel regions remain valid for the lifetime
            // of the reader or writer. Both regions cover at least `n` bytes.
            unsafe { copy_opaque(dptr, sptr as *const u8, n) };
            Ok(n)
        };
        let copy_result = if user {
            super::rcu::read(copy_chunk_fn)
        } else {
            copy_chunk_fn()
        };
        let n = match copy_result {
            Ok(n) => n,
            Err(fault) if fault.handle() => continue,
            Err(_) => return Err((Error::PageFault, copied)),
        };
        dst.advance(n);
        src.advance(n);
        copied += n;
    }

    Ok(copied)
}

/// `VmReader` is a reader for reading data from a contiguous range of memory.
pub struct VmReader<'a, Fallibility = Fallible> {
    region: Region,
    phantom: PhantomData<(&'a [u8], Fallibility)>,
}

impl<Fallibility> Clone for VmReader<'_, Fallibility> {
    fn clone(&self) -> Self {
        Self {
            region: self.region,
            phantom: PhantomData,
        }
    }
}

impl<'a, Fallibility> VmReader<'a, Fallibility> {
    /// Constructs a reader over a run of host kernel virtual addresses.
    ///
    /// # Safety
    ///
    /// The range must be valid for reads for the whole lifetime `'a`.
    pub(crate) unsafe fn from_kernel_range(vaddr: usize, len: usize) -> Self {
        Self {
            region: Region::Kernel {
                cursor: vaddr,
                end: vaddr + len,
            },
            phantom: PhantomData,
        }
    }

    /// Returns the number of bytes for the remaining data.
    pub fn remain(&self) -> usize {
        self.region.remain()
    }
    /// Returns the current address in the source address space.
    pub fn cursor(&self) -> *const u8 {
        self.region.address() as _
    }

    /// Caps the remaining length at `len` bytes.
    pub fn limit(&mut self, len: usize) -> &mut Self {
        self.region.limit(len);
        self
    }

    /// Advances over `len` bytes within the remaining range.
    pub fn skip(&mut self, len: usize) -> &mut Self {
        assert!(len <= self.region.remain());
        self.region.advance(len);
        self
    }

    /// Returns if it has remaining data to read.
    pub fn has_remain(&self) -> bool {
        self.remain() > 0
    }
}

impl<'a> VmReader<'a, Infallible> {
    /// Copies bytes until either kernel buffer is exhausted.
    pub fn read(&mut self, writer: &mut VmWriter<'_, Infallible>) -> usize {
        copy_regions(&mut writer.region, &mut self.region).expect("infallible kernel copy")
    }

    /// Constructs a `VmReader` from a pointer and a length in kernel space.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for reads of `len` bytes for the lifetime `'a`.
    pub unsafe fn from_kernel_space(ptr: *const u8, len: usize) -> Self {
        // SAFETY: The caller guarantees access to this exact range for the borrow.
        unsafe { Self::from_kernel_range(ptr as usize, len) }
    }

    /// Converts to a fallible reader.
    pub fn to_fallible(self) -> VmReader<'a, Fallible> {
        VmReader {
            region: self.region,
            phantom: PhantomData,
        }
    }
}

impl VmReader<'_, Fallible> {
    /// Constructs a reader over tenant memory, to be walked through `root`.
    ///
    /// # Safety
    ///
    /// The caller must keep the owning `VmSpace` and its page-table root
    /// alive for the entire borrow. `vaddr..vaddr + len` must be a user range.
    pub(crate) unsafe fn from_space(root: HostPaddr, vaddr: Vaddr, len: usize) -> Self {
        Self {
            region: Region::User {
                root,
                cursor: vaddr,
                end: vaddr + len,
            },
            phantom: PhantomData,
        }
    }
}

impl<'a> From<&'a [u8]> for VmReader<'a, Infallible> {
    fn from(slice: &'a [u8]) -> Self {
        // SAFETY: the slice outlives `'a` and is plain-old-data.
        unsafe { Self::from_kernel_space(slice.as_ptr(), slice.len()) }
    }
}

/// `VmWriter` is a writer for writing data to a contiguous range of memory.
pub struct VmWriter<'a, Fallibility = Fallible> {
    region: Region,
    phantom: PhantomData<(&'a mut [u8], Fallibility)>,
}

impl<'a, Fallibility> VmWriter<'a, Fallibility> {
    /// Constructs a writer over a run of host kernel virtual addresses.
    ///
    /// # Safety
    ///
    /// The range must be valid for writes for the whole lifetime `'a`.
    pub(crate) unsafe fn from_kernel_range(vaddr: usize, len: usize) -> Self {
        Self {
            region: Region::Kernel {
                cursor: vaddr,
                end: vaddr + len,
            },
            phantom: PhantomData,
        }
    }

    /// Returns the number of bytes for the available space.
    pub fn avail(&self) -> usize {
        self.region.remain()
    }
    /// Returns the current address in the destination address space.
    pub fn cursor(&self) -> *mut u8 {
        self.region.address() as _
    }

    /// Caps the remaining length at `len` bytes.
    pub fn limit(&mut self, len: usize) -> &mut Self {
        self.region.limit(len);
        self
    }

    /// Advances over `len` bytes within the remaining range.
    pub fn skip(&mut self, len: usize) -> &mut Self {
        assert!(len <= self.region.remain());
        self.region.advance(len);
        self
    }

    /// Returns if it has available space to write.
    pub fn has_avail(&self) -> bool {
        self.avail() > 0
    }
}

impl<F> VmWriter<'_, F> {
    /// Reborrows the destination while keeping the original position.
    pub fn clone_exclusive(&mut self) -> VmWriter<'_, F> {
        VmWriter {
            region: self.region,
            phantom: PhantomData,
        }
    }

    /// Writes one plain-old-data value, advancing only on success.
    pub fn write_val<T: Pod>(&mut self, value: &T) -> Result<()> {
        if self.avail() < size_of::<T>() {
            return Err(Error::InvalidArgs);
        }
        let mut reader = VmReader::from(value.as_bytes());
        let mut dest = self.region;
        copy_regions(&mut dest, &mut reader.region).map_err(|(error, _)| error)?;
        self.region = dest;
        Ok(())
    }
}

impl<F> VmReader<'_, F> {
    /// Reads one plain-old-data value, advancing only on success.
    pub fn read_val<T: Pod>(&mut self) -> Result<T> {
        if self.remain() < size_of::<T>() {
            return Err(Error::InvalidArgs);
        }
        let mut value = T::new_zeroed();
        let mut writer = VmWriter::from(value.as_mut_bytes());
        let mut src = self.region;
        copy_regions(&mut writer.region, &mut src).map_err(|(error, _)| error)?;
        self.region = src;
        Ok(value)
    }
}

impl<'a> VmWriter<'a, Infallible> {
    /// Copies bytes until either kernel buffer is exhausted.
    pub fn write(&mut self, reader: &mut VmReader<'_, Infallible>) -> usize {
        reader.read(self)
    }

    /// Clears up to `len` bytes of this kernel buffer.
    pub fn fill_zeros(&mut self, len: usize) -> usize {
        let len = len.min(self.avail());
        // SAFETY: The constructor guarantees this range is writable. Use the
        // same opaque memory access as the kernel-to-kernel copy.
        unsafe {
            core::arch::asm!("rep stosb", inout("rdi") self.cursor() => _,
                inout("rcx") len => _, in("al") 0u8, options(nostack, preserves_flags));
        }
        self.skip(len);
        len
    }

    /// Constructs a `VmWriter` from a pointer and a length in kernel space.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for writes of `len` bytes for the lifetime `'a`.
    pub unsafe fn from_kernel_space(ptr: *mut u8, len: usize) -> Self {
        // SAFETY: The caller guarantees access to this exact range for the borrow.
        unsafe { Self::from_kernel_range(ptr as usize, len) }
    }

    /// Converts to a fallible writer.
    pub fn to_fallible(self) -> VmWriter<'a, Fallible> {
        VmWriter {
            region: self.region,
            phantom: PhantomData,
        }
    }
}

impl VmWriter<'_, Fallible> {
    /// Clears bytes up to `len`, reporting progress if a page cannot be faulted in.
    pub fn fill_zeros(&mut self, len: usize) -> Result<usize, (Error, usize)> {
        let total = self.avail().min(len);
        let mut done = 0;
        while done < total {
            let clear = || -> core::result::Result<usize, Fault> {
                let (ptr, avail) = self.region.resolve(Access::Write)?;
                let n = avail.min(total - done);
                // SAFETY: resolution bounds the store to this writable span.
                // The read section pins a user frame until the store completes.
                unsafe { zero_opaque(ptr, n) };
                Ok(n)
            };
            let result = if matches!(self.region, Region::User { .. }) {
                super::rcu::read(clear)
            } else {
                clear()
            };
            match result {
                Ok(n) => {
                    self.region.advance(n);
                    done += n;
                }
                Err(fault) if fault.handle() => continue,
                Err(_) => return Err((Error::PageFault, done)),
            }
        }
        Ok(done)
    }

    /// Constructs a writer over tenant memory, to be walked through `root`.
    ///
    /// # Safety
    ///
    /// As [`VmReader::from_space`].
    pub(crate) unsafe fn from_space(root: HostPaddr, vaddr: Vaddr, len: usize) -> Self {
        Self {
            region: Region::User {
                root,
                cursor: vaddr,
                end: vaddr + len,
            },
            phantom: PhantomData,
        }
    }
}

impl<'a> From<&'a mut [u8]> for VmWriter<'a, Infallible> {
    fn from(slice: &'a mut [u8]) -> Self {
        // SAFETY: the slice outlives `'a`, is exclusively borrowed and is
        // plain-old-data.
        unsafe { Self::from_kernel_space(slice.as_mut_ptr(), slice.len()) }
    }
}

macro_rules! impl_read_fallible {
    ($reader_fallibility:ty, $writer_fallibility:ty) => {
        impl FallibleVmRead<$writer_fallibility> for VmReader<'_, $reader_fallibility> {
            fn read_fallible(
                &mut self,
                writer: &mut VmWriter<'_, $writer_fallibility>,
            ) -> Result<usize, (Error, usize)> {
                copy_regions(&mut writer.region, &mut self.region)
            }
        }
    };
}

impl_read_fallible!(Fallible, Infallible);
impl_read_fallible!(Fallible, Fallible);
impl_read_fallible!(Infallible, Fallible);

/// POD word with guest atomic load and compare-exchange operations.
pub trait PodAtomic: Pod + sealed::AtomicWord {
    /// Loads a word in a single operation.
    ///
    /// # Safety
    ///
    /// The caller must supply an aligned, live, readable mapping.
    unsafe fn load(ptr: *mut Self) -> Self;
    /// Compares and conditionally replaces a word in a single operation.
    ///
    /// # Safety
    ///
    /// The caller must supply an aligned, live, readable and writable mapping.
    unsafe fn compare_exchange(ptr: *mut Self, old: Self, new: Self) -> Self;
}

// Atomic access runs inside a read section that retains the translated page.
// Only the built-in word operation can execute while that reference is held.
mod sealed {
    pub trait AtomicWord {}
    impl AtomicWord for u32 {}
}

impl PodAtomic for u32 {
    unsafe fn load(ptr: *mut Self) -> Self {
        let word;
        // SAFETY: caller provides an aligned, readable word. Inline assembly
        // permits racing accesses from guest userspace.
        unsafe {
            core::arch::asm!("mov {word:e}, [{ptr}]", word = out(reg) word,
            ptr = in(reg) ptr, options(nostack, readonly, preserves_flags));
        }
        word
    }

    unsafe fn compare_exchange(ptr: *mut Self, old: Self, new: Self) -> Self {
        let observed;
        // SAFETY: caller provides an aligned, writable word.
        unsafe {
            core::arch::asm!("lock cmpxchg [{ptr}], {new:e}", ptr = in(reg) ptr,
            new = in(reg) new, inout("eax") old => observed, options(nostack));
        }
        observed
    }
}

impl Region {
    fn atomic<T: PodAtomic, R>(&self, access: Access, op: impl Fn(*mut T) -> R) -> Result<R> {
        if self.remain() < size_of::<T>() {
            return Err(Error::InvalidArgs);
        }
        assert!(self.address().is_multiple_of(align_of::<T>()));
        loop {
            let access_fn = || {
                self.resolve(access).map(|(ptr, len)| {
                    assert!(len >= size_of::<T>());
                    op(ptr.cast())
                })
            };
            let result = match self {
                Self::Kernel { .. } => access_fn(),
                Self::User { .. } => super::rcu::read(access_fn),
            };
            match result {
                Ok(value) => return Ok(value),
                Err(fault) if fault.handle() => continue,
                Err(_) => return Err(Error::PageFault),
            }
        }
    }
}

impl VmReader<'_, Fallible> {
    /// Atomically loads an aligned guest word, resolving a missing page if possible.
    pub fn atomic_load<T: PodAtomic>(&self) -> Result<T> {
        // SAFETY: atomic resolves and retains an aligned readable mapping.
        self.region
            .atomic(Access::Read, |ptr| unsafe { T::load(ptr) })
    }
}

impl VmWriter<'_, Fallible> {
    /// Atomically updates the aligned word addressed by this reader and writer.
    pub fn atomic_compare_exchange<T: PodAtomic + Eq>(
        &self,
        reader: &VmReader,
        old: T,
        new: T,
    ) -> Result<(T, bool)> {
        if reader.remain() < size_of::<T>() {
            return Err(Error::InvalidArgs);
        }
        assert_eq!(reader.region.address(), self.region.address());
        if reader.region.root() != self.region.root() {
            return Err(Error::InvalidArgs);
        }
        // SAFETY: atomic resolves and retains an aligned writable mapping.
        let observed = self.region.atomic(Access::Write, |ptr| unsafe {
            T::compare_exchange(ptr, old, new)
        })?;
        Ok((observed, observed == old))
    }
}
