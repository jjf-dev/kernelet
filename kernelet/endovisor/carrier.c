// SPDX-License-Identifier: GPL-2.0
/*
 * vCPU carriers, the coroutine, the carrier hooks, and the service table.
 *
 * The whole control flow of a carrier is here:
 *
 *   holder                vCPU 0 carrier            vCPU 1 carrier
 *   ------                --------------            --------------
 *   KLET_CREATE
 *   fork, fork ---------> execveat(exec fd 0)       execveat(exec fd 1)
 *                          load_binary(): arrive     load_binary(): arrive
 *                          resume hook:              resume hook:
 *                            wait for every vCPU       wait for vcpu_boot
 *                          klet_enter() -> coroutine
 *                            kernelet_entry()
 *                              __ostd_main() -> main()
 *                                inject_scheduler
 *                                register_ap_entry
 *                                  -> vcpu_boot(1) --> (was waiting) klet_enter()
 *                                                        vcpu_entry(1)
 *                                                          idle loop / tasks
 *                                Task::run, Task::yield_now
 *                                  -> OSTD's own scheduler, OSTD's own stacks
 *                                     user_run
 *                          <- Linux stack
 *                          resume hook: adopt the space's mm, apply regs, iret
 *                          syscall hook: -> coroutine
 *   read(sandbox_fd, &exit, sizeof(exit)) ...
 *
 * A carrier switches stacks at the host boundary. Service wrappers save the
 * guest stack, run klet_svc_body on the Linux stack and check for eviction
 * before returning. Guest guards stay with the vCPU across these calls and
 * across Linux context switches.
 *
 * When the last carrier's lifeline closes, klet_sandbox_gone() releases
 * the sandbox's address spaces and kernelet-stack pool.
 */

#include <linux/cgroup.h>
#include <linux/compat.h>
#include <linux/delay.h>
#include <linux/entry-common.h>
#include <linux/fdtable.h>
#include <linux/file.h>
#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/memcontrol.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/preempt.h>
#include <linux/resume_user_mode.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/signal.h>
#include <linux/slab.h>
#include <linux/thread_info.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <linux/freezer.h>
#include <linux/hrtimer.h>

#include <asm/asm.h>
#include <asm/cpufeature.h>
#include <asm/cpuid/types.h>
#include <asm/fpu/api.h>
#include <asm/fpu/xstate.h>
#include <asm/fsgsbase.h>
#include <asm/gsseg.h>
#include <asm/msr.h>
#include <asm/processor.h>
#include <asm/ptrace.h>
#include <asm/segment.h>
#include <asm/trapnr.h>

#include <linux/net.h>
#include "kernelet.h"

/* ------------------------------------------------------------------ */
/* Carrier records                                                    */
/* ------------------------------------------------------------------ */

static u64 klet_kstack_alloc(struct klet_inst *inst, size_t size);

struct klet_carrier *klet_carrier_get(struct klet_carrier *c)
{
	refcount_inc(&c->refs);
	return c;
}

/*
 * A carrier record has two references for as long as its carrier lives: the
 * carrier's own, taken by klet_carrier_new() and dropped by
 * klet_carrier_lifeline_closed(), and the lifeline file's, dropped when the
 * file is released. Anyone else who looks a carrier up (a kick) takes one of
 * its own under inst->lock.
 */
void klet_carrier_put(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;

	if (!refcount_dec_and_test(&c->refs))
		return;
	if (c->task)
		put_task_struct(c->task);
	kvfree(c->allocation);
	atomic_inc(&klet_totals.carriers_freed);
	klet_inst_put(inst);
}

/*
 * Builds the bootstrap coroutine stack so that the first klet_resume_user() into it
 * lands in klet_coro_trampoline with the carrier in %r12.
 */
static void klet_coro_prepare(struct klet_carrier *c)
{
	u64 *sp = (u64 *)((char *)c->stack + KLET_VCPU_STACK_SIZE);

	*--sp = 0; /* fake return address */
	*--sp = (u64)klet_coro_trampoline; // Initial jump target.
	*--sp = 0; /* rbp */
	*--sp = 0; /* rbx */
	*--sp = (u64)c; /* r12: the carrier */
	*--sp = 0; /* r13 */
	*--sp = 0; /* r14 */
	*--sp = 0; /* r15 */
	c->coro_sp = sp;
	c->state = KLET_NEW;
}

static bool klet_test_fail_carrier;
module_param(klet_test_fail_carrier, bool, 0600);
MODULE_PARM_DESC(klet_test_fail_carrier,
		 "fail carrier allocation when test hooks are enabled");

static bool klet_test_pause_carrier;
module_param(klet_test_pause_carrier, bool, 0600);
MODULE_PARM_DESC(klet_test_pause_carrier,
		 "pause carrier allocation after admission for the cgroup test");

// Allocate the record and its static cells in the sandbox's memory cgroup.
static struct klet_carrier *klet_carrier_alloc(struct klet_inst *inst)
{
	const size_t header = offsetof(struct klet_carrier, cpu_local);
	struct cgroup_subsys_state *css;
	struct mem_cgroup *previous;
	struct klet_carrier *c;
	size_t align, size, prefix;
	u8 *raw;

	if (klet_test_hooks) {
		// Bound the wait even if the test process exits early.
		for (int i = 0; READ_ONCE(klet_test_pause_carrier); i++) {
			if (i == 1000)
				return NULL;
			msleep(5);
		}
		if (READ_ONCE(klet_test_fail_carrier))
			return NULL;
	}

	// The carrier is not counted yet.
	// Pin the effective memory controller and snapshot the layout before
	// teardown can drop `inst->cgrp` and release the image kind.
	spin_lock(&inst->lock);
	if (inst->dying) {
		spin_unlock(&inst->lock);
		return NULL;
	}
	css = cgroup_get_e_css(inst->cgrp, &memory_cgrp_subsys);
	align = max_t(size_t, __alignof__(struct klet_carrier),
		      inst->kind->cpu_local_align);
	size = struct_size(c, cpu_local, inst->kind->cpu_local_size);
	spin_unlock(&inst->lock);

	// Put the padding before the carrier so the cells immediately follow
	// the vCPU record. A multiple of `align` also gives `kmalloc` the
	// required alignment for small allocations.
	prefix = ALIGN(header, align) - header;
	size = ALIGN(size + prefix, align);
	previous = set_active_memcg(mem_cgroup_from_css(css));
	raw = size <= PAGE_SIZE ?
		      kzalloc(size, GFP_KERNEL_ACCOUNT) :
		      __vmalloc(size, GFP_KERNEL_ACCOUNT | __GFP_ZERO);
	set_active_memcg(previous);
	css_put(css);
	if (!raw)
		return NULL;
	c = (void *)(raw + prefix);
	c->allocation = raw;
	return c;
}

static bool klet_on_syscall(struct pt_regs *regs);

struct klet_carrier *klet_carrier_new(struct klet_inst *inst, int vcpu)
{
	struct klet_carrier *c = klet_carrier_alloc(inst);

	if (!c)
		return NULL;
	c->hooks = klet_carrier_hooks;
	c->inst = inst;
	c->vcpu = vcpu;
	refcount_set(&c->refs, 1);
	INIT_LIST_HEAD(&c->link);
	init_waitqueue_head(&c->idle_wq);

	/* The kernelet's own view of this virtual CPU. */
	c->vrec.vcpu_id = vcpu;
	c->vrec.nr_vcpus = inst->nr_vcpus;
	atomic_set(&c->vrec.pending, 0);
	/*
	 * Masked, as a processor comes out of reset with IF clear: vOSTD unmasks
	 * once it can take a virtual interrupt, vCPU 0 right after kernelet_entry
	 * has published the GS displacement and the others first thing in
	 * vcpu_entry. Unmasked from the start, the return hook could redirect a
	 * carrier preempted in the first instructions of kernelet_entry into the
	 * upcall stub before vOSTD can find its own record (the upcall then
	 * reads the per-processor area at offset 0): seen once, with two
	 * sandboxes booting at the same time.
	 */
	c->vrec.irq_off = KLET_IRQ_EXPLICIT;
	/* OSTD's preemption word starts at "no guards, no preemption wanted". */
	c->vrec.preempt_info = 0x80000000u;
	c->state = KLET_NEW;

	/*
	 * Counted under the lock, together with the test of `dying` that every
	 * end of the sandbox sets under it (klet_end), and before anything is
	 * taken from the sandbox: either this carrier is counted first, and the
	 * sandbox cannot have exited until it is gone, or the sandbox was marked
	 * dying first, and this carrier never starts. A carrier must not have
	 * taken a stack from the pool before it is counted: an exit decided
	 * without it would give that stack back to vmalloc under it.
	 */
	c->task = get_task_struct(current);
	spin_lock(&inst->lock);
	if (inst->dying) {
		spin_unlock(&inst->lock);
		put_task_struct(c->task);
		kvfree(c->allocation);
		return NULL;
	}
	// Old images never import live TLS. They always use the full snapshot.
	if ((inst->kind->boot_requirements & KLET_BOOT_DEFER_TLS) &&
	    boot_cpu_has(X86_FEATURE_FSGSBASE)) {
		c->hooks.on_syscall = klet_on_syscall;
		c->hooks.flat_entry = klet_flat_entry;
	}
	klet_inst_get(inst); /* the record's, dropped when it is freed */
	list_add_tail(&c->link, &inst->carriers);
	atomic_inc(&inst->nr_carriers);
	spin_unlock(&inst->lock);
	atomic_inc(&klet_totals.carriers_made);

	/*
	 * Counted, so the sandbox's stacks stay until this carrier is gone. A
	 * failure from here on is a carrier that dies before it starts: it goes
	 * through the death notice, which gives back what was taken, uncounts
	 * it, ends the sandbox if it is live, and frees the sandbox's holdings if
	 * this was its last carrier.
	 */
	c->stack = (void *)(unsigned long)klet_kstack_alloc(
		inst, KLET_VCPU_STACK_SIZE);
	if (c->stack)
		c->fpu_stage = (void *)__get_free_page(GFP_KERNEL | __GFP_ZERO);
	if (!c->stack || !c->fpu_stage) {
		pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d): no %s for it\n",
			inst->slot, vcpu, current->pid,
			c->stack ? "FPU staging page" : "kernelet stack");
		klet_carrier_lifeline_closed(c);
		return NULL;
	}
	klet_coro_prepare(c);
	// This stack stays with the vCPU across guest task switches.
	c->vrec.stack_limit = (u64)(unsigned long)c->stack;
	c->vrec.irq_stack_top = c->vrec.stack_limit + KLET_VCPU_STACK_SIZE;
	c->vrec.irq_stack_size = KLET_VCPU_STACK_SIZE;
	c->vrec.task_stack_size = KLET_TASK_STACK_SIZE;
	return c;
}

/*
 * Attaches the carrier to the current task: this is what makes it a carrier.
 * Installs the carrier's lifeline too, an open file of the endovisor in the
 * carrier's own descriptor table whose ->release is Linux's notice that the
 * carrier has died, however it died.
 */
