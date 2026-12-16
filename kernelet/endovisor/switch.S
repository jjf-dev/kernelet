/* SPDX-License-Identifier: GPL-2.0 */
/*
 * The coroutine switch.
 *
 * Kernelet code for a carrier runs on a kernelet stack (vmalloc'ed, 256 KiB),
 * not on the carrier's 16 KiB Linux stack. This saves the callee-saved
 * registers, swaps rsp, and restores the other stack's callee-saved registers:
 * a plain SysV-ABI function as far as the compiler is concerned, which happens
 * to return on a different stack.
 *
 * Both stacks belong to the same Linux task, and rsp is valid at every
 * instruction, so being preempted in the middle is harmless.
 *
 * objtool cannot follow this, hence OBJECT_FILES_NON_STANDARD_switch.o in the
 * Kbuild file.
 */

#include <linux/linkage.h>
#include <asm/ibt.h>
#include <asm/unwind_hints.h>

/* void klet_switch(void **save_sp, void *new_sp) */
SYM_FUNC_START(klet_switch)
	pushq	%rbp
	pushq	%rbx
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15
	movq	%rsp, (%rdi)
	movq	%rsi, %rsp
	UNWIND_HINT_UNDEFINED
	popq	%r15
	popq	%r14
	popq	%r13
	popq	%r12
	popq	%rbx
	popq	%rbp
	UNWIND_HINT_FUNC
	RET
SYM_FUNC_END(klet_switch)

/*
 * The first thing a fresh coroutine executes. klet_carrier_new() plants this
 * address where klet_switch's `ret` will find it, and the carrier pointer where
 * the `popq %r12` will.
 */
SYM_CODE_START(klet_coro_trampoline)
	UNWIND_HINT_END_OF_STACK
	ENDBR
	movq	%r12, %rdi
	call	klet_coro_main
	/* klet_coro_main never returns. */
	int3
SYM_CODE_END(klet_coro_trampoline)

/*
 * void klet_run_on_linux_stack(void *linux_sp, struct klet_svc_args *args)
 *
 * Runs klet_svc_body(args) on the carrier's Linux stack and comes back. Every
 * service in the table but user_run (which leaves the kernelet stack by itself,
 * through klet_switch) goes through here, stop included, so that no host code
 * ever runs on a kernelet stack.
 *
 * `linux_sp` is where klet_enter's klet_switch parked the Linux stack, i.e. the
 * lowest byte of it that is in use; everything below is free. The call is
 * direct, so no retpoline thunk is needed.
 */
SYM_FUNC_START(klet_run_on_linux_stack)
	pushq	%rbp
	movq	%rsp, %rbp
	movq	%rdi, %rsp
	andq	$-16, %rsp
	movq	%rsi, %rdi
	call	klet_svc_body
	movq	%rbp, %rsp
	popq	%rbp
	RET
SYM_FUNC_END(klet_run_on_linux_stack)

/*
 * The eviction exit stub.
 *
 * The sweep's hrtimer callback points the interrupted regs->ip here, so this is
 * entered by the interrupt's own `iret`, on the kernelet stack, at whatever rsp
 * the kernelet happened to have. Realign and make the ordinary switch back to
 * the carrier's Linux stack, never to return.
 */
SYM_CODE_START(klet_exit_stub)
	UNWIND_HINT_END_OF_STACK
	ENDBR
	cld	/* An asynchronous exit can interrupt a backward copy. */
	andq	$-16, %rsp
	call	klet_evict_leave
	/* klet_evict_leave never returns. */
	int3
SYM_CODE_END(klet_exit_stub)

// Entered by interrupt return at an arbitrary guest instruction. Preserve
// all GPRs and flags. Reserve the return slot with LEA before saving flags
// because SUB would change them. The image is built without a red zone.
// RBP holds the guest frame across both calls and the Linux stack switch.
SYM_CODE_START(klet_yield_stub)
	UNWIND_HINT_END_OF_STACK
	ENDBR
	leaq	-8(%rsp), %rsp		/* the return address slot; not subq, see above */
	pushfq
	cld	/* The C handler requires DF clear; popfq restores the saved value. */
	pushq	%rax
	pushq	%rcx
	pushq	%rdx
	pushq	%rbx
	pushq	%rbp
	pushq	%rsi
	pushq	%rdi
	pushq	%r8
	pushq	%r9
	pushq	%r10
	pushq	%r11
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15

	movq	%rsp, %rbp		/* rbp is saved above, so it is scratch now */
	andq	$-16, %rsp
	call	klet_yield_linux_sp
	movq	%rax, %rsp
	andq	$-16, %rsp
	call	klet_yield_body		/* 0: leave for good; else the ip to resume */
	movq	%rbp, %rsp

	testq	%rax, %rax
	jz	klet_exit_stub
	movq	%rax, 128(%rsp)		/* the return address slot at S-8 */

	popq	%r15
	popq	%r14
	popq	%r13
	popq	%r12
	popq	%r11
	popq	%r10
	popq	%r9
	popq	%r8
	popq	%rdi
	popq	%rsi
	popq	%rbp
	popq	%rbx
	popq	%rdx
	popq	%rcx
	popq	%rax
	popfq
	RET
SYM_CODE_END(klet_yield_stub)
