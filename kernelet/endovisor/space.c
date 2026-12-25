// SPDX-License-Identifier: GPL-2.0
// Linux owns both page table roots and the kernel mappings.
// vOSTD edits the hardware user entries until it retires the space
// or the last carrier exits.

#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/mm.h>
#include <linux/pgtable.h>
#include <linux/sched.h>
#include <linux/sched/coredump.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/rcupdate.h>
#include <linux/slab.h>
#include <linux/wait.h>
#include <linux/wait_bit.h>

#include <asm/pgtable.h>
#include <asm/trap_pf.h>
#include <asm/tlbflush.h>
#include <asm/trapnr.h>

#include "kernelet.h"

/*
 * The patch exports flush_tlb_mm_range(), but asm/tlbflush.h declares it only
 * #ifndef MODULE: Linux hides its TLB internals from modules on purpose, so the
 * export alone does not make it callable. The prototype is repeated here,
 * exactly as arch/x86/include/asm/tlbflush.h has it in v6.16.
 */
extern void flush_tlb_mm_range(struct mm_struct *mm, unsigned long start,
			       unsigned long end, unsigned int stride_shift,
			       bool freed_tables);

#define KSTAT_INC(inst, f) atomic64_inc(&(inst)->mem_stats->f)

/* ------------------------------------------------------------------ */
/* Finding a space                                                    */
/* ------------------------------------------------------------------ */

/*
 * Takes a reference that keeps the space from being destroyed under the
 * caller. Every service but vm_create goes through this: it is the check that
 * the space is this kernelet's.
 */
static struct klet_space *klet_space_get(struct klet_inst *inst, u64 id)
{
	struct klet_space *sp;

	if (id == 0 || id > inst->nr_spaces)
		return NULL;
	sp = &inst->spaces[id - 1];
	if (sp->inst != inst || !atomic_inc_not_zero(&sp->users))
		return NULL;
	if (!READ_ONCE(sp->live)) {
		if (atomic_dec_and_test(&sp->users))
			wake_up_var(&sp->users);
		return NULL;
	}
	return sp;
}

static void klet_space_put(struct klet_space *sp)
{
	if (atomic_dec_and_test(&sp->users))
		wake_up_var(&sp->users);
}

/* ------------------------------------------------------------------ */
/* User faults                                                        */
/* ------------------------------------------------------------------ */

// Linux checked CR3 before calling us. Check that the adopted mm still
// belongs to the selected space before publishing the hardware exception.
bool klet_on_user_fault(unsigned long address, unsigned long error)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_inst *inst = c->inst;

	if (unlikely(c->state != KLET_USER || !c->ctx || !c->user_live ||
		     c->exc_pending || !(error & X86_PF_USER) ||
		     READ_ONCE(inst->dying) || !klet_space_current(c) ||
		     READ_ONCE(c->vrec.space) != READ_ONCE(c->user_space->id)))
		return false;

	if ((error & (X86_PF_PROT | X86_PF_WRITE)) ==
	    (X86_PF_PROT | X86_PF_WRITE))
		KSTAT_INC(inst, mkwrites);
	else
		KSTAT_INC(inst, faults);
	c->exc_trap = X86_TRAP_PF;
	c->exc_addr = address;
	c->exc_error = error;
	c->exc_pending = true;
	set_thread_flag(TIF_NOTIFY_RESUME);
	KSTAT_INC(inst, reported);
	return true;
}

/* ------------------------------------------------------------------ */
/* vm_create, vm_destroy, vm_activate                                 */
/* ------------------------------------------------------------------ */

s64 klet_do_vm_create(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;
	struct klet_space *sp = NULL;
	struct mm_struct *mm;
	unsigned int i;

	mutex_lock(&inst->spaces_lock);
	for (i = 0; i < inst->nr_spaces; i++) {
		if (!inst->spaces[i].live && !inst->spaces[i].mm &&
		    atomic_read(&inst->spaces[i].users) == 0) {
			sp = &inst->spaces[i];
			break;
		}
	}
	if (!sp) {
		mutex_unlock(&inst->spaces_lock);
		return -KLET_LIMIT;
	}

	/* mm_alloc() plus its one addition to the cgroup's MGLRU list. */
	mm = kernelet_mm_alloc(inst->owner);
	if (!mm) {
		mutex_unlock(&inst->spaces_lock);
		return -KLET_NOMEM;
	}

	sp->inst = inst;
	WRITE_ONCE(sp->id, i + 1);
	WRITE_ONCE(sp->mm, mm);
	sp->dying = false;
	sp->rec = &inst->space_recs[i];
	init_waitqueue_head(&sp->wq);
	memset(sp->rec->lock, 0, sizeof(sp->rec->lock));

	/*
	 * Not dumpable, as the carriers are (main.c, klet_load_binary): a
	 * tenant's memory is reachable through a process whose address space
	 * this is, and only root may read it. mm_alloc() copied the flags of
	 * the carrier's own address space already; this does not depend on it.
	 */
	set_mask_bits(&mm->flags, MMF_DUMPABLE_MASK, SUID_DUMP_DISABLE);
	WRITE_ONCE(sp->rec->root_paddr, (u64)__pa(mm->context.delegated_root));
	sp->rec->gen++;
	atomic_set(&sp->users, 1); /* the space's own reference */
	smp_store_release(&sp->live, true);
	KSTAT_INC(inst, spaces);
	mutex_unlock(&inst->spaces_lock);

	return sp->id;
}