int klet_carrier_attach(struct klet_carrier *c)
{
	struct file *file;
	int fd;

	file = klet_lifeline_create(c);
	if (IS_ERR(file))
		return PTR_ERR(file);

	fd = get_unused_fd_flags(0);
	if (fd < 0) {
		/*
		 * The caller sends the death notice itself, so the file's release
		 * must not send a second one: it gives back only its reference.
		 */
		file->private_data = NULL;
		fput(file);
		klet_carrier_put(c);
		return fd;
	}
	fd_install(fd, file);

	current->carrier_hooks = &c->hooks;
	set_syscall_work(KERNELET);
	return 0;
}

// Take a hardware snapshot while the caller pins the carrier.
static struct klet_tls klet_read_tls(void)
{
	struct klet_tls tls;

	savesegment(fs, tls.fsindex);
	savesegment(gs, tls.gsindex);
	tls.fs = x86_fsbase_read_cpu();
	tls.gs = x86_gsbase_read_cpu_inactive();
	return tls;
}

// Install user TLS in hardware and in Linux's context-switch state.
// With null selectors on FSGSBASE machines only the bases can differ.
// Teardown passes no live snapshot and performs a full restore.
static __always_inline void klet_set_tls(const struct klet_tls *from,
					 const struct klet_tls *to)
{
	if (from && boot_cpu_has(X86_FEATURE_FSGSBASE) && !from->fsindex &&
	    !from->gsindex && !to->fsindex && !to->gsindex) {
		if (from->fs != to->fs)
			x86_fsbase_write_cpu(to->fs);
		if (from->gs != to->gs)
			x86_gsbase_write_cpu_inactive(to->gs);
	} else {
		loadsegment(fs, to->fsindex);
		load_gs_index(to->gsindex);
		x86_fsbase_write_cpu(to->fs);
		x86_gsbase_write_cpu_inactive(to->gs);
	}
	current->thread.fsindex = to->fsindex;
	current->thread.gsindex = to->gsindex;
	current->thread.fsbase = to->fs;
	current->thread.gsbase = to->gs;
}

// Called with preemption disabled on the first schedule-out or guest read.
void klet_capture_tls(struct klet_carrier *c)
{
	c->deferred_tls = klet_read_tls();
	WRITE_ONCE(c->tls_captured, true);
}

// The saved host selectors are stable until the next TLS installation.
// Userspace can change its own selectors at any time, so read those on entry.
static void klet_set_tls_owner(struct klet_carrier *c, bool guest)
{
	c->guest_tls_installed = guest;
	c->can_defer_tls = guest && !c->host_tls.fsindex &&
			   !c->host_tls.gsindex;
}

static void klet_exit_user_tls(struct klet_carrier *c)
{
	preempt_disable();
	WRITE_ONCE(c->tls_deferred, false);
	klet_set_tls(NULL, &c->host_tls);
	klet_set_tls_owner(c, false);
	preempt_enable();
	c->user_live = false;
}

/*
 * Unbinds the carrier from its Linux task. The record itself lives until the
 * lifeline is closed.
 */
static void klet_detach(struct klet_carrier *c)
{
	if (c->guest_tls_installed)
		klet_exit_user_tls(c);
	clear_syscall_work(KERNELET);
	current->carrier_hooks = NULL;

	klet_sched_detach(c);
	klet_leave_space(c);

	{
		void *stack = xchg(&c->stack, NULL);
		void *stage = xchg(&c->fpu_stage, NULL);
		struct mm_struct *mm = xchg(&c->blank_mm, NULL);

		if (stack) {
			c->coro_sp = NULL;
			c->state = KLET_DEAD;
			klet_kstack_put(c->inst, (u64)(unsigned long)stack);
		}
		if (stage)
			free_page((unsigned long)stage);
		if (mm)
			mmput(mm);
	}
}

// Remove all tenant mappings once the last carrier has gone.
// The grant, including the guest heap, survives until the last descriptor
// closes and `klet_sandbox_destroy()` releases the backing pages.
void klet_sandbox_gone(struct klet_inst *inst)
{
	unsigned int stacks, busy;

	klet_spaces_destroy(inst);
	stacks = klet_kstack_pool_destroy(inst, &busy);
	pr_info("kernelet: sandbox %d is gone: %u kernelet stack(s) returned to vmalloc (%u still in use)\n",
		inst->slot, stacks, busy);
}

/* The lifeline was closed: this is the death notice. */
void klet_carrier_lifeline_closed(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;
	struct klet_vcpu_slot *vs = &inst->vslot[c->vcpu];
	bool live, last, claim = false;

	/*
	 * A carrier killed from outside while in user mode dies in Linux's exit
	 * path without a hook ever running again, so klet_detach() never ran
	 * for it. Whatever detach did not release is released here, which runs
	 * however the carrier died (the lifeline's last fput() in exit_files()
	 * defers its release to task work, so it runs from exit_task_work(), in
	 * the dying task's context): the blank mm's reference, and with it the module
	 * reference its binfmt holds, the kernelet stack and the FPU staging page.
	 * Before the carrier is uncounted: once the count is 0, the sandbox may
	 * exit, and its exit gives the whole stack pool back.
	 */
	{
		struct mm_struct *mm = xchg(&c->blank_mm, NULL);
		void *stack = xchg(&c->stack, NULL);
		void *stage = xchg(&c->fpu_stage, NULL);

		if (stack)
			klet_kstack_put(inst, (u64)(unsigned long)stack);
		if (stage)
			free_page((unsigned long)stage);
		if (mm) {
			pr_info("kernelet: sandbox %d: vcpu %d carrier died without detaching; its records released\n",
				inst->slot, c->vcpu);
			mmput(mm);
		}
	}

	spin_lock(&inst->lock);
	list_del_init(&c->link);
	if (inst->vcpus[c->vcpu] == c)
		inst->vcpus[c->vcpu] = NULL;
	if (vs->pid == c->task->pid) {
		vs->state = KLET_VCPU_GONE;
		vs->run_ns = c->task->se.sum_exec_runtime;
#ifdef CONFIG_SCHED_INFO
		vs->stolen_ns = c->task->sched_info.run_delay;
#endif
	}
	live = !inst->dying;
	last = atomic_dec_and_test(&inst->nr_carriers);
	if (!live)
		klet_check_exited_locked(inst, &claim);
	spin_unlock(&inst->lock);

	pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) lifeline closed%s\n",
		inst->slot, c->vcpu, c->task ? c->task->pid : 0,
		last ? ", the last one" :
		live ? ", the sandbox is dying" :
		       "");

	/*
	 * A carrier's death while the sandbox is live is the sandbox's death:
	 * killed by the OOM killer or an operator, it takes its virtual CPU
	 * with it, and the others would spin for ever on whatever locks it
	 * held. klet_end() kills the rest, arms the eviction sweep, and, if this
	 * was the last carrier, has the sandbox exit; for a sandbox that was
	 * dying already, the last carrier's death is its exit.
	 */
	if (live)
		klet_end(inst, KLET_END_KILLED, 0, KLET_KILLED_CARRIER_LOST);
	else if (claim)
		klet_sandbox_exited(inst);

	/*
	 * The carrier's own reference, and with it, once the lifeline file has
	 * given back its own, the record and the task_struct reference it holds.
	 *
	 * Nothing may still reach the record through the task first. A carrier
	 * killed in user mode never ran klet_detach(): its task_struct still
	 * points at the hooks, and its preempt notifier is still registered, and
	 * both would be used after the free, by the watch timer's and the sweep's
	 * look at `current` in the rest of do_exit(), and by the final
	 * schedule()'s sched_out notifier. The lifeline is released in
	 * exit_task_work(), in the dying task's own context, before that final
	 * schedule(), so they are undone here. A notifier may only be
	 * unregistered by its own task: if the lifeline is released anywhere
	 * else (a copy of the descriptor taken with pidfd_getfd(), closed after
	 * the carrier died), a record still attached is kept rather than freed,
	 * and the unload counts it.
	 */
	if (c->task == current) {
		int sig = current->exit_code & 0x7f;

		/*
		 * Every carrier ends by a signal; SIGKILL is the endovisor's own
		 * and the operator's, anything else is Linux's verdict on the
		 * carrier (seccomp's SIGSYS, say), so it is worth saying.
		 */
		if ((current->flags & PF_EXITING) && sig && sig != SIGKILL)
			pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) ended by signal %d\n",
				inst->slot, c->vcpu, current->pid, sig);
		clear_syscall_work(KERNELET);
		WRITE_ONCE(current->carrier_hooks, NULL);
		barrier();
		klet_sched_detach(c);
	}
	if (!c->pnotifier_on &&
	    !(c->task && READ_ONCE(c->task->carrier_hooks) == &c->hooks))
		klet_carrier_put(c);
	else
		pr_warn("kernelet: sandbox %d: vcpu %d carrier record (pid %d) released away from its task; kept\n",
			inst->slot, c->vcpu, c->task ? c->task->pid : 0);
}

/*
 * The carrier gives up. Clears the hooks pointer, frees the coroutine and kills itself:
 * returning to user mode is not an option, because the registers on the way out
 * belong to the kernelet and may be nonsense by now.
 */
void klet_carrier_die(struct klet_carrier *c)
{
	pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) dying%s%s\n",
		c->inst->slot, c->vcpu, current->pid,
		c->killed_in ? ", killed in " :
		c->evicted   ? " (evicted)" :
			       "",
		c->killed_in ? c->killed_in : "");
	klet_detach(c);
	if (!fatal_signal_pending(current))
		force_sig(SIGKILL);
}

/* ------------------------------------------------------------------ */
/* The kernelet-stack pool                                            */
/* ------------------------------------------------------------------ */

/*
 * Task and vCPU stacks come from a per-sandbox pool that
 * is not given back to vmalloc until the sandbox is destroyed, and then whole:
 * when its last carrier is gone (klet_sandbox_gone), the stacks the kernelet
 * still had in use with the rest.
 *
 * The reason is the host's, not the kernelet's: a kernel that forks and exits
 * churns task stacks, and every vfree() of a vmalloc area eventually costs the
 * whole machine a lazy-purge TLB shootdown. A pool costs the sandbox a few
 * megabytes of address space and the machine nothing, and it makes the cost of
 * creating a kernelet task a list operation.
 */
struct klet_kstack {
	struct list_head link;
	void *base;
	size_t size;
	bool busy;
};

static u64 klet_kstack_alloc(struct klet_inst *inst, size_t size)
{
	struct klet_kstack *k;
	void *base;

	spin_lock(&inst->lock);
	list_for_each_entry(k, &inst->kstack_all, link)
	{
		if (!k->busy && k->size == size) {
			k->busy = true;
			spin_unlock(&inst->lock);
			return (u64)(unsigned long)k->base;
		}
	}
	/*
	 * A new stack: within the pool's bound, reserved before the allocation
	 * so that two vCPUs cannot both take the last one. Beyond the bound the
	 * answer is 0, which vOSTD turns into Error::NoMemory.
	 */
	if (inst->kstack_made >= inst->kstack_max) {
		spin_unlock(&inst->lock);
		return 0;
	}
	inst->kstack_made++;
	inst->kstack_total++;
	spin_unlock(&inst->lock);

	/*
	 * vmalloc's own guard page is the stack's guard page. The pages are
	 * charged to the memory cgroup of the carrier that asked, which is the
	 * sandbox's.
	 */
	base = __vmalloc(size, GFP_KERNEL_ACCOUNT);
	k = base ? kzalloc(sizeof(*k), GFP_KERNEL) : NULL;
	if (!k) {
		vfree(base);
		spin_lock(&inst->lock);
		inst->kstack_made--;
		inst->kstack_total--;
		spin_unlock(&inst->lock);
		return 0;
	}
	k->base = base;
	k->size = size;
	k->busy = true;
	spin_lock(&inst->lock);
	list_add_tail(&k->link, &inst->kstack_all);
	spin_unlock(&inst->lock);
	return (u64)(unsigned long)base;
}

