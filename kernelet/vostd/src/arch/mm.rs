// SPDX-License-Identifier: MPL-2.0

//! The paging system of x86-64, and what this virtual CPU has activated.

use core::{
    arch::{asm, naked_asm},
    sync::atomic::Ordering,
};

use crate::{
    mm::{PagingConstsTrait, PagingLevel},
    vcpu,
};

#[path = "../../../../ostd/src/arch/x86/mm/util.rs"]
mod native;

/// The constants of the 4-level x86-64 paging system.
#[derive(Clone, Debug)]
pub(crate) struct PagingConsts {}

impl PagingConstsTrait for PagingConsts {
    const BASE_PAGE_SIZE: usize = 4096;
    const NR_LEVELS: PagingLevel = 4;
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel = 1;
    const PTE_SIZE: usize = 8;
    const ADDRESS_WIDTH: usize = 48;
    const VA_SIGN_EXT: bool = true;
}

pub(crate) fn is_current_space(id: u64) -> bool {
    // Callers retain the backend, so the id cannot be reused here.
    vcpu::try_vrec().map_or(0, |rec| rec.space.load(Ordering::Relaxed)) == id
}

// Keep the SMAP slots at fixed offsets. Copies and fills use a three-byte
// NOP in the slot where atomic accesses keep their speculation barrier.
macro_rules! user_access {
    (@barrier atomic) => { "lfence" };
    (@barrier plain) => { "nop dword ptr [rax]" };
    ($access:ident, $target:path, $($args:tt)*) => {{
        let result;
        asm!(
            "2:",
            ".pushsection .klet_smap, \"a\", @progbits",
            "",
            ".long 2b - .",
            ".popsection",
            "nop; nop; nop",
            user_access!(@barrier $access),
            "call {target}",
            "nop; nop; nop",
            target = sym $target,
            $($args)*
            lateout("rax") result,
            clobber_abi("C"),
        );
        result
    }};
}

// Empirical limit for small syscall buffers, not an architectural limit.
const MAX_SCALAR_COPY_BYTES: usize = 192;

/// Avoid REP startup for short copies. No word may straddle a page, since
/// the caller needs the exact byte prefix on a fault.
/// Both paths copy forward. Overlapping untyped ranges are allowed but
/// the resulting bytes are unspecified.
///
/// # Safety
/// Requires the same ranges as `__memcpy_fallible` and an open user access window.
#[unsafe(naked)]
unsafe extern "C" fn copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize {
    naked_asm!(
        "lea rax, [rdx - 8]",
        "cmp rax, {limit} - 8",
        "ja {bulk}",
        "test dl, 7",
        "jnz {bulk}",
        // Aligned words cannot straddle pages. For unaligned words the OR
        // bounds both page offsets from above.
        "mov eax, edi",
        "or eax, esi",
        "test al, 7",
        "jz 6f",
        "and eax, {mask}",
        "add eax, edx",
        "cmp eax, {page}",
        "ja {bulk}",
        "6: xor ecx, ecx",
        // Enter halfway through the loop for an odd number of words.
        "test dl, 8",
        "jnz 4f",
        "2: mov rax, [rsi + rcx]",
        "3: mov [rdi + rcx], rax",
        "add rcx, 8",
        "4: mov rax, [rsi + rcx]",
        "5: mov [rdi + rcx], rax",
        "add rcx, 8",
        "cmp rcx, rdx",
        "jb 2b",
        "xor eax, eax",
        "ret",
        // RCX advances only after the store succeeds.
        "7: mov rax, rdx",
        "sub rax, rcx",
        "ret",
        ".pushsection .klet_ex_table, \"aw\", @progbits",
        "",
        ".balign 8",
        ".quad 2b, 7b, 3b, 7b, 4b, 7b, 5b, 7b",
        ".popsection",
        bulk = sym native::__memcpy_fallible,
        limit = const MAX_SCALAR_COPY_BYTES,
        mask = const PagingConsts::BASE_PAGE_SIZE - 1,
        page = const PagingConsts::BASE_PAGE_SIZE,
    )
}

/// # Safety
/// Requires the same range as `__memset_fallible` and an open user access window.
#[unsafe(naked)]
unsafe extern "C" fn fill_user(dst: *mut u8, value: u8, len: usize) -> usize {
    naked_asm!(
        "cmp rdx, 1",
        "jne {bulk}",
        "xor eax, eax",
        "2: mov [rdi], sil",
        "ret",
        "3: mov eax, 1",
        "ret",
        ".pushsection .klet_ex_table, \"aw\", @progbits",
        "",
        ".balign 8",
        ".quad 2b, 3b",
        ".popsection",
        bulk = sym native::__memset_fallible,
    )
}

/// # Safety
/// Both ranges must be valid for their access or lie in user space.
#[inline]
pub(crate) unsafe fn __memcpy_fallible(dst: *mut u8, src: *const u8, len: usize) -> usize {
    // SAFETY: The caller guarantees both ranges for the copy.
    unsafe { user_access!(plain, copy_user, in("rdi") dst, in("rsi") src, in("rdx") len,) }
}

/// # Safety
/// The destination must be writable or lie in user space.
#[inline]
pub(crate) unsafe fn __memset_fallible(dst: *mut u8, value: u8, len: usize) -> usize {
    // SAFETY: The caller guarantees the destination range.
    unsafe { user_access!(plain, fill_user, in("rdi") dst, in("sil") value, in("rdx") len,) }
}

/// # Safety
/// `ptr` must be aligned for `u32`. The word must be readable or in user space.
#[inline]
pub(crate) unsafe fn __atomic_load_fallible(ptr: *const u32) -> u64 {
    // SAFETY: The caller guarantees an aligned word for the load.
    unsafe { user_access!(atomic, native::__atomic_load_fallible, in("rdi") ptr,) }
}

/// # Safety
/// `ptr` must be aligned for `u32`. The word must be writable or in user space.
#[inline]
pub(crate) unsafe fn __atomic_cmpxchg_fallible(ptr: *mut u32, old: u32, new: u32) -> u64 {
    // SAFETY: The caller guarantees an aligned word for compare-exchange.
    unsafe {
        user_access!(atomic, native::__atomic_cmpxchg_fallible, in("rdi") ptr, in("esi") old, in("edx") new,)
    }
}