// Normal retirement has already removed every link. Forced shutdown can
// interrupt any guest operation. After the last carrier leaves, revoke
// the whole user half without following possibly incomplete guest links.
static void klet_space_revoke(struct mm_struct *mm)
{
	pgd_t *hw = mm->context.delegated_root;
	unsigned int i;

	for (i = 0; i < PTRS_PER_PGD / 2; i++)
		WRITE_ONCE(hw[i], __pgd(0));
	flush_tlb_mm_range(mm, 0, TLB_FLUSH_ALL, 0, true);
}

/* Tears a space down. Called with spaces_lock held. */
static void klet_space_teardown(struct klet_inst *inst, struct klet_space *sp)
{
	struct mm_struct *mm = sp->mm;
	unsigned int i, held = 0;

	WRITE_ONCE(sp->live, false);
	// Publish retirement before any carrier can validate a new epoch.
	// Writers hold `spaces_lock`. Saturation disables caching.
	if (inst->space_epoch != U64_MAX)
		smp_store_release(&inst->space_epoch, inst->space_epoch + 1);
	WRITE_ONCE(sp->dying, true);
	wake_up_all(&sp->wq);
	/* Drop the space's own reference and wait for the calls in flight. */
	if (!atomic_dec_and_test(&sp->users))
		wait_var_event(&sp->users, atomic_read(&sp->users) == 0);

	for (i = 0; i < KLET_SPACE_LOCK_WORDS; i++)
		if (READ_ONCE(sp->rec->lock[i]))
			held++;
	if (held && !inst->dying)
		pr_warn("kernelet: space %u destroyed with %u range-lock word(s) held\n",
			sp->id, held);

	/*
	 * A vCPU that still has it activated has none any more. Under the lock,
	 * which is what keeps a carrier in inst->vcpus from being freed.
	 */
	spin_lock(&inst->lock);
	for (i = 0; i < inst->nr_vcpus; i++) {
		struct klet_carrier *v = inst->vcpus[i];

		if (v && READ_ONCE(v->vrec.space) == sp->id)
			WRITE_ONCE(v->vrec.space, 0);
	}
	spin_unlock(&inst->lock);

	if (mm)
		klet_space_revoke(mm);

	WRITE_ONCE(sp->rec->root_paddr, 0);
	WRITE_ONCE(sp->mm, NULL);
	// An adopted or borrowed mm can outlive the grant.
#ifdef CONFIG_MEMCG
	if (mm)
		WRITE_ONCE(mm->owner, NULL);
#endif
	if (mm)
		mmput(mm);
}

s64 klet_do_vm_destroy(struct klet_carrier *c, u64 id)
{
	struct klet_inst *inst = c->inst;
	struct klet_space *sp;

	if (id == 0 || id > inst->nr_spaces)
		return -KLET_INVALID;
	mutex_lock(&inst->spaces_lock);
	sp = &inst->spaces[id - 1];
	if (!sp->live || sp->inst != inst) {
		mutex_unlock(&inst->spaces_lock);
		return -KLET_INVALID;
	}
	klet_space_teardown(inst, sp);
	mutex_unlock(&inst->spaces_lock);
	return 0;
}

/* Never sleeps: the kernel proper calls activate from its post-schedule
 * handler, with interrupts off. */
s64 klet_do_vm_activate(struct klet_carrier *c, u64 id)
{
	struct klet_space *sp = NULL;

	if (id) {
		sp = klet_space_get(c->inst, id);
		if (!sp)
			return -KLET_INVALID;
	}

	// Invalidate the previous adoption before publishing a new selection.
	// Keep the slot pinned until teardown can see the published ID.
	if (c->user_space != sp)
		c->user_space = NULL;
	WRITE_ONCE(c->adopted_epoch, 0);
	WRITE_ONCE(c->vrec.space, id);
	if (sp)
		klet_space_put(sp);
	return 0;
}