void klet_kstack_put(struct klet_inst *inst, u64 base)
{
	struct klet_kstack *k;

	if (!base)
		return;
	spin_lock(&inst->lock);
	list_for_each_entry(k, &inst->kstack_all, link)
	{
		if ((u64)(unsigned long)k->base == base) {
			k->busy = false;
			spin_unlock(&inst->lock);
			return;
		}
	}
	spin_unlock(&inst->lock);
	pr_warn("kernelet: kstack_free of %#llx, which is not ours\n", base);
}

/*
 * Gives the whole pool back to vmalloc, busy stacks too: called once no
 * carrier is left, when nothing can be running on any of them. Returns how
 * many stacks it freed, and in *busy how many of those the kernelet had not
 * given back. The pool is left empty and usable.
 */
unsigned int klet_kstack_pool_destroy(struct klet_inst *inst,
				      unsigned int *busy)
{
	struct klet_kstack *k, *tmp;
	unsigned int n = 0, in_use = 0;
	LIST_HEAD(dead);

	spin_lock(&inst->lock);
	list_splice_init(&inst->kstack_all, &dead);
	inst->kstack_made = 0;
	spin_unlock(&inst->lock);

	list_for_each_entry_safe(k, tmp, &dead, link)
	{
		list_del(&k->link);
		if (k->busy)
			in_use++;
		vfree(k->base);
		kfree(k);
		n++;
	}
	spin_lock(&inst->lock);
	inst->kstack_returned += n;
	spin_unlock(&inst->lock);
	if (busy)
		*busy = in_use;
	return n;
}

/* ------------------------------------------------------------------ */
/* The coroutine                                                      */
/* ------------------------------------------------------------------ */

/* Runs on the Linux stack: gives control to the vCPU's kernelet code. */
static void klet_enter(struct klet_carrier *c, u64 run_ret)
{
	c->state = KLET_RUNNING;
	c->depth = 0;
	klet_resume_user(&c->linux_sp, c->coro_sp, run_ret);
}

/* Runs on a kernelet stack: gives control back to the Linux stack. */
static void klet_leave(struct klet_carrier *c, enum klet_cstate state)
{
	c->state = state;
	klet_switch(c, c->linux_sp);
}

/* The body of a vCPU's bootstrap coroutine. Entered from klet_coro_trampoline. */
void klet_coro_main(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;

	// The sandbox maps and relocates its image after carriers are created.
	// Initialize this copy once, before the vCPU can run guest code.
	memcpy(c->cpu_local, inst->image_base + inst->kind->cpu_local_offset,
	       inst->kind->cpu_local_size);
	if (c->vcpu == 0)
		inst->entry->kernelet_entry(&inst->boot, &klet_services);
	else
		inst->entry->vcpu_entry(c->vcpu);

	/* The kernelet came back out of its entry point. Abandon this stack. */
	for (;;)
		klet_leave(c, KLET_DEAD);
}

/*
 * Called from klet_exit_stub, on a kernelet stack, after the return hook or sweep
 * pointed the interrupted instruction pointer at the stub. The only thing left to
 * do is the ordinary switch back, with a flag that says "do not come back".
 *
 * Guest guards belong to the abandoned vCPU and require no host cleanup.
 */
void klet_evict_leave(void)
{
	struct klet_carrier *c = klet_current_carrier();

	c->evicted = true;
	for (;;)
		klet_leave(c, KLET_DEAD);
}

/* ------------------------------------------------------------------ */
/* Registers                                                          */
/* ------------------------------------------------------------------ */

/*
 * The RFLAGS bits a kernelet may ask for. IOPL, NT, VM, VIF and VIP are
 * dropped; IF is forced on so that the carrier stays interruptible in user mode,
 * and the always-one bit 1 is set.
 */
#define KLET_RFLAGS_USER                                                 \
	(X86_EFLAGS_CF | X86_EFLAGS_PF | X86_EFLAGS_AF | X86_EFLAGS_ZF | \
	 X86_EFLAGS_SF | X86_EFLAGS_TF | X86_EFLAGS_DF | X86_EFLAGS_OF | \
	 X86_EFLAGS_AC | X86_EFLAGS_RF | X86_EFLAGS_ID)

// Only guest-accessible, flat GDT descriptors can be loaded by the carrier.
// Mask only RPL: an LDT index or a host-only GDT selector must fail.
static bool klet_user_selector(u16 selector)
{
	switch (selector & ~SEGMENT_RPL_MASK) {
	case 0:
	case __USER_DS & ~SEGMENT_RPL_MASK:
	case __USER_CS & ~SEGMENT_RPL_MASK:
	case __USER32_CS & ~SEGMENT_RPL_MASK:
		return true;
	default:
		return false;
	}
}

// Remember the hardware TLS only for the lifetime of one syscall hook.
// The guest can switch threads, so the next context may request different bases.
struct klet_syscall_tls {
	struct klet_tls live;
	unsigned long switches;
};

// Count both voluntary and involuntary switches of the carrier.
// The caller disables preemption while sampling the count and TLS together.
static unsigned long klet_switch_count(void)
{
	return READ_ONCE(current->nvcsw) + READ_ONCE(current->nivcsw);
}

static __always_inline bool
klet_install_guest_tls(struct klet_carrier *c,
		       const struct klet_syscall_tls *saved)
{
	struct klet_user_ctx *x = c->ctx;
	struct klet_tls from;
	struct klet_tls guest = {
		.fs = READ_ONCE(x->fs_base),
		.gs = READ_ONCE(x->gs_base),
		.fsindex = READ_ONCE(x->fsindex),
		.gsindex = READ_ONCE(x->gsindex),
	};
	u8 bits = boot_cpu_has(X86_FEATURE_FSGSBASE) &&
				  boot_cpu_data.x86_vendor == X86_VENDOR_INTEL ?
			  boot_cpu_data.x86_virt_bits :
			  __VIRTUAL_MASK_SHIFT + 1;

	// Segment-base writes require canonical addresses. Without FSGSBASE,
	// Linux also identifies kernel GS in paranoid_entry() by its sign bit.
	if (!__is_canonical_address(guest.fs, bits) ||
	    !__is_canonical_address(guest.gs, bits) ||
	    !klet_user_selector(guest.fsindex) ||
	    !klet_user_selector(guest.gsindex) ||
	    (!boot_cpu_has(X86_FEATURE_FSGSBASE) &&
	     ((s64)guest.gs < 0 || (guest.fsindex > 3 && guest.fs) ||
	      (guest.gsindex > 3 && guest.gs)))) {
		c->exc_trap = X86_TRAP_GP;
		c->exc_error = 0;
		c->exc_addr = 0;
		c->exc_pending = true;
		set_thread_flag(TIF_NOTIFY_RESUME);
		return false;
	}

	preempt_disable();
	// The syscall hook keeps the user bases installed only with FSGSBASE
	// and null selectors. Guest kernel code and host services leave those
	// bases alone. Reread them if Linux switched the carrier out.
	if (saved && c->guest_tls_installed &&
	    saved->switches == klet_switch_count())
		from = saved->live;
	else
		from = klet_read_tls();

	if (!c->guest_tls_installed)
		c->host_tls = from;
	klet_set_tls(&from, &guest);
	klet_set_tls_owner(c, true);
	preempt_enable();
	return true;
}

// vOSTD also accesses the return frame in place. Keep its offsets in sync.
static_assert(offsetof(struct pt_regs, orig_ax) ==
	      sizeof_field(struct klet_user_ctx, general));
static_assert(offsetof(struct pt_regs, ax) ==
	      offsetof(struct klet_general_regs, ax));
static_assert(offsetof(struct pt_regs, ip) == 16 * sizeof(u64));
static_assert(offsetof(struct pt_regs, flags) == 18 * sizeof(u64));
static_assert(offsetof(struct pt_regs, sp) == 19 * sizeof(u64));
static_assert(offsetof(struct klet_user_ctx, gp_regs) == 22 * sizeof(u64));
static_assert(sizeof(struct klet_user_ctx) == 224);

// Enforce the host return constraints even when the guest borrowed pt_regs.
static __always_inline void klet_finalize_user_regs(struct klet_carrier *c,
						    struct pt_regs *regs)
{
	regs->flags = (regs->flags & KLET_RFLAGS_USER) | X86_EFLAGS_IF |
		      X86_EFLAGS_FIXED;
	regs->cs = __USER_CS;
	regs->ss = __USER_DS;
	/* Never let Linux's system-call restart logic fire on a carrier. */
	regs->orig_ax = -1;
	c->user_live = true;
}

// Publish the selected context in `pt_regs` and mark it live there.
static __always_inline void klet_publish_user_regs(struct klet_carrier *c,
						   struct pt_regs *regs)
{
	struct klet_user_ctx *x = c->ctx;

	if (x->gp_regs == &x->general) {
		memcpy(regs, &x->general, sizeof(x->general));
		regs->ip = x->rip;
		regs->sp = x->rsp;
		regs->flags = x->rflags;
	}
	klet_finalize_user_regs(c, regs);
}

static noinline void
klet_install_user_context(struct klet_carrier *c, struct pt_regs *regs,
			  const struct klet_syscall_tls *saved)
{
	if (!klet_install_guest_tls(c, saved))
		return;
	klet_publish_user_regs(c, regs);
}

// Lend the syscall frame to the context until the carrier needs it back.
// Linux saved the syscall number in `orig_ax` and put `-ENOSYS` in `ax`.
static __always_inline void klet_regs_to_ctx(struct klet_user_ctx *x,
					     struct pt_regs *regs)
{
	regs->ax = regs->orig_ax;
	x->gp_regs = (struct klet_general_regs *)regs;
}

static __always_inline void klet_save_guest_tls(struct klet_carrier *c,
						struct klet_syscall_tls *saved)
{
	struct klet_user_ctx *x = c->ctx;
	struct klet_tls guest;

	preempt_disable();
	WRITE_ONCE(c->vrec.tls_live, 0);
	guest = klet_read_tls();
	if (saved) {
		saved->live = guest;
		saved->switches = klet_switch_count();
	}
	x->fsindex = guest.fsindex;
	x->gsindex = guest.gsindex;
	x->fs_base = guest.fs;
	x->gs_base = guest.gs;
	// With FSGSBASE, Linux preserves both user bases across scheduling.
	// Keep them installed until the next validated context or detach.
	if (!boot_cpu_has(X86_FEATURE_FSGSBASE) || guest.fsindex ||
	    guest.gsindex || c->host_tls.fsindex || c->host_tls.gsindex) {
		klet_set_tls(&guest, &c->host_tls);
		klet_set_tls_owner(c, false);
	}
	preempt_enable();
}

