# Two stacks

[The first kernel we will run](../introduction/the-first-kernel-we-will-run.md) drew a picture: the kernel proper's handler for a user program is a loop inside a function, and its local variables live on a kernel stack across every trip to user mode. This chapter is about why Linux cannot give a carrier such a stack, and how the endovisor gives it one anyway.

## Two kernels, two opinions about the stack

<div class="background">

**Linux: a task's kernel stack.** A Linux task's kernel stack, 16 KiB on x86-64, is empty whenever the task is in user mode. The stack is used whenever the task runs in kernel mode, and it is *empty* while the task is in user mode: a system call builds a few frames on it, and returning to user mode discards them. Linux's exit path relies on this; nothing in Linux can be "in the middle of a function" while its task runs user code. The saved user registers, `pt_regs`, sit at the very top of the stack and are the one thing that survives.

</div>

The kernel proper is built the other way around. A system call resumes the user-mode loop in the stack frame that was there before the program ran. If kernelet code used the carrier's Linux stack, that frame would be discarded the moment the carrier returned to user mode.

The resolution is to give kernelet code stacks of its own. A **kernelet stack** is a block of kernel memory that the endovisor allocates and that the kernelet's tasks run on. The carrier *switches* onto a kernelet stack to run kernelet code and back onto its Linux stack to let Linux return to user mode. Linux's stack is empty exactly when Linux expects it to be, and the kernelet's stack holds the suspended loop exactly as the kernel proper expects.

```mermaid
flowchart TB
    subgraph L[" "]
        direction TB
        l0["<b>the carrier's Linux stack, 16 KiB</b>"] ~~~ l1["pt_regs: the user registers"] --> l2["entry code frames"] --> l3["the hook's frame"] --> l4["klet_enter, parked in klet_resume_user"]
    end
    subgraph B[" "]
        direction TB
        b0["<b>the virtual CPU's bootstrap and IRQ stack, 64 KiB</b>"] ~~~ b1["kernelet_entry"] --> b2["main"] --> b3["Task::run: switched away,<br/>never resumed"]
    end
    subgraph K[" "]
        direction TB
        k0["<b>the task's kernelet stack, 32 KiB</b>"] ~~~ k1["user_task: the loop"] --> k2["loop_with_until()"] --> k3["user_run continuation"]
    end
    L -- "klet_resume_user: into the kernelet" --> B
    B -. "the kernelet's own task switch" .-> K
    K -- "virtual interrupt callbacks" --> B
    B -- "resume interrupted task" --> K
    K -- "klet_user_run: back to Linux" --> L
```

Linux tolerates one task with two stacks better than one might fear:

- Linux's scheduler saves and restores only the stack pointer when it switches tasks, so a carrier can be preempted while on a kernelet stack and resumed there.
- Linux finds the current task through a per-processor pointer, not through the stack.
- An interrupt that arrives while the carrier is on a kernelet stack pushes its frame there and then moves to Linux's per-processor interrupt stack, as it would from any kernel stack.
- `pt_regs` are found from the top of the Linux stack, which does not move.

What Linux does *not* tolerate is kernelet code calling into Linux while on a kernelet stack, for any length of time. Linux's code assumes its own stack: its unwinder and backtraces, its checks that a buffer lies on the task's stack, and its idea of how much room is left. So the rule is: **kernelet code runs on a kernelet stack, and nothing the kernelet or the endovisor calls of Linux runs there**; only Linux's own interrupt and exception entry, and preemption on their way out, use it, and the endovisor's own code runs there only in the few lines that switch.

## The switch

The ordinary C hooks use `klet_resume_user` to enter the guest. The call puts a return address on the Linux stack. The guest saves its own continuation explicitly, so the assembly can resume the guest with a jump. In the opposite direction, `klet_user_run` restores the Linux stack and returns to the same hook.

<div class="background">

**x86-64: return stack buffer.** A processor can predict where a return instruction will go by remembering the addresses following recent calls. Switching stacks and returning to a different caller can defeat that prediction. Pairing the Linux call and return within one hook lets the processor predict the return even though the guest ran in between.

</div>

*Simplified from `endovisor/switch.S`, function `klet_resume_user`.*

```asm
klet_resume_user:
    SAVE_CALLEE
    movq %rsp, (%rdi)
    movq %rsi, %rsp
    movq %rdx, %rax
    RESTORE_CALLEE
    popq %r11
    JMP_NOSPEC r11
```

On this path each side saves RBP, RBX and R12 through R15. The guest stack also holds a continuation address. The endovisor builds the first such frame by hand so that the jump lands on the bootstrap trampoline.

*Simplified from `endovisor/carrier.c`: `klet_coro_prepare`.*