/* At sandbox destroy: carriers first (their lifelines have closed), then every
 * remaining space, then the grant. A killed kernelet runs none of its drops. */
void klet_spaces_destroy(struct klet_inst *inst)
{
	unsigned int i;

	if (!inst->space_recs)
		return;
	mutex_lock(&inst->spaces_lock);
	/*
	 * The owner pin goes with the sandbox: clear it from every mm that may
	 * outlive this, wait out RCU readers of mm->owner, then unpin.
	 */
	if (inst->owner) {
#ifdef CONFIG_MEMCG
		for (i = 0; i < inst->nr_spaces; i++)
			if (inst->spaces[i].live && inst->spaces[i].mm)
				WRITE_ONCE(inst->spaces[i].mm->owner, NULL);
#endif
		synchronize_rcu();
		put_task_struct(inst->owner);
		inst->owner = NULL;
	}
	for (i = 0; i < inst->nr_spaces; i++)
		if (inst->spaces[i].live)
			klet_space_teardown(inst, &inst->spaces[i]);
	mutex_unlock(&inst->spaces_lock);
}

/* A kill wakes every waiter of the kernelet's spaces. */
void klet_spaces_wake_all(struct klet_inst *inst)
{
	unsigned int i;

	if (!inst->space_recs)
		return;
	for (i = 0; i < inst->nr_spaces; i++)
		if (READ_ONCE(inst->spaces[i].live))
			wake_up_all(&inst->spaces[i].wq);
}

int klet_spaces_init(struct klet_inst *inst)
{
	mutex_init(&inst->spaces_lock);
	inst->space_epoch = 1;
	/* A fork-heavy workload may keep an address space per guest task. */
	inst->nr_spaces = clamp_t(u64, inst->max_tasks, 64, KLET_MAX_SPACES);
	inst->spaces = kvcalloc(inst->nr_spaces, sizeof(*inst->spaces),
				GFP_KERNEL_ACCOUNT);
	inst->space_recs = kvcalloc(inst->nr_spaces, sizeof(*inst->space_recs),
				    GFP_KERNEL_ACCOUNT);
	inst->mem_stats = kzalloc(sizeof(*inst->mem_stats), GFP_KERNEL);
	if (!inst->spaces || !inst->space_recs || !inst->mem_stats) {
		kvfree(inst->spaces);
		kvfree(inst->space_recs);
		kfree(inst->mem_stats);
		return -ENOMEM;
	}
	inst->boot.space_recs = (u64)(unsigned long)inst->space_recs;
	inst->boot.nr_space_recs = inst->nr_spaces;
	inst->boot.mem_stats = (u64)(unsigned long)inst->mem_stats;
	return 0;
}

void klet_spaces_free(struct klet_inst *inst)
{
	klet_spaces_destroy(inst);
	kvfree(inst->spaces);
	kvfree(inst->space_recs);
	inst->space_recs = NULL;
}

/* ------------------------------------------------------------------ */
/* Adoption at user_run                                               */
/* ------------------------------------------------------------------ */

int klet_space_adopt_slow(struct klet_carrier *c, u64 id)
{
	struct klet_space *sp;
	struct mm_struct *old;

	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -ENOENT;

	if (current->mm != sp->mm) {
		/* The helper consumes our reference on the new mm and hands back
		 * the old one's. */
		mmget(sp->mm);
		old = kernelet_switch_mm(sp->mm);
		atomic_inc(&c->inst->n.mm_switches);
		if (old && old != sp->mm)
			mmput(old);
		/*
		 * The carrier's blank mm is dropped at its first adoption: it is
		 * owned by the carrier, and nothing may outlive its owner.
		 */
		old = xchg(&c->blank_mm, NULL);
		if (old)
			mmput(old);
	}
	if (klet_test_hooks) {
		// Check both views after adoption without following any user link.
		WARN_ON_ONCE(read_cr3_pa() !=
			     __pa(sp->mm->context.delegated_root));
		WARN_ON_ONCE(sp->mm->map_count ||
			     memchr_inv(sp->mm->pgd, 0, PAGE_SIZE / 2));
	}
	c->user_space = sp;
	klet_space_put(sp);
	return 0;
}

/*
 * Puts the dying carrier back in its own empty address space, so that the
 * address space of a space it had adopted is not kept alive by a carrier that
 * will never run in it again.
 */