// Exceptions and user interrupts always return an owned snapshot.
static void klet_regs_snapshot(struct klet_carrier *c, struct pt_regs *regs)
{
	struct klet_user_ctx *x = c->ctx;

	if (!READ_ONCE(c->tls_deferred))
		klet_save_guest_tls(c, NULL);
	x->gp_regs = &x->general;
	memcpy(&x->general, regs, sizeof(x->general));
	x->rip = regs->ip;
	x->rsp = regs->sp;
	x->rflags = regs->flags;
	x->trap_num = 0;
	x->error_code = 0;
	x->fault_addr = 0;
}

static void klet_ctx_set_exception(struct klet_carrier *c)
{
	struct klet_user_ctx *x = c->ctx;

	x->trap_num = c->exc_trap;
	x->error_code = c->exc_error;
	x->fault_addr = c->exc_addr;
}

/* ------------------------------------------------------------------ */
/* Virtual interrupts                                                 */
/* ------------------------------------------------------------------ */

// Post a virtual interrupt before requesting a Linux resume pass.
//
// A remote producer cannot rely on observing the transition to KLET_USER.
// Linux clears TIF_NOTIFY_RESUME before our hook reads the pending word.
// A later notification remains set for the next pass through the exit loop.
// A local interrupt runs on the interrupted carrier itself, so it can test
// its state before deciding whether to request a resume pass.
void klet_virq_raise(struct klet_carrier *c, u32 bit)
{
	atomic_or(bit, &c->vrec.pending);
	smp_mb();

	/* The idle protocol's other half: set the bit, then look at the mark. */
	if (READ_ONCE(c->idle) && c->task)
		wake_up_process(c->task);

	if (c->task && (c->task != current || READ_ONCE(c->state) == KLET_USER))
		set_notify_resume(c->task);
}

/* ------------------------------------------------------------------ */
/* Signals                                                            */
/* ------------------------------------------------------------------ */

/*
 * Whether a signal is Linux's report of a fault of the tenant's own making,
 * which the kernelet must see as the CPU exception it was. Those are the
 * synchronous fault signals with a fault's si_code (0 < si_code < SI_KERNEL),
 * and four of them with SI_KERNEL too, which is what x86's do_trap(),
 * do_general_protection() and the XFD path send through force_sig() when
 * there is no finer code (arch/x86/kernel/traps.c): SIGSEGV for #GP, #TS, #OF
 * (the `into` instruction is gone in 64-bit mode, but `int $4` reaches the
 * DPL-3 gate), #BR (from a compatibility code segment), and an #NM whose
 * extended feature (XFD) could not be enabled; SIGBUS for #NP and #SS;
 * SIGTRAP for #BP (int3); SIGFPE for #MF on the legacy coprocessor vector.
 * Every one but the XFD #NM records its vector in thread.trap_nr first; that
 * one does not (handle_xfd_event()), so it reaches the kernelet with whatever
 * trap number the tenant's last fault left behind. A process cannot forge
 * SI_KERNEL: kill() and sigqueue() send SI_USER or a negative code. SIGILL is
 * a fault only with a fault code. Everything else is not a trap, and
 * thread.trap_nr is stale for it: SIGXCPU from RLIMIT_CPU and the other
 * SI_KERNEL signals, and seccomp's SIGSYS (SYS_SECCOMP).
 */
static bool klet_is_fault_signal(int signr, int si_code)
{
	switch (signr) {
	case SIGSEGV:
	case SIGBUS:
	case SIGTRAP:
	case SIGFPE:
		if (si_code == SI_KERNEL)
			return true;
		fallthrough;
	case SIGILL:
		return si_code > 0 && si_code < SI_KERNEL;
	default:
		return false;
	}
}

/*
 * Whether Linux has made a signal fatal to this task for good:
 * force_sig_info_to_task() with HANDLER_EXIT, which seccomp's kill actions
 * (force_sig_seccomp(..., true)), force_fatal_sig() and force_exit_sig() use,
 * resets the handler to SIG_DFL and marks it SA_IMMUTABLE, which sigaction()
 * then refuses to change (kernel/signal.c). Such a signal is Linux's verdict
 * that the task dies, and the endovisor must not overrule it: seccomp, for
 * one, has already marked the task dead, and the task's next system call
 * would find it alive, WARN, and kill it then, if it ever made one. Read
 * under the siglock, or without it by the task itself: only the task's own
 * forced signals set the flag, and nothing clears it.
 */
static bool klet_sig_immutable(int sig)
{
	return current->sighand->action[sig - 1].sa.sa_flags & SA_IMMUTABLE;
}

/* The first signal pending that Linux has made fatal for good, or 0. */
static int klet_forced_fatal(void)
{
	int sig, found = 0;

	if (!signal_pending(current))
		return 0;
	spin_lock_irq(&current->sighand->siglock);
	for (sig = 1; sig <= _NSIG && !found; sig++)
		if (klet_sig_immutable(sig) &&
		    (sigismember(&current->pending.signal, sig) ||
		     sigismember(&current->signal->shared_pending.signal, sig)))
			found = sig;
	spin_unlock_irq(&current->sighand->siglock);
	return found;
}

/*
 * Drains the carrier's pending signals and turns the ones Linux raised for a
 * fault of the tenant's own making into a kernelet exception; every other
 * signal is dropped. SIGKILL is never drained, so that Linux kills the carrier
 * as it would any task, and nor is a signal Linux has made fatal for good
 * (klet_sig_immutable): the resume hook leaves both for Linux to deliver.
 * Nor is a carrier's SIGSTOP: Linux's own stop handling applies to it on its
 * way to user mode, as to any task, and a stopped carrier is a stopped
 * virtual CPU.
 *
 * Returns true if an exception is now pending on the carrier.
 */
static bool klet_drain_signals(struct klet_carrier *c)
{
	kernel_siginfo_t info;
	enum pid_type type;
	sigset_t mask;
	bool exception = false, reignored;
	int signr;

	if (!signal_pending(current))
		return false;

	mask = current->blocked;
	sigaddset(&mask, SIGKILL);
	sigaddset(&mask, SIGSTOP);

	spin_lock_irq(&current->sighand->siglock);
	for (;;) {
		int sig;

		/* Under the lock, at every turn, since it is dropped in between. */
		for (sig = 1; sig <= _NSIG; sig++)
			if (klet_sig_immutable(sig))
				sigaddset(&mask, sig);
		signr = dequeue_signal(&mask, &info, &type);
		if (!signr)
			break;
		spin_unlock_irq(&current->sighand->siglock);

		/*
		 * Every signal a carrier can be sent is ignored (klet_load_binary),
		 * so what is queued is a signal Linux forced on it, which set its
		 * disposition back to SIG_DFL on the way: a fault, or seccomp's
		 * SIGSYS. Ignore it again, so that the next one is forced, and so
		 * drained, too, and the same signal sent by a process in the
		 * meantime is discarded rather than left for Linux to deliver.
		 * Never an SA_IMMUTABLE action, which is not dequeued here at all.
		 *
		 * kernel_sigaction() is documented for kernel threads only, and
		 * not for a task whose sighand is shared (CLONE_SIGHAND): it
		 * changes the action without the checks of do_sigaction(), which
		 * would be wrong for a thread group that shares it. A carrier is
		 * a process of its own, single-threaded, cloned without
		 * CLONE_SIGHAND, so the action it changes is its own alone.
		 */
		reignored = false;
		if (!sig_kernel_only(signr) && !klet_sig_immutable(signr) &&
		    current->sighand->action[signr - 1].sa.sa_handler !=
			    SIG_IGN) {
			kernel_sigaction(signr, SIG_IGN);
			reignored = true;
		}

		if (klet_is_fault_signal(signr, info.si_code) && !exception) {
			c->exc_trap = current->thread.trap_nr;
			c->exc_error = current->thread.error_code;
			c->exc_addr = (unsigned long)info.si_addr;
			c->exc_pending = true;
			exception = true;
			pr_info("kernelet: signal %d (si_code %d) from pid %d is trap %llu -> exception%s\n",
				signr, info.si_code, current->pid, c->exc_trap,
				reignored ? "; ignored again" : "");
		} else {
			pr_info("kernelet: signal %d (si_code %d) to pid %d dropped%s\n",
				signr, info.si_code, current->pid,
				reignored ? "; ignored again" : "");
		}

		spin_lock_irq(&current->sighand->siglock);
	}
	spin_unlock_irq(&current->sighand->siglock);

	return exception;
}

/* ------------------------------------------------------------------ */
/* Arrival, and the end                                               */
/* ------------------------------------------------------------------ */

/*
 * A carrier that has arrived (klet_load_binary) waits, on its first way out to
 * user mode, until its virtual CPU may enter the image. vCPU 0 enters at
 * kernelet_entry once every carrier has arrived, because a kernel that starts
 * its other processors expects each of them to answer; the others enter at
 * vcpu_entry when the kernel proper asks for them through the vcpu_boot
 * service, which is where OSTD would have started an application processor.
 *
 * Killable rather than interruptible: a SIGSTOP stays pending on a carrier
 * until it goes to user mode, and must not cut this wait short. TASK_NOLOAD:
 * waiting is not load on the host. Returns false if the carrier must die
 * instead: the sandbox ended, or the carrier was killed, while it waited.
 */
static bool klet_vcpu_await(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;

	if (c->vcpu == 0) {
		wait_event_state(inst->arrive_wq,
				 READ_ONCE(inst->arrived) == inst->nr_vcpus ||
					 READ_ONCE(inst->dying) ||
					 fatal_signal_pending(current),
				 (TASK_KILLABLE | TASK_NOLOAD));
		if (READ_ONCE(inst->arrived) != inst->nr_vcpus ||
		    READ_ONCE(inst->dying) || fatal_signal_pending(current))
			return false;
		pr_info("kernelet: sandbox %d: every virtual CPU's carrier has arrived (%u); booting the kernelet\n",
			inst->slot, inst->nr_vcpus);
	} else {
		wait_event_state(c->idle_wq,
				 c->boot_requested || READ_ONCE(inst->dying) ||
					 fatal_signal_pending(current),
				 (TASK_KILLABLE | TASK_NOLOAD));
		if (!c->boot_requested || READ_ONCE(inst->dying))
			return false;
	}
	spin_lock(&inst->lock);
	inst->vslot[c->vcpu].state = KLET_VCPU_RUNNING;
	spin_unlock(&inst->lock);
	return true;
}

/* SIGKILL to every carrier, and every sleep of theirs ended. */
void klet_kill_carriers(struct klet_inst *inst)
{
	struct klet_carrier *c;

	klet_spaces_wake_all(inst);

	spin_lock(&inst->lock);
	list_for_each_entry(c, &inst->carriers, link)
	{
		if (c->task)
			send_sig(SIGKILL, c->task, 1);
		wake_up_all(&c->idle_wq);
	}
	spin_unlock(&inst->lock);

	wake_up_all(&inst->arrive_wq);
}

/*
 * The kernelet asked to power off: the stop service, and a panic in the kernel
 * proper, which vOSTD turns into a stop. The sandbox ends as any end does
 * (klet_end): its exit record says EXITED with the code, every carrier is
 * killed, and the eviction sweep takes back whatever processor a vCPU is
 * spinning on in kernelet code, on a lock the stopped vCPU may have held.
 */