```c
static void klet_coro_prepare(struct klet_carrier *c)
{
	u64 *sp = (u64 *)((char *)c->stack + KLET_VCPU_STACK_SIZE);   /* the top of the stack */

	*--sp = 0;                              /* a fake return address */
	*--sp = (u64)klet_coro_trampoline;      // First continuation.
	*--sp = 0;                              /* rbp */
	*--sp = 0;                              /* rbx */
	*--sp = (u64)c;                         /* r12: the carrier, for the trampoline */
	*--sp = 0;                              /* r13 */
	*--sp = 0;                              /* r14 */
	*--sp = 0;                              /* r15 */
	c->coro_sp = sp;
}
```

The first `klet_resume_user` onto a new stack lands in the kernelet's entry point, through a trampoline. The trampoline moves the carrier pointer from `r12` into the first-argument register and calls `klet_coro_main`, which for virtual CPU 0 is the call to [`kernelet_entry`](the-kernelet-abi.md#how-the-kernelet-starts), on a stack the kernelet owns.

The resume hook makes a [new carrier’s first entry](carriers.md#entering-the-kernelet) through `klet_enter` as the exec completes.
The ordinary C syscall hook also uses this path.
Only a dying coroutine uses `klet_leave` and the one-way `klet_switch`.

### A syscall with no suspended C caller

On a native x86-64 syscall, Linux can finish its C entry work before entering the guest.
When the carrier is the only pending syscall work and kernel stack offset randomization is inactive,
the entry assembly can call `klet_flat_entry` directly.
The return address sits immediately below `pt_regs`.
The entry jumps to `klet_flat_begin` with that return address still in place.
If the carrier needs the ordinary hook, that hook returns directly to Linux.
Otherwise `klet_flat_begin` prepares the carrier and jumps to `klet_flat_resume`.
The assembly derives the parked stack pointer from `pt_regs`, so it discards any temporary C frame before resuming the guest.
No Linux C caller needs its registers preserved across the switch.

The guest may block and resume on a different carrier.
On the way back, `klet_user_run` locates the **current** carrier through the per-CPU record pointer.
The carrier's `flat` flag tells it which Linux stack layout to restore.
For the assembly entry, `klet_flat_end` returns to Linux using the parked return address.
Linux then performs the usual exit checks.
The [user-mode transition](into-user-mode-and-back.md) retains the guest register frame and continuation rules on both paths.

## Where the stacks come from

<div class="background">

**Linux: `vmalloc`.** Linux has two kinds of kernel memory: the direct map, physically contiguous, from `kmalloc` and the page allocator; and the **vmalloc area**, where the kernel builds virtually contiguous ranges out of scattered pages with [`vmalloc()`](https://elixir.bootlin.com/linux/v6.12/source/include/linux/vmalloc.h#L144). Each range is followed by an unmapped *guard page*, so running off the end of one faults instead of silently overwriting its neighbor.

</div>

The endovisor allocates guarded stacks with `vmalloc`. Each task gets twice Linux's `THREAD_SIZE`, or 32 KiB on the standard x86-64 build. This leaves room for guest frames and for Linux interrupt entry and return on the interrupted stack.

Each vCPU gets one 64 KiB stack for boot, including kernel initialization and initramfs setup. Its first task switch abandons the bootstrap frames. From then on the same allocation holds [virtual interrupt callbacks](virtual-interrupts.md#the-upcall) for every task on that vCPU. A task switch never leaves a suspended callback on this stack.

What the guard page buys is less than it seems. A stack that runs off its end faults with a stack pointer that is already bad; delivering a fault pushes a frame onto the very stack that has run out, so the processor cannot deliver it, and Linux halts the machine on the double fault that results. A check at every function entry of the image would catch it before the end; the endovisor has no such check, so a kernel proper with unbounded recursion would halt the host, and the test kernels are written not to recurse.

The endovisor keeps a **pool** of stacks per sandbox: a freed stack goes back to the pool, not to Linux, and the pool is returned whole when the sandbox's last carrier is gone. The reason is a Linux detail a tenant could otherwise turn against the machine: freeing `vmalloc` memory is batched, and the batch ends in a TLB flush on *every* processor, so a kernel that created and ended tasks in a loop would tax processors it is not allowed to run on.

*Simplified from `endovisor/carrier.c`: `klet_kstack_alloc`, `klet_kstack_put`.*

```c
static u64 klet_kstack_alloc(struct klet_inst *inst, size_t size)
{
	list_for_each_entry(k, &inst->kstack_all, link)     /* a free one in the pool? */
		if (!k->busy && k->size == size) { k->busy = true; return (u64)k->base; }

	if (inst->kstack_made >= inst->kstack_max)          /* the pool is bounded: max_tasks + nr_vcpus stacks, from KLET_CREATE */
		return 0;                                       /* vOSTD turns 0 into an out-of-memory error */
	inst->kstack_made++;
	base = __vmalloc(size, GFP_KERNEL_ACCOUNT);   // Charge pool growth to the sandbox.
	k = kzalloc(sizeof(*k), GFP_KERNEL);
	k->base = base; k->size = size; k->busy = true;
	list_add_tail(&k->link, &inst->kstack_all);
	return (u64)base;
}

void klet_kstack_put(struct klet_inst *inst, u64 base)
{
	list_for_each_entry(k, &inst->kstack_all, link)
		if ((u64)k->base == base) { k->busy = false; return; }
}
```

The real function holds the instance's lock around the search and the reservation, so that two virtual CPUs cannot both take the last stack.

Every kernelet stack comes from this pool: the carrier's first one and each task's. The kernelet reaches the pool through two services, `kstack_alloc` and `kstack_free`. The carrier's own first stack, the one `klet_coro_prepare` sets up, comes from the pool; so does the stack of every task the kernel proper creates.

## Services run on the Linux stack

A **crossing**, in this book, is one service call: from kernelet code into the endovisor and back, switching stacks twice. A service call is kernelet code calling the endovisor, and by the rule above it must switch stacks. It cannot use `klet_enter` and `klet_leave`, which hand control over; it needs to call a function and come back. The endovisor has a second, smaller switch for that:

*Simplified from `endovisor/switch.S`: `klet_run_on_linux_stack`.*

```asm
/* void klet_run_on_linux_stack(void *linux_sp, struct klet_svc_args *args) */
klet_run_on_linux_stack:
	pushq	%rbp
	movq	%rsp, %rbp            /* remember the kernelet stack */
	movq	%rdi, %rsp            /* jump onto the Linux stack, below the parked frame */
	andq	$-16, %rsp
	movq	%rsi, %rdi
	call	klet_svc_body         /* the service, on Linux's stack */
	movq	%rbp, %rsp            /* and back */
	popq	%rbp
	RET
```

A service runs on the Linux stack below `linux_sp`, the lowest byte in use.
This boundary protects either the saved C registers or the assembly entry's return address.

Every service in the table except one, `user_run`, goes through a stub: a stub packs the arguments into a small structure, calls `klet_run_on_linux_stack`, and unpacks the result.

*Simplified from `endovisor/carrier.c`: `klet_svc_enter`, `klet_svc_log_write`, `klet_svc_body`.*

```c
static u64 klet_svc_enter(u64 op, u64 a0, u64 a1, u64 a2)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_svc_args args = { .op = op, .a0 = a0, .a1 = a1, .a2 = a2 };

	klet_run_on_linux_stack(c->linux_sp, &args);
	return args.ret;
}

static void klet_svc_log_write(const char *ptr, u64 len)     /* what the service table points at */
{
	klet_svc_enter(KLET_SVC_LOG_WRITE, (u64)ptr, len, 0);
}

void klet_svc_body(struct klet_svc_args *args)                /* runs on the Linux stack */
{
	struct klet_carrier *c = klet_current_carrier();

	c->depth++;                      /* "inside the host": the timer and the sweep read this */
	switch (args->op) {
	case KLET_SVC_LOG_WRITE:
		klet_do_out_write(c->inst, &c->inst->log, (const char *)args->a0, args->a1);   /* to the holder's log file, through a ring */
		break;
	case KLET_SVC_VM_FLUSH:
		args->ret =
			(u64)klet_do_vm_flush(c, args->a0, args->a1, args->a2);
		break;
	/* ... every other service ... */
	}
	c->depth--;
}
```

The `agent_xfer` service uses `klet_svc_enter5` to pass its fourth argument in the same structure.

The endovisor finds the calling carrier from Linux's `current` task and the hooks pointer in it: `klet_current_carrier()` is `container_of(current->carrier_hooks, struct klet_carrier, hooks)` (given a pointer to a field, `container_of` subtracts the field's offset to get the enclosing structure). No service takes a "which kernelet" argument, so a kernelet cannot claim to be another.

The **depth** counter is 1 while a service body runs on the kernelet's behalf, when the carrier may hold Linux's locks. The interrupt return hook (`klet_on_kernel_return()`) and eviction sweep (`klet_sweep()`) check the depth and carrier state before redirecting the instruction pointer.

Two services do not simply return: `user_run`, which leaves the kernelet stack and does not come back until the next hook brings the carrier in, as the next chapter shows; and `stop`, which uses the stub like any service and then leaves forever.

<div class="recap">

**Recap.** Linux unwinds its kernel stack on every return to user mode. The guest keeps its loop on a task stack and runs IRQ callbacks on the vCPU stack. The endovisor jumps to that loop and returns to the Linux hook on the Linux stack. Ordinary services run on the parked Linux stack through `klet_run_on_linux_stack`.

</div>