void klet_leave_space(struct klet_carrier *c)
{
	struct mm_struct *old;

	if (!c->blank_mm || !current->mm || current->mm == c->blank_mm)
		return;

	mmget(c->blank_mm);
	old = kernelet_switch_mm(c->blank_mm);
	WRITE_ONCE(c->adopted_epoch, 0);
	c->user_space = NULL;
	if (old && old != c->blank_mm)
		mmput(old);
}

/* ------------------------------------------------------------------ */
/* vm_flush: synchronous, never sleeps                                */
/* ------------------------------------------------------------------ */

/*
 * flush_tlb_mm_range() reaches every processor in the mm's CPU mask, which
 * switch_mm_irqs_off() inside kernelet_switch_mm() keeps current, and returns
 * when they have all flushed. Linux itself calls it under page-table spin
 * locks, so this service may be called while the kernelet holds the cursor.
 */
s64 klet_do_vm_flush(struct klet_carrier *c, u64 id, u64 va, u64 len)
{
	struct klet_space *sp;

	// No guest upcall can change this carrier's selection inside a service.
	// Its Linux `mm` may still reflect the last `user_run`.
	if (id == KLET_SPACE_CURRENT) {
		id = READ_ONCE(c->vrec.space);
		if (!id)
			return 0;
	}
	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -KLET_INVALID;
	if (len == U64_MAX) {
		flush_tlb_mm_range(sp->mm, 0, TLB_FLUSH_ALL, 0, true);
		KSTAT_INC(c->inst, flush_alls);
	} else {
		if ((va & ~PAGE_MASK) || (len & ~PAGE_MASK) || va + len < va) {
			klet_space_put(sp);
			return -KLET_INVALID;
		}
		if (len)
			flush_tlb_mm_range(sp->mm, va, va + len, PAGE_SHIFT,
					   false);
		KSTAT_INC(c->inst, flushes);
	}
	klet_space_put(sp);
	return 0;
}

/* ------------------------------------------------------------------ */
/* vm_wait, vm_wake: the range lock's slow path                       */
/* ------------------------------------------------------------------ */

/*
 * A futex whose waiters are carriers. The lock words live in the space's shared
 * record, so the kernelet names one by index and no address crosses. The word
 * is read under the space's wait-queue lock, and the carrier is on the queue
 * before that lock is dropped; a releaser changes the word with one atomic
 * read-modify-write and then wakes under the same lock, so the wake-up cannot
 * be lost. Returns 0 when the caller should retry its compare-and-swap. On a
 * kill the sleep ends and the epilogue leaves the kernelet for good (there is
 * no -KLET_CANCEL).
 */
s64 klet_do_vm_wait(struct klet_carrier *c, u64 id, u32 stripe, u64 expected)
{
	struct klet_inst *inst = c->inst;
	wait_queue_entry_t wait;
	struct klet_space *sp;
	unsigned long flags;

	if (READ_ONCE(c->vrec.irq_off))
		return -KLET_STATE; /* the sleeping contract */
	if (stripe >= KLET_SPACE_LOCK_WORDS)
		return -KLET_INVALID;
	sp = klet_space_get(inst, id);
	if (!sp)
		return -KLET_INVALID;
	KSTAT_INC(inst, waits);

	init_wait_entry(&wait, 0);
	spin_lock_irqsave(&sp->wq.lock, flags);
	if (READ_ONCE(sp->rec->lock[stripe]) != expected ||
	    READ_ONCE(sp->dying) || inst->dying) {
		spin_unlock_irqrestore(&sp->wq.lock, flags);
		klet_space_put(sp);
		return 0;
	}
	__add_wait_queue_entry_tail(&sp->wq, &wait);
	set_current_state(TASK_KILLABLE | TASK_FREEZABLE);
	spin_unlock_irqrestore(&sp->wq.lock, flags);

	KSTAT_INC(inst, wait_sleeps);
	schedule();
	finish_wait(&sp->wq, &wait);
	klet_space_put(sp);
	return 0;
}

/* Never sleeps: wakes every waiter, under the same lock. */
s64 klet_do_vm_wake(struct klet_carrier *c, u64 id, u32 stripe)
{
	struct klet_space *sp;

	if (stripe >= KLET_SPACE_LOCK_WORDS)
		return -KLET_INVALID;
	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -KLET_INVALID;
	KSTAT_INC(c->inst, wakes);
	wake_up_all(&sp->wq);
	klet_space_put(sp);
	return 0;
}