void klet_stop_instance(struct klet_inst *inst, u64 code)
{
	klet_end(inst, KLET_END_EXITED, (s32)code, 0);
}

/*
 * A fatal signal was found pending on this carrier on the Linux stack, in a
 * service: end the sandbox if it is still live, and mark the carrier, so that
 * the stub leaves the kernelet for good instead of returning into it. Linux
 * acts on SIGKILL only on the way to user mode, and a carrier asleep in
 * vcpu_idle, or running only kernel tasks, may never go there: without this, a
 * kill (an operator's, or the OOM killer's) would end nothing, and vcpu_idle,
 * which does not sleep with a fatal signal pending, would return at once into
 * an idle loop that calls it again, burning a host processor for the rest of
 * the sandbox's life.
 */
static void klet_carrier_doom(struct klet_carrier *c, u64 op)
{
	struct klet_inst *inst = c->inst;

	if (c->doomed)
		return;
	c->doomed = true;
	if (READ_ONCE(inst->dying))
		return;
	c->killed_in = "a service";
	atomic_inc(&inst->n.kills_in_service);
	pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) has a fatal signal pending in a service (%llu)\n",
		inst->slot, c->vcpu, current->pid, op);
	klet_end(inst, KLET_END_KILLED, 0, KLET_KILLED_CARRIER_LOST);
}

/* ------------------------------------------------------------------ */
/* The carrier hooks                                                  */
/* ------------------------------------------------------------------ */

// Adopt the selected thread's address space before returning to user mode.
// On failure, stop the instance and terminate the carrier.
// The caller must return immediately on `false`.
static __always_inline bool klet_adopt_user_space_or_die(struct klet_carrier *c)
{
	// Sample before validating the slot. A concurrent teardown then
	// either makes adoption fail or leaves the cached epoch stale.
	u64 epoch = smp_load_acquire(&c->inst->space_epoch);
	u64 id = READ_ONCE(c->vrec.space);
	int err = klet_space_adopt(c, id);

	if (likely(!err)) {
		WRITE_ONCE(c->adopted_epoch,
			   id && epoch != U64_MAX ? epoch : 0);
		return true;
	}
	pr_err("kernelet: pid %d cannot adopt address space %#llx: %d\n",
	       current->pid, id, err);
	klet_stop_instance(c->inst, 1);
	klet_carrier_die(c);
	return false;
}

static noinline bool klet_on_syscall_slow(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_syscall_tls saved;

	if (c->state != KLET_USER || !c->ctx)
		return false;

	if (regs->cs != __USER_CS || in_compat_syscall()) {
		/*
		 * Not a 64-bit entry. On the other host that instruction raises a
		 * general-protection fault, so report one.
		 */
		c->exc_trap = X86_TRAP_GP;
		c->exc_error = 0;
		c->exc_addr = 0;
		c->exc_pending = true;
		set_thread_flag(TIF_NOTIFY_RESUME);
		return true;
	}

	klet_save_guest_tls(c, &saved);
	klet_regs_to_ctx(c->ctx, regs);
	c->user_live = false;
	regs->orig_ax = -1;

	klet_enter(c, KLET_RUN_SYSCALL);

	if (c->state == KLET_USER) {
		/*
		 * The kernelet may have activated another address space while it
		 * handled the call (a task switch, or a kernel proper running a
		 * second process's thread), and this path returns to user mode
		 * without passing the resume hook, so it adopts too. Without this the
		 * tenant would resume in the previous address space.
		 */
		if (!klet_adopt_user_space_or_die(c))
			return true;
		klet_install_user_context(c, regs, &saved);
	} else
		klet_carrier_die(c);

	return true;
}

// Linux saved this carrier while the guest still owned a live TLS pair.
// Restore the captured values even if the host changed TLS off CPU.
static noinline void klet_restore_captured_tls(struct klet_carrier *c)
{
	struct klet_tls from;

	preempt_disable();
	from = klet_read_tls();
	klet_set_tls(&from, &c->deferred_tls);
	preempt_enable();
}

// Both entry paths require FSGSBASE and a guest that imports live TLS.
// The carrier only installs klet_on_syscall with these prerequisites.
static __always_inline bool klet_can_defer_tls(struct klet_carrier *c,
					       struct pt_regs *regs)
{
	u16 fs, gs;

	if (unlikely(c->state != KLET_USER || !c->ctx || !c->user_live ||
		     regs->cs != __USER_CS || in_compat_syscall() ||
		     !c->pnotifier_on || !c->guest_tls_installed ||
		     current->ptrace || c->host_tls.fsindex ||
		     c->host_tls.gsindex))
		return false;
	savesegment(fs, fs);
	savesegment(gs, gs);
	return !fs && !gs;
}

static __always_inline void klet_defer_tls(struct klet_carrier *c)
{
	// Publish an empty capture slot before arming the switch-out notifier.
	WRITE_ONCE(c->tls_captured, false);
	WRITE_ONCE(c->tls_deferred, true);
	WRITE_ONCE(c->vrec.tls_live, 1);
}

// Only take this path when the user and host selectors are null.
// A guest task switch materializes TLS through the ordinary CpuSync hooks.
static __always_inline bool klet_begin_syscall(struct klet_carrier *c,
					       struct pt_regs *regs, bool flat)
{
	struct klet_user_ctx *x = c->ctx;
	u16 fs, gs;

	// A live user frame belongs to the context published by `klet_park_user`.
	// The flat hook runs only from `entry_SYSCALL_64` with a published
	// vCPU record. An x32 syscall can still use that entry.
	if (unlikely(c->state != KLET_USER || !c->user_live ||
		     (flat ? in_x32_syscall() : in_compat_syscall()) ||
		     (!flat &&
		      (!x || regs->cs != __USER_CS || !c->pnotifier_on)) ||
		     !c->can_defer_tls || current->ptrace))
		return false;

	savesegment(fs, fs);
	savesegment(gs, gs);
	if (unlikely(fs || gs))
		return false;

	klet_defer_tls(c);
	klet_regs_to_ctx(x, regs);
	c->user_live = false;
	regs->orig_ax = -1;
	return true;
}

// After disarming capture, a guest TLS access needs a full installation.
// A host switch may instead have saved a still-live guest TLS pair.
static noinline bool klet_finish_user_context(struct klet_carrier *c,
					      struct pt_regs *regs)
{
	if (unlikely(!READ_ONCE(c->vrec.tls_live))) {
		klet_install_user_context(c, regs, NULL);
		return true;
	}
	if (unlikely(READ_ONCE(c->tls_captured)))
		klet_restore_captured_tls(c);
	klet_publish_user_regs(c, regs);
	return true;
}

static __always_inline bool klet_finish_user_regs(struct klet_carrier *c,
						  struct pt_regs *regs,
						  struct klet_user_ctx *ctx)
{
	// The notifier runs synchronously on this task. Disarm it before
	// checking whether a host switch or a guest TLS access took place.
	WRITE_ONCE(c->tls_deferred, false);
	barrier();
	// The guest can detach the borrowed frame even without a switch.
	if (unlikely(!READ_ONCE(c->vrec.tls_live) ||
		     READ_ONCE(c->tls_captured) ||
		     ctx->gp_regs != (struct klet_general_regs *)regs))
		return klet_finish_user_context(c, regs);
	klet_finalize_user_regs(c, regs);
	return true;
}

static __always_inline bool klet_finish_syscall(struct klet_carrier *c,
						struct pt_regs *regs)
{
	if (unlikely(c->state != KLET_USER)) {
		klet_carrier_die(c);
		return true;
	}
	if (!klet_adopt_user_space_or_die(c))
		return true;
	return klet_finish_user_regs(c, regs, c->ctx);
}

static bool klet_on_syscall(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();

	if (!klet_begin_syscall(c, regs, false))
		return klet_on_syscall_slow(regs);
	klet_enter(c, KLET_RUN_SYSCALL);
	return klet_finish_syscall(c, regs);
}

// The slow path returns to Linux. The fast path transfers control to
// the suspended guest, which returns to Linux through `klet_flat_end`.
// Keep the original return address out of function graph tracing.
notrace bool klet_flat_begin(struct pt_regs *regs, struct klet_vcpu_rec *vrec)
{
	struct klet_carrier *c;

	if (unlikely(!vrec))
		return klet_on_syscall_slow(regs);
	c = container_of(vrec, struct klet_carrier, vrec);
	if (!klet_begin_syscall(c, regs, true))
		return klet_on_syscall_slow(regs);

	// The guest parks outside host services, so `depth` is already zero.
	c->state = KLET_RUNNING;
	c->flat = true;

	// Linux placed the return address immediately below `regs`.
	// Let the switch recover it independently of the compiler's frame.
	asm volatile("jmp klet_flat_resume" : : "a"(c), "D"(regs) : "memory");
	unreachable();
}

// Publish before polling so a local IRQ sees us leaving the guest.
// A remote sender always requests a Linux resume pass.
static __always_inline bool klet_park_user(struct klet_carrier *c,
					   struct klet_user_ctx *ctx)
{
	c->ctx = ctx;
	WRITE_ONCE(c->state, KLET_USER);
	barrier();
	if (unlikely(atomic_read(&c->vrec.pending))) {
		WRITE_ONCE(c->state, KLET_RUNNING);
		return false;
	}
	return true;
}

// A pending event resumes the guest with an ordinary Linux frame. Finish
// with the context the guest selected, without repeating the syscall.
static noinline bool klet_finish_flat_slow(struct klet_carrier *c,
					   struct pt_regs *regs, bool pending)
{
	if (pending)
		klet_enter(c, KLET_RUN_KERNEL_EVENT);
	return klet_finish_syscall(c, regs);
}

// A null context means the guest already parked or exited. Otherwise
// park first, then try to finish without calling into the scheduler or
// adopting a new mm. Keep those calls off the borrowed-frame path.
bool klet_flat_end(struct klet_carrier *c, struct klet_user_ctx *ctx, void *sp,
		   struct pt_regs *regs)
{
	c->flat = false;
	if (unlikely(!ctx))
		return klet_finish_flat_slow(c, regs, false);
	c->coro_sp = sp;
	if (unlikely(!klet_park_user(c, ctx)))
		return klet_finish_flat_slow(c, regs, true);
	// Local activation clears the cached epoch.
	// Teardown on any vCPU advances the instance's epoch.
	if (unlikely(READ_ONCE(c->adopted_epoch) !=
		     READ_ONCE(c->inst->space_epoch)))
		return klet_finish_flat_slow(c, regs, false);
	return klet_finish_user_regs(c, regs, ctx);
}

