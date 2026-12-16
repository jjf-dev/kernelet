# SPDX-License-Identifier: MPL-2.0
#
# The sched kernel's tenant program.
#
# No stack is used, because the kernel proper maps none: every instruction here
# runs out of registers only. The kernel proper puts a role in %rdi before the
# first entry to user mode.
#
#   rdi = 0            spin in user mode without making any system calls
#   rdi = 2            the switch measurement: yield in a tight loop, timing
#                      each yield from user mode with rdtsc, and pass the last
#                      one's cycles to the kernel in rsi on the next yield
#   rdi = other seed   the floating-point test: keep four distinct values in
#                      xmm0..xmm3 across every trip through the kernel and
#                      report the moment one of them changes
#
# System calls the kernel proper understands (its own numbers, not Linux's):
#   3000  yield: give up the processor (rsi: the last yield's cycles, or 0)
#   3001  fpu check-in: the values in xmm0..3 are still right
#   3002  fpu failure

	.global _start
	.section .text
_start:
	cmpq	$2, %rdi
	je	pingpong
	testq	%rdi, %rdi
	jnz	fpu_start

	# --- a plain CPU-bound tenant thread ---------------------------------
cpu_loop:
	pause
	jmp	cpu_loop

	# --- the switch measurement -------------------------------------------
	# The cycles from just before a yield to just after it, read in user mode
	# as the native measurement in runtime/run-sched.c reads them, so that the
	# two are counted from the same point. r12 survives the system call; rax,
	# rdx (rdtsc) and rcx, r11 (syscall) do not need to.
pingpong:
	xorl	%esi, %esi		# no sample yet
1:	rdtsc
	shlq	$32, %rdx
	orq	%rdx, %rax
	movq	%rax, %r12		# t0
	movq	$3000, %rax		# yield, rsi = the previous sample
	syscall
	rdtsc
	shlq	$32, %rdx
	orq	%rdx, %rax
	subq	%r12, %rax
	movq	%rax, %rsi		# this sample, for the next yield
	jmp	1b

	# --- the floating-point tenant thread --------------------------------
	# Four distinct values derived from the seed, one per xmm register. If
	# the kernel proper's FpuContext save/load did not work, another thread's
	# values would show up here.
	# r12..r15, not r8..r11: the `syscall` instruction itself puts the return
	# address in rcx and RFLAGS in r11, so r11 cannot hold anything across it.
fpu_start:
	# Kernel return must preserve the flat user TLS selectors chosen by this thread.
	movw	%ss, %ax
	movw	%ax, %fs
	movw	%ax, %gs

	# A new context must initialize XMM state even if its XSAVE header is empty.
	por	%xmm1, %xmm0
	por	%xmm2, %xmm0
	por	%xmm3, %xmm0
	pxor	%xmm4, %xmm4
	pcmpeqb	%xmm4, %xmm0
	pmovmskb %xmm0, %eax
	cmpl	$0xffff, %eax
	jne	fpu_bad

	# If the host enables protection keys, keep a per-thread value for key 15.
	# The test's code and data use key 0.
	xorl	%r9d, %r9d
	movl	$7, %eax
	xorl	%ecx, %ecx
	cpuid
	testl	$0x10, %ecx		# CPUID.7.0:ECX.OSPKE
	jz	.Lfpu_seed
	incl	%r9d
	movl	%edi, %r8d
	andl	$0x80, %r8d
	shll	$23, %r8d		# key 15 access-disable bit
	movl	%r8d, %eax
	xorl	%ecx, %ecx
	xorl	%edx, %edx
	wrpkru
.Lfpu_seed:
	movq	%rdi, %r12		# r12 = seed
	movabsq	$0x1111111111111111, %rax
	movq	%rdi, %r13
	xorq	%rax, %r13
	movabsq	$0x2222222222222222, %rax
	movq	%rdi, %r14
	xorq	%rax, %r14
	movabsq	$0x3333333333333333, %rax
	movq	%rdi, %r15
	xorq	%rax, %r15

	movq	%r12, %xmm0
	movq	%r13, %xmm1
	movq	%r14, %xmm2
	movq	%r15, %xmm3

fpu_loop:
	movq	$3001, %rax		# check in: the kernel switches threads
	syscall

	testl	%r9d, %r9d
	jz	.Lfpu_check_segments
	xorl	%ecx, %ecx
	rdpkru
	cmpl	%r8d, %eax
	jne	fpu_bad
.Lfpu_check_segments:
	movw	%ss, %dx
	movw	%fs, %ax
	cmpw	%dx, %ax
	jne	fpu_bad
	movw	%gs, %ax
	cmpw	%dx, %ax
	jne	fpu_bad
	movq	%xmm0, %rax
	cmpq	%r12, %rax
	jne	fpu_bad
	movq	%xmm1, %rax
	cmpq	%r13, %rax
	jne	fpu_bad
	movq	%xmm2, %rax
	cmpq	%r14, %rax
	jne	fpu_bad
	movq	%xmm3, %rax
	cmpq	%r15, %rax
	jne	fpu_bad

	movl	$20000, %ecx		# burn a little user time between checks
fpu_burn:
	decl	%ecx
	jnz	fpu_burn
	jmp	fpu_loop

fpu_bad:
	movq	$3002, %rax
	movq	%rax, %rsi		# rsi is ignored; rax carries the news
	movq	$3002, %rax
	syscall
	jmp	fpu_bad