static void klet_on_resume(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();

	for (;;) {
		int fatal;

		if (c->state == KLET_DEAD || c->inst->dying) {
			klet_carrier_die(c);
			return;
		}

		/*
		 * Linux has decided that this carrier dies (seccomp killed it on
		 * one of the tenant's system calls, which the syscall hook never saw): go
		 * no further, and let the exit loop deliver the signal, which
		 * ends the task, and the lifeline then the sandbox. The kernelet
		 * must not run again on a task Linux considers dead.
		 */
		fatal = klet_forced_fatal();
		if (fatal) {
			if (c->forced_fatal_seen)
				return;
			c->forced_fatal_seen = true;
			if (c->guest_tls_installed)
				klet_exit_user_tls(c);
			pr_info("kernelet: sandbox %d: vcpu %d carrier (pid %d) has signal %d pending that Linux made fatal%s; left for Linux to deliver\n",
				c->inst->slot, c->vcpu, current->pid, fatal,
				fatal == SIGSYS ? " (seccomp killed it)" : "");
			return;
		}

		/*
		 * The carrier's first way out to user mode, from the exec that
		 * made it: wait until this virtual CPU may enter the image.
		 */
		if (c->state == KLET_NEW) {
			kernelet_rseq_after_exec();
			if (!klet_vcpu_await(c)) {
				klet_carrier_die(c);
				return;
			}
			klet_enter(c, KLET_RUN_KERNEL_EVENT);
			continue;
		}

		/*
		 * A synchronous fault of the tenant's that Linux turned into a
		 * signal (an illegal instruction, say) arrives here, because this
		 * hook runs before arch_do_signal_or_restart().
		 */
		if (c->state == KLET_USER && c->ctx && !c->exc_pending) {
			if (klet_drain_signals(c) && c->user_live) {
				klet_regs_snapshot(c, regs);
				c->user_live = false;
			}
		}

		if (c->exc_pending) {
			c->exc_pending = false;
			/*
			 * An exception the fault handler recorded must be reported with
			 * the registers of the faulting instruction, which are in
			 * pt_regs now, not with the ones the carrier last entered user
			 * mode with (ctx): the kernel proper resumes the tenant at the
			 * faulting instruction, not at its last system call's return.
			 */
			if (c->state == KLET_USER && c->ctx && c->user_live) {
				// Keep a full register snapshot for exceptions. Only
				// the TLS bases can stay live through the fault.
				if (c->exc_trap == X86_TRAP_PF &&
				    c->hooks.on_syscall == klet_on_syscall &&
				    klet_can_defer_tls(c, regs))
					klet_defer_tls(c);
				klet_regs_snapshot(c, regs);
				c->user_live = false;
			}
			klet_ctx_set_exception(c);
			klet_enter(c, KLET_RUN_EXCEPTION);
			continue;
		}

		/*
		 * A virtual interrupt arrived while the carrier was on its way to
		 * user mode, or the watch timer set one in user mode. Let the
		 * kernelet handle it with the privilege level saved before taking
		 * the register snapshot.
		 */
		if (atomic_read(&c->vrec.pending)) {
			bool from_user = c->user_live;

			/*
			 * The tenant was interrupted, so its registers are in pt_regs;
			 * without this snapshot the kernelet would send it back with the
			 * registers of its last system call, and a tenant in a long loop
			 * would restart it at every tick.
			 */
			if (c->state == KLET_USER && c->ctx && c->user_live) {
				klet_regs_snapshot(c, regs);
				c->user_live = false;
			}
			klet_enter(c, from_user ? KLET_RUN_USER_EVENT :
						  KLET_RUN_KERNEL_EVENT);
			continue;
		}

		/*
		 * Nothing for the kernelet, and the tenant's own registers are live
		 * in pt_regs: the exit loop is running this hook for work of Linux's
		 * own (a reschedule, a signal the drain dropped, a stop and continue,
		 * ...). Leave them alone, or the tenant would restart at its last
		 * system call's return. The carrier is in the right address space
		 * already: it went to user mode in it, and only this vCPU's kernelet
		 * code, which has not run since, could have activated another.
		 */
		if (c->state == KLET_USER && c->user_live)
			return;

		/*
		 * KLET_USER, with a context the kernelet has just handed over through
		 * user_run: the kernelet wants this carrier in user mode, in the
		 * address space its vCPU has activated.
		 */
		if (!klet_adopt_user_space_or_die(c))
			return;
		if (READ_ONCE(c->tls_deferred))
			klet_finish_user_regs(c, regs, c->ctx);
		else
			klet_install_user_context(c, regs, NULL);
		return;
	}
}

const struct carrier_event_hooks klet_carrier_hooks = {
	.on_syscall = klet_on_syscall_slow,
	.on_resume = klet_on_resume,
	.on_user_fault = klet_on_user_fault,
	.on_kernel_return = klet_on_kernel_return,
};

/* ------------------------------------------------------------------ */
/* The service bodies, which all run on the carrier's Linux stack      */
/* ------------------------------------------------------------------ */

/*
 * The kernel log (log_write, vOSTD's own lines) and the console (console_write,
 * what the kernel proper prints): to the file the holder gave the sandbox for
 * each (KLET_SET_LOG, KLET_SET_CONSOLE), through a ring that a work item
 * drains (sandbox.c, klet_out_write), because a service may not block on a
 * terminal or a pipe while the kernel proper may hold one of its spin locks;
 * and without a file, to the host's kernel log, prefixed "kernelet:".
 */
static void klet_do_out_write(struct klet_inst *inst, struct klet_out *out,
			      const char *ptr, u64 len)
{
	/* The measurement klet_svc_log_write made on the first call, if any. */
	if (inst->stub_cycles && !inst->stub_reported) {
		inst->stub_reported = true;
		pr_info("kernelet: service stub: %llu cycles through the stack switch, %llu for the service body alone (least of %d rounds of %d, rdtsc, interrupts off)\n",
			inst->stub_cycles, inst->body_cycles,
			KLET_MEASURE_ROUNDS, KLET_MEASURE_N);
	}
	if (READ_ONCE(out->file))
		klet_out_write(inst, out, ptr, len);
	else
		printk(KERN_INFO "kernelet: %.*s%s",
		       (int)min_t(u64, len, KLET_OUT_RING), ptr,
		       out == &inst->log ? "\n" : "");
}

static s64 klet_do_console_read_byte(struct klet_inst *inst)
{
	bool was_full, got_byte;
	u8 byte;

	spin_lock(&inst->lock);
	was_full = kfifo_is_full(&inst->console_input);
	got_byte = kfifo_get(&inst->console_input, &byte);
	spin_unlock(&inst->lock);
	if (was_full)
		wake_up_interruptible(&inst->input_wq);
	return got_byte ? byte : -EAGAIN;
}

static void klet_do_vcpu_boot(struct klet_inst *inst, u64 id)
{
	struct klet_carrier *target;

	if (id == 0 || id >= inst->nr_vcpus)
		return;

	spin_lock(&inst->lock);
	target = inst->vcpus[id];
	if (target)
		klet_carrier_get(target);
	spin_unlock(&inst->lock);
	if (!target)
		return;

	target->boot_requested = true;
	wake_up_all(&target->idle_wq);
	klet_carrier_put(target);
}

static void klet_do_vcpu_kick(struct klet_inst *inst, u64 id)
{
	struct klet_carrier *target;

	if (id >= inst->nr_vcpus)
		return;

	spin_lock(&inst->lock);
	target = inst->vcpus[id];
	if (target)
		klet_carrier_get(target);
	spin_unlock(&inst->lock);
	if (!target)
		return;

	/* Already asked: nothing to do, and no interrupt to send. */
	if (atomic_fetch_or(KLET_VIRQ_KICK, &target->vrec.pending) &
	    KLET_VIRQ_KICK) {
		klet_carrier_put(target);
		return;
	}
	smp_mb();
	if (READ_ONCE(target->idle) && target->task)
		wake_up_process(target->task);
	// Publish the flag even for a carrier still running guest code.
	// The same IPI prompts a running guest to check pending interrupts.
	// A previous notification may have already sent its IPI, so send
	// another one for a new kick to a carrier executing guest code.
	if (target->task &&
	    (!test_and_set_tsk_thread_flag(target->task, TIF_NOTIFY_RESUME) ||
	     (READ_ONCE(target->state) == KLET_RUNNING &&
	      !READ_ONCE(target->depth))))
		kick_process(target->task);
	klet_carrier_put(target);
}

/*
 * OSTD's idle. Sleeps until this vCPU has a pending virtual interrupt, the
 * deadline passes, or the sandbox is dying.
 *
 * The unconditional timeout is a safety net, not a mechanism: a kick that got
 * lost would otherwise cost liveness rather than latency.
 */
static void klet_do_vcpu_idle(struct klet_carrier *c, u64 deadline_ns)
{
	struct klet_inst *inst = c->inst;
	ktime_t timeout;
	u64 ns = deadline_ns;

	/*
	 * OSTD has only a periodic tick, so a vCPU with nothing to run sleeps to the
	 * next one unless the kernelet named a deadline of its own. Never for less
	 * than the floor: arming an hrtimer costs more than a very short sleep saves.
	 */
	if (!ns || ns > KLET_IDLE_MAX_NS)
		ns = KLET_IDLE_MAX_NS;
	if (ns < KLET_IDLE_MIN_NS)
		ns = KLET_IDLE_MIN_NS;
	timeout = ns_to_ktime(ns);

	/*
	 * The idle protocol, in this order: announce that we are going to sleep,
	 * mark ourselves idle, *then* look at the pending word. A raiser sets the bit
	 * and then looks at the mark, so one of the two always sees the other.
	 */
	/* TASK_NOLOAD: an idle virtual CPU is not load on the host. */
	set_current_state(TASK_KILLABLE | TASK_FREEZABLE | TASK_NOLOAD);
	WRITE_ONCE(c->idle, true);
	smp_mb();

	if (!atomic_read(&c->vrec.pending) && !inst->dying &&
	    !fatal_signal_pending(current))
		schedule_hrtimeout(&timeout, HRTIMER_MODE_REL);

	__set_current_state(TASK_RUNNING);
	WRITE_ONCE(c->idle, false);

	/*
	 * However the sleep ended, the kernelet's tick callbacks are owed a run: time
	 * has passed and its scheduler accounts by the clock, not by counting ticks.
	 */
	atomic_or(KLET_VIRQ_TICK, &c->vrec.pending);
}

/* ------------------------------------------------------------------ */
/* Floating-point state                                               */
/* ------------------------------------------------------------------ */

// Linux may defer loading a task's FPU registers until it returns
// to user mode. Make them live before each save or restore.
//
// The caller owns the output exclusively during a save.
// For restores, copy into a private page before validating the header so
// another vCPU cannot change it between validation and XRSTOR.

/*
 * The features a tenant may restore: the legacy x87 and SSE state, AVX, and
 * AVX-512's opmask and upper halves — and only those of them the processor's XCR0
 * actually has. Deliberately *not* here:
 *
 *  - AMX and anything else behind XFD, because XRSTOR of a component whose
 *    XFD bit is armed raises #NM in kernel mode;
 *  - every supervisor state.
 */
#define KLET_XFEATURE_MASK_USER \
	(XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512)

// Linux exports the common MXCSR mask discovered at boot.
extern unsigned int mxcsr_feature_mask;

static u64 klet_fpu_mask __ro_after_init;
static unsigned int klet_fpu_size __ro_after_init = sizeof(struct fxregs_state);

int __init klet_fpu_init(void)
{
	unsigned long extended;
	u32 lo, hi;
	int bit;

	if (!boot_cpu_has(X86_FEATURE_XSAVE))
		return 0;

	asm volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
	if (lo & XFEATURE_MASK_XTILE) {
		pr_err("kernelet: AMX state is outside the one-page guest FPU layout\n");
		return -EOPNOTSUPP;
	}
	klet_fpu_mask = KLET_XFEATURE_MASK_USER & (((u64)hi << 32) | lo);
	klet_fpu_size = sizeof(struct xregs_state);
	// CPUID reports standard-format offsets for the components after the header.
	extended = klet_fpu_mask & ~XFEATURE_MASK_FPSSE;
	for_each_set_bit(bit, &extended, BITS_PER_LONG)
	{
		u32 size, offset, flags, unused;

		cpuid_count(CPUID_LEAF_XSTATE, bit, &size, &offset, &flags,
			    &unused);
		if (!size || offset < sizeof(struct xregs_state) ||
		    offset > PAGE_SIZE || size > PAGE_SIZE - offset) {
			pr_err("kernelet: xfeature %d does not fit the FPU staging page\n",
			       bit);
			return -EOPNOTSUPP;
		}
		klet_fpu_size = max(klet_fpu_size, offset + size);
	}
	return 0;
}

u64 klet_fpu_area_size(void)
{
	return klet_fpu_size;
}

static bool klet_fpu_valid(const struct xregs_state *regs)
{
	if (regs->i387.mxcsr & ~mxcsr_feature_mask)
		return false;
	if (!boot_cpu_has(X86_FEATURE_XSAVE))
		return true;
	return !(regs->header.xfeatures & ~klet_fpu_mask) &&
	       !regs->header.xcomp_bv &&
	       !memchr_inv(regs->header.reserved, 0,
			   sizeof(regs->header.reserved));
}

static void klet_do_fpu_save(struct klet_carrier *c, void *area, u64 len)
{
	void *stage = c->fpu_stage;
	u64 mask = klet_fpu_mask;

	if (!area || len < klet_fpu_size || len > PAGE_SIZE)
		return;
	atomic_inc(&c->inst->n.fpu_swaps);

	// XSAVE requires 64-byte alignment.
	// Keep the staging page for less aligned buffers.
	// Clear bytes that the hardware may leave unwritten in either case.
	if (IS_ALIGNED((unsigned long)area, 64))
		stage = area;
	memset(stage, 0, len);
	fpregs_lock();
	/*
	 * Make the registers live first, exactly as Linux's own
	 * fpregs_lock_and_load() does (which is not exported to modules).
	 */
	if (test_thread_flag(TIF_NEED_FPU_LOAD))
		switch_fpu_return();
	if (boot_cpu_has(X86_FEATURE_XSAVE))
		asm volatile("xsave64 %[s]"
			     : [s] "+m"(*(char *)stage)
			     : "a"((u32)mask), "d"((u32)(mask >> 32))
			     : "memory");
	else
		asm volatile("fxsave64 %[s]"
			     : [s] "+m"(*(char *)stage)
			     :
			     : "memory");
	fpregs_unlock();

	if (stage != area)
		memcpy(area, stage, len);
}

static void klet_do_fpu_load(struct klet_carrier *c, const void *area, u64 len)
{
	struct xregs_state *stage = c->fpu_stage;
	u64 mask = klet_fpu_mask;

	atomic_inc(&c->inst->n.fpu_swaps);
	// `klet_fpu_size` covers every component in the restore mask.
	// The copy initializes all bytes that validation and XRSTOR read.
	if (area && len >= klet_fpu_size && len <= PAGE_SIZE) {
		memcpy(stage, area, len);
		if (klet_fpu_valid(stage))
			goto load;
	}
	// A rejected context must also displace the previous tenant's registers.
	atomic_inc(&c->inst->n.fpu_rejects);
	memset(stage, 0, PAGE_SIZE);
	stage->i387.cwd = 0x037f;
	stage->i387.mxcsr = MXCSR_DEFAULT;

load:
	// XRSTOR initializes absent components only when its request mask includes them.

	fpregs_lock();
	if (test_thread_flag(TIF_NEED_FPU_LOAD))
		switch_fpu_return();
	// Linux uses the same sequence before restores on affected AMD CPUs:
	// an x87 operation replaces FIP, FDP and FOP even without an exception.
	if (unlikely(static_cpu_has_bug(X86_BUG_FXSAVE_LEAK)))
		asm volatile("fnclex; emms; fildl %0"
			     :
			     : "m"(*(const u32 *)stage));
	if (boot_cpu_has(X86_FEATURE_XSAVE))
		asm volatile("1: xrstor64 %[s]\n"
			     "2:\n" _ASM_EXTABLE_TYPE(1b, 2b,
						      EX_TYPE_FPU_RESTORE)
			     :
			     : [s] "m"(*stage), "a"((u32)mask),
			       "d"((u32)(mask >> 32))
			     : "memory");
	else
		asm volatile(
			"1: fxrstor64 %[s]\n"
			"2:\n" _ASM_EXTABLE_TYPE(1b, 2b, EX_TYPE_FPU_RESTORE)
			:
			: [s] "m"(*stage)
			: "memory");
	fpregs_unlock();
}

// Keep the return hook and eviction sweep out of host services.
// A Linux service may sleep even when its guest caller holds a guard.
static inline void klet_svc_prologue(struct klet_carrier *c)
{
	WRITE_ONCE(c->depth, c->depth + 1);
}

static inline void klet_svc_epilogue(struct klet_carrier *c)
{
	WRITE_ONCE(c->depth, c->depth - 1);
}

/* The one function every service stub lands in, always on the Linux stack. */
void klet_svc_body(struct klet_svc_args *args)
{
	struct klet_carrier *c = klet_current_carrier();

	klet_svc_prologue(c);
	if (unlikely(READ_ONCE(c->slice_deadline_ns))) {
		if (args->op == KLET_SVC_SLICE_YIELD)
			klet_slice_handback(c, args->a0);
		else if (args->op != KLET_SVC_NOP)
			klet_slice_service(c);
	}
	if (args->op != KLET_SVC_NOP)
		atomic64_inc(&c->inst->service_calls);

	switch (args->op) {
	case KLET_SVC_SLICE_YIELD:
		break;
	case KLET_SVC_NOP:
		/*
		 * With a count, the measurement's second half: what the epilogue
		 * and prologue cost on their own, without the stack switch.
		 */
		if (args->a0) {
			u64 t0 = rdtsc_ordered(), i;

			for (i = 0; i < args->a0; i++) {
				klet_svc_epilogue(c);
				klet_svc_prologue(c);
			}
			args->ret = rdtsc_ordered() - t0;
		}
		break;
	case KLET_SVC_LOG_WRITE:
		klet_do_out_write(c->inst, &c->inst->log,
				  (const char *)args->a0, args->a1);
		break;
	case KLET_SVC_CONSOLE_WRITE:
		klet_do_out_write(c->inst, &c->inst->console,
				  (const char *)args->a0, args->a1);
		break;
	case KLET_SVC_AGENT_XFER:
		args->ret = klet_agent_xfer(c->inst, args->a0, args->a1,
					    (void *)args->a2, args->a3);
		break;
	case KLET_SVC_CONSOLE_READ_BYTE:
		args->ret = klet_do_console_read_byte(c->inst);
		break;
	case KLET_SVC_KSTACK_ALLOC:
		args->ret = klet_kstack_alloc(c->inst, KLET_TASK_STACK_SIZE);
		break;
	case KLET_SVC_KSTACK_FREE:
		klet_kstack_put(c->inst, args->a0);
		break;
	case KLET_SVC_VCPU_BOOT:
		klet_do_vcpu_boot(c->inst, args->a0);
		break;
	case KLET_SVC_VCPU_KICK:
		klet_do_vcpu_kick(c->inst, args->a0);
		break;
	case KLET_SVC_VCPU_IDLE:
		klet_do_vcpu_idle(c, args->a0);
		break;
	case KLET_SVC_TLS_BASE:
		preempt_disable();
		if (READ_ONCE(c->tls_deferred)) {
			if (!READ_ONCE(c->tls_captured))
				klet_capture_tls(c);
			WRITE_ONCE(c->vrec.tls_gs, c->deferred_tls.gs);
			args->ret = c->deferred_tls.fs;
		} else {
			args->ret = 0;
		}
		preempt_enable();
		break;
	case KLET_SVC_VCPU_ON_SPIN:
		klet_do_on_spin(c);
		break;
	case KLET_SVC_FPU_SAVE:
		klet_do_fpu_save(c, (void *)args->a0, args->a1);
		break;
	case KLET_SVC_FPU_LOAD:
		klet_do_fpu_load(c, (const void *)args->a0, args->a1);
		break;
	case KLET_SVC_STOP:
		klet_stop_instance(c->inst, args->a0);
		break;
	case KLET_SVC_VM_CREATE:
		args->ret = (u64)klet_do_vm_create(c);
		break;
	case KLET_SVC_VM_DESTROY:
		args->ret = (u64)klet_do_vm_destroy(c, args->a0);
		break;
	case KLET_SVC_VM_ACTIVATE:
		args->ret = (u64)klet_do_vm_activate(c, args->a0);
		break;
	case KLET_SVC_VM_MAP:
		args->ret = (u64)klet_do_vm_map(c, args->a0, args->a1, args->a2,
						(u32)args->a3, args->a4);
		break;
	case KLET_SVC_VM_UNMAP:
		args->ret =
			(u64)klet_do_vm_unmap(c, args->a0, args->a1, args->a2);
		break;
	case KLET_SVC_VM_PROTECT:
		args->ret = (u64)klet_do_vm_protect(c, args->a0, args->a1,
						    (u32)args->a2);
		break;
	case KLET_SVC_VM_COLLECT:
		args->ret = (u64)klet_do_vm_collect(c, args->a0);
		break;
	case KLET_SVC_VM_MAP_BATCH:
		args->ret = (u64)klet_do_vm_map_batch(
			c, args->a0, (const struct klet_vm_page *)args->a1,
			args->a2, (u32)args->a3);
		break;
	case KLET_SVC_VM_COPY_BATCH:
		args->ret = (u64)klet_do_vm_copy_batch(
			c, args->a0, (const struct klet_vm_page *)args->a1,
			args->a2, args->a3);
		break;
	case KLET_SVC_VM_REPLACE:
		args->ret = (u64)klet_do_vm_replace(c, args->a0, args->a1,
						    args->a2, args->a3,
						    (u32)args->a4);
		break;
	case KLET_SVC_VM_FLUSH:
		args->ret =
			(u64)klet_do_vm_flush(c, args->a0, args->a1, args->a2);
		break;
	case KLET_SVC_VM_WAIT:
		args->ret = (u64)klet_do_vm_wait(c, args->a0, (u32)args->a1,
						 args->a2);
		break;
	case KLET_SVC_VM_WAKE:
		args->ret = (u64)klet_do_vm_wake(c, args->a0, (u32)args->a1);
		break;
	default:
		pr_err("kernelet: unknown service %llu\n", args->op);
		break;
	}

	/*
	 * Wherever the carrier was in the kernelet, a fatal signal ends it here,
	 * on the way back. Not for the empty service the measurement runs with
	 * interrupts off, where klet_kill_instance() may not run; the next real
	 * service catches it.
	 */
	if (unlikely(args->op != KLET_SVC_NOP && fatal_signal_pending(current)))
		klet_carrier_doom(c, args->op);

	klet_svc_epilogue(c);
}

/*
 * The stub proper, on the kernelet stack: find the carrier, pack the arguments,
 * and run the service body on the Linux stack. klet_svc_enter5 handles
 * services with more than three arguments.
 */
static u64 klet_svc_enter5(u64 op, u64 a0, u64 a1, u64 a2, u64 a3, u64 a4)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_svc_args args = {
		.op = op, .a0 = a0, .a1 = a1, .a2 = a2, .a3 = a3, .a4 = a4
	};

	klet_run_on_linux_stack(c->linux_sp, &args);
	/* A fatal signal: abandon the coroutine (klet_carrier_doom). */
	if (unlikely(READ_ONCE(c->doomed)))
		for (;;)
			klet_leave(c, KLET_DEAD);
	return args.ret;
}

static u64 klet_svc_enter(u64 op, u64 a0, u64 a1, u64 a2)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_svc_args args = { .op = op, .a0 = a0, .a1 = a1, .a2 = a2 };

	klet_run_on_linux_stack(c->linux_sp, &args);
	if (unlikely(READ_ONCE(c->doomed)))
		for (;;)
			klet_leave(c, KLET_DEAD);
	return args.ret;
}

/* ------------------------------------------------------------------ */
/* The service table                                                  */
/* ------------------------------------------------------------------ */

/*
 * What a service costs, measured once, on the first log line, with the
 * carrier's interrupts off: KLET_MEASURE_N empty services through the real
 * stub and stack switch, and then the same number of the empty body's
 * prologue and epilogue alone, run on the Linux stack. Only the loop and the
 * cycle counter run here on the kernelet stack; the result is printed by the
 * log service, on the Linux stack.
 *
 * Each half is timed KLET_MEASURE_ROUNDS times and the least round is kept:
 * interrupts off keep Linux out of a round, but not the hypervisor, which can
 * take the processor away in the middle of one, and a single round then
 * reports tens of cycles a call that were never spent on the call.
 */
static void klet_measure_switch(struct klet_carrier *c)
{
	struct klet_svc_args nop = { .op = KLET_SVC_NOP };
	struct klet_svc_args loop = { .op = KLET_SVC_NOP,
				      .a0 = KLET_MEASURE_N };
	u64 viastub = ~0ULL, body = ~0ULL;
	unsigned long flags;
	int r, i;

	for (r = 0; r < KLET_MEASURE_ROUNDS; r++) {
		u64 t0, t;

		local_irq_save(flags);
		t0 = rdtsc_ordered();
		for (i = 0; i < KLET_MEASURE_N; i++)
			klet_run_on_linux_stack(c->linux_sp, &nop);
		t = rdtsc_ordered() - t0;
		klet_run_on_linux_stack(c->linux_sp, &loop);
		local_irq_restore(flags);

		viastub = min(viastub, t);
		body = min(body, loop.ret);
	}

	c->inst->body_cycles = body / KLET_MEASURE_N;
	c->inst->stub_cycles = viastub / KLET_MEASURE_N;
}

static void klet_svc_log_write(const char *ptr, u64 len)
{
	struct klet_carrier *c = klet_current_carrier();

	if (!c->inst->stub_cycles && !READ_ONCE(c->slice_deadline_ns))
		klet_measure_switch(c);
	klet_svc_enter(KLET_SVC_LOG_WRITE, (u64)ptr, len, 0);
}

static void klet_svc_console_write(const char *ptr, u64 len)
{
	struct klet_carrier *c = klet_current_carrier();

	if (!c->inst->stub_cycles && !READ_ONCE(c->slice_deadline_ns))
		klet_measure_switch(c);
	klet_svc_enter(KLET_SVC_CONSOLE_WRITE, (u64)ptr, len, 0);
}

static s64 klet_svc_agent_xfer(u64 channel, u64 send, void *buf, u64 size)
{
	return (s64)klet_svc_enter5(KLET_SVC_AGENT_XFER, channel, send,
				    (u64)buf, size, 0);
}

static s64 klet_svc_console_read_byte(void)
{
	return (s64)klet_svc_enter(KLET_SVC_CONSOLE_READ_BYTE, 0, 0, 0);
}

static s64 klet_svc_vm_create(void)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_CREATE, 0, 0, 0);
}

static s64 klet_svc_vm_destroy(u64 space)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_DESTROY, space, 0, 0);
}

static s64 klet_svc_vm_activate(u64 space)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_ACTIVATE, space, 0, 0);
}

static s64 klet_svc_vm_map(u64 space, u64 va, u64 host_paddr, u32 prot,
			   u64 page_index)
{
	return (s64)klet_svc_enter5(KLET_SVC_VM_MAP, space, va, host_paddr,
				    prot, page_index);
}

static s64 klet_svc_vm_unmap(u64 space, u64 va, u64 len)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_UNMAP, space, va, len);
}

static s64 klet_svc_vm_protect(u64 space, u64 va, u32 prot)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_PROTECT, space, va, prot);
}

static const struct kernelet_zap_report *klet_svc_vm_collect(u64 space)
{
	return (const void *)klet_svc_enter(KLET_SVC_VM_COLLECT, space, 0, 0);
}

static s64 klet_svc_vm_map_batch(u64 space, const struct klet_vm_page *entries,
				 u64 count, u32 prot)
{
	return (s64)klet_svc_enter5(KLET_SVC_VM_MAP_BATCH, space, (u64)entries,
				    count, prot, 0);
}

static s64 klet_svc_vm_copy_batch(u64 space, const struct klet_vm_page *entries,
				  u64 count, u64 parent)
{
	return (s64)klet_svc_enter5(KLET_SVC_VM_COPY_BATCH, space, (u64)entries,
				    count, parent, 0);
}

static s64 klet_svc_vm_replace(u64 space, u64 va, u64 old, u64 new, u32 prot)
{
	return (s64)klet_svc_enter5(KLET_SVC_VM_REPLACE, space, va, old, new,
				    prot);
}

static s64 klet_svc_vm_flush(u64 space, u64 va, u64 len)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_FLUSH, space, va, len);
}

/*
 * A kill wakes the waiters, and the stub then leaves the kernelet for good
 * rather than returning into it: there is no "cancelled" error for vOSTD to
 * handle, because a kernelet that is being killed has nothing left to do. A
 * fatal signal to this carrier is caught by klet_svc_enter (klet_carrier_doom);
 * the test here also catches a sandbox that is stopping or dying because of
 * another carrier, which may wake this one before its own SIGKILL is sent.
 */
static s64 klet_svc_vm_wait(u64 space, u32 stripe, u64 expected)
{
	struct klet_carrier *c = klet_current_carrier();
	s64 ret =
		(s64)klet_svc_enter(KLET_SVC_VM_WAIT, space, stripe, expected);

	if (c->inst->dying || c->evicted || fatal_signal_pending(current)) {
		for (;;)
			klet_leave(c, KLET_DEAD);
	}
	return ret;
}

static s64 klet_svc_vm_wake(u64 space, u32 stripe)
{
	return (s64)klet_svc_enter(KLET_SVC_VM_WAKE, space, stripe, 0);
}

static u64 klet_svc_kstack_alloc(void)
{
	return klet_svc_enter(KLET_SVC_KSTACK_ALLOC, 0, 0, 0);
}

static void klet_svc_kstack_free(u64 base)
{
	klet_svc_enter(KLET_SVC_KSTACK_FREE, base, 0, 0);
}

static void klet_svc_vcpu_boot(u64 id)
{
	klet_svc_enter(KLET_SVC_VCPU_BOOT, id, 0, 0);
}

static void klet_svc_vcpu_kick(u64 id)
{
	klet_svc_enter(KLET_SVC_VCPU_KICK, id, 0, 0);
}

static void klet_svc_vcpu_idle(u64 deadline_ns)
{
	klet_svc_enter(KLET_SVC_VCPU_IDLE, deadline_ns, 0, 0);
}

static void klet_svc_slice_yield(u64 grant)
{
	klet_svc_enter(KLET_SVC_SLICE_YIELD, grant, 0, 0);
}

static u64 klet_svc_tls_base(void)
{
	return klet_svc_enter(KLET_SVC_TLS_BASE, 0, 0, 0);
}

static void klet_svc_vcpu_on_spin(void)
{
	klet_svc_enter(KLET_SVC_VCPU_ON_SPIN, 0, 0, 0);
}

static void klet_svc_fpu_save(void *area, u64 len)
{
	klet_svc_enter(KLET_SVC_FPU_SAVE, (u64)area, len, 0);
}

static void klet_svc_fpu_load(const void *area, u64 len)
{
	klet_svc_enter(KLET_SVC_FPU_LOAD, (u64)area, len, 0);
}

// Handle a slice grant on the guest stack, while the parked Linux stack
// is still available to the yield service.
struct klet_carrier *klet_prepare_user(struct klet_user_ctx *ctx, void *coro_sp)
{
	struct klet_carrier *c = klet_current_carrier();

	if (unlikely(READ_ONCE(c->slice_deadline_ns)))
		klet_svc_slice_yield(c->slice_id);
	if (!klet_park_user(c, ctx))
		return NULL;
	c->coro_sp = coro_sp;
	return c;
}

/*
 * The stopping itself goes through the stub like every other service; only the
 * final switch does not, because there is nothing to come back to.
 */
static void klet_svc_stop(u64 code)
{
	struct klet_carrier *c = klet_current_carrier();

	klet_svc_enter(KLET_SVC_STOP, code, 0, 0);

	/*
	 * The calling coroutine is abandoned: its stack is freed without
	 * unwinding, as the design says.
	 */
	for (;;)
		klet_leave(c, KLET_DEAD);
}

const struct klet_services klet_services = {
	.abi_version = KLET_VERSION,
	.log_write = klet_svc_log_write,
	.user_run = klet_user_run,
	.vm_create = klet_svc_vm_create,
	.vm_destroy = klet_svc_vm_destroy,
	.vm_activate = klet_svc_vm_activate,
	.vm_map = klet_svc_vm_map,
	.vm_unmap = klet_svc_vm_unmap,
	.vm_protect = klet_svc_vm_protect,
	.vm_flush = klet_svc_vm_flush,
	.vm_wait = klet_svc_vm_wait,
	.vm_wake = klet_svc_vm_wake,
	.kstack_alloc = klet_svc_kstack_alloc,
	.kstack_free = klet_svc_kstack_free,
	.vcpu_boot = klet_svc_vcpu_boot,
	.vcpu_kick = klet_svc_vcpu_kick,
	.vcpu_idle = klet_svc_vcpu_idle,
	.vcpu_on_spin = klet_svc_vcpu_on_spin,
	.fpu_save = klet_svc_fpu_save,
	.fpu_load = klet_svc_fpu_load,
	.stop = klet_svc_stop,
	.console_write = klet_svc_console_write,
	.console_read_byte = klet_svc_console_read_byte,
	.agent_xfer = klet_svc_agent_xfer,
	.slice_yield = klet_svc_slice_yield,
	.tls_base = klet_svc_tls_base,
	.vm_replace = klet_svc_vm_replace,
	.vm_copy_batch = klet_svc_vm_copy_batch,
	.vm_collect = klet_svc_vm_collect,
	.vm_map_batch = klet_svc_vm_map_batch,
};
