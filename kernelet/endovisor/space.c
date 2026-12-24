// SPDX-License-Identifier: GPL-2.0
/*
 * Tenant memory on Linux's own page tables.
 *
 * vOSTD's VmSpace is a Linux address space. Its page table is the only page
 * table the tenant process has: the endovisor writes it through Linux's own
 * functions, in the vm_* services, and vOSTD reads it through the direct map.
 *
 * Per space: an mm from mm_alloc(), on which the endovisor keeps the user
 * reference until vm_destroy (that reference is what keeps exit_mmap(), the one
 * place the area's page-table pages are freed, from running while vOSTD reads
 * them locklessly); a file with an inode of its own; and the one PFN-mapped
 * area over the whole user range, made at vm_create so that vm_map has
 * somewhere to insert before any carrier runs the process.
 *
 * The area's ->fault and ->pfn_mkwrite only record the fault for the kernel
 * proper and return VM_FAULT_NOPAGE. No ->map_pages (no fault-around by Linux)
 * and no ->access (ptrace and /proc/pid/mem, refused by get_user_pages() for a
 * VM_IO | VM_PFNMAP area, fall back to it).
 *
 * A carrier runs the threads of more than one tenant process, so the address
 * space it is in is not its own: on its way to user mode it adopts the one its
 * virtual CPU has activated (klet_space_adopt), with the patch's
 * kernelet_switch_mm(), and when it dies it goes back to its own empty one
 * (klet_leave_space).
 */

#include <linux/delay.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/mm.h>
#include <linux/mman.h>
#include <linux/module.h>
#include <linux/mount.h>
#include <linux/pfn.h>
#include <linux/pgtable.h>
#include <linux/pseudo_fs.h>
#include <linux/sched.h>
#include <linux/sched/coredump.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/sched/task.h>
#include <linux/rcupdate.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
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

/*
 * The tree's user range exactly, [VMAR_LOWEST_ADDR, MAX_USERSPACE_VADDR): 64 KiB
 * up to 2^47 minus one page, which is TASK_SIZE_MAX under four-level paging, so
 * that every page the kernel proper can map, the top one included, is inside
 * the area. A space's mm from mm_alloc() has no exec stack to leave room for.
 */
#define KLET_AREA_START KLET_WINDOW_START
#define KLET_AREA_END TASK_SIZE_MAX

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
/* The area                                                           */
/* ------------------------------------------------------------------ */

/*
 * Records a fault of the tenant's for the kernel proper: the carrier's pending
 * exception, picked up by the resume hook, which returns from user_run with a
 * page fault. Nothing is inserted; the kernel proper's handler maps, which
 * inserts, and the instruction is retried with no second fault.
 */
static void klet_queue_user_fault(struct klet_carrier *c, unsigned long address,
				  unsigned long error_code)
{
	c->exc_trap = X86_TRAP_PF;
	c->exc_addr = address & PAGE_MASK;
	c->exc_error = error_code;
	c->exc_pending = true;
	set_thread_flag(TIF_NOTIFY_RESUME);
	KSTAT_INC(c->inst, reported);
}

static vm_fault_t klet_space_report(struct vm_fault *vmf, bool mkwrite)
{
	struct vm_area_struct *vma = vmf->vma;
	struct klet_space *sp = vma->vm_file ? vma->vm_file->private_data :
					       NULL;
	struct klet_carrier *c =
		current->carrier_hooks ? klet_current_carrier() : NULL;
	bool user = !!(vmf->flags & FAULT_FLAG_USER);
	bool write = mkwrite || !!(vmf->flags & FAULT_FLAG_WRITE);
	bool exec = !!(vmf->flags & FAULT_FLAG_INSTRUCTION);
	struct klet_inst *inst;

	if (!sp)
		return VM_FAULT_SIGBUS;
	inst = sp->inst;
	if (mkwrite)
		KSTAT_INC(inst, mkwrites);
	else
		KSTAT_INC(inst, faults);

	if (!c || c->inst != inst || inst->dying)
		return VM_FAULT_SIGBUS;

	/*
	 * A kernel-mode access is Linux's own (get_user() on an area address): the
	 * kernelet is never told, and Linux's exception table turns the SIGBUS
	 * into -EFAULT.
	 */
	if (!user) {
		KSTAT_INC(inst, kernel_faults);
		return VM_FAULT_SIGBUS;
	}

	klet_queue_user_fault(c, vmf->address,
			      (mkwrite ? 1 : 0) | (write ? 2 : 0) | 4 |
				      (exec ? 16 : 0));
	return VM_FAULT_NOPAGE;
}

static vm_fault_t klet_space_fault(struct vm_fault *vmf)
{
	return klet_space_report(vmf, false);
}

/*
 * A write to a present, read-only entry of a VM_SHARED area. Without this op
 * wp_pfn_shared() would make the entry writable on Linux's own authority;
 * VM_FAULT_NOPAGE stops it (mm/memory.c, wp_pfn_shared, v6.16).
 */
static vm_fault_t klet_space_pfn_mkwrite(struct vm_fault *vmf)
{
	return klet_space_report(vmf, true);
}

static const struct vm_operations_struct klet_space_vm_ops = {
	.fault = klet_space_fault,
	.pfn_mkwrite = klet_space_pfn_mkwrite,
	/* deliberately no .map_pages and no .access */
};

// The x86 fault path has checked access and holds a read lock on this
// VMA. Report the event only. The normal resume loop enters the guest
// after Linux drops the VMA lock, including for COW write faults.
bool klet_on_user_fault(struct vm_area_struct *vma, unsigned long address,
			unsigned long error_code)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_inst *inst = c->inst;
	struct klet_space *sp;

	if (unlikely(vma->vm_ops != &klet_space_vm_ops || !vma->vm_file ||
		     !(vma->vm_flags & VM_PFNMAP) ||
		     vma->vm_mm != current->mm || c->state != KLET_USER ||
		     !c->user_live || !c->ctx || c->exc_pending ||
		     READ_ONCE(inst->dying)))
		return false;

	// Preserve the generic path for special faults and protection
	// failures other than a write to a read-only user page.
	if (unlikely(!(error_code & X86_PF_USER) ||
		     (error_code & ~(X86_PF_USER | X86_PF_PROT | X86_PF_WRITE |
				     X86_PF_INSTR)) ||
		     ((error_code & X86_PF_PROT) &&
		      !(error_code & X86_PF_WRITE))))
		return false;

	sp = klet_space_get(inst, READ_ONCE(c->vrec.space));
	if (unlikely(!sp))
		return false;
	if (unlikely(sp->mm != vma->vm_mm || sp->file != vma->vm_file ||
		     vma->vm_file->private_data != sp ||
		     vma->vm_start != sp->start || vma->vm_end != sp->end)) {
		klet_space_put(sp);
		return false;
	}

	if (error_code & X86_PF_PROT)
		KSTAT_INC(inst, mkwrites);
	else
		KSTAT_INC(inst, faults);
	klet_queue_user_fault(c, address, error_code);
	klet_space_put(sp);
	return true;
}

static int klet_space_mmap(struct file *file, struct vm_area_struct *vma)
{
	struct klet_space *sp = file->private_data;

	if (!current->carrier_hooks)
		return -EPERM;
	/* The area belongs in its own space's address space and nowhere else. */
	if (!sp || vma->vm_mm != sp->mm) {
		pr_err("kernelet: space %u's area would be mapped into mm %p, not its own %p (current->mm %p)\n",
		       sp ? sp->id : 0, vma->vm_mm, sp ? sp->mm : NULL,
		       current->mm);
		return -EINVAL;
	}

	vm_flags_set(vma, VM_PFNMAP | VM_IO | VM_DONTEXPAND | VM_DONTDUMP |
				  VM_DONTCOPY);
	vma->vm_ops = &klet_space_vm_ops;
	return 0;
}

/* .owner: the last fput() of the file may run after the mm's module
 * reference has gone, and the file's operations must not outlive the module. */
static const struct file_operations klet_space_fops = {
	.owner = THIS_MODULE,
	.mmap = klet_space_mmap,
	.llseek = noop_llseek,
};

// This private mount backs tenant address spaces, including executable text.
// Linux 6.16 forbids executable mappings on `anon_inodefs`.
// Keep the per-inode LSM hook and normal `mmap` checks on this mount.
static struct vfsmount *klet_space_mnt;

static int klet_space_fs_context(struct fs_context *fc)
{
	if (!init_pseudo(fc, 0x4b4c4554)) /* "KLET" */
		return -ENOMEM;
	fc->s_iflags |= SB_I_NODEV;
	return 0;
}

static struct file_system_type klet_space_fs = {
	.name = "kernelet-space",
	.init_fs_context = klet_space_fs_context,
	.kill_sb = kill_anon_super,
};

int klet_space_fs_init(void)
{
	klet_space_mnt = kern_mount(&klet_space_fs);
	return PTR_ERR_OR_ZERO(klet_space_mnt);
}

void klet_space_fs_exit(void)
{
	kern_unmount(klet_space_mnt);
}

static struct file *klet_space_file(struct klet_space *sp)
{
	const char *name = "[kernelet-space]";
	struct inode *inode;
	struct file *file;

	inode = anon_inode_make_secure_inode(klet_space_mnt->mnt_sb, name,
					     NULL);
	if (IS_ERR(inode))
		return ERR_CAST(inode);

	// `alloc_file_pseudo()` consumes both references on success.
	__module_get(THIS_MODULE);
	file = alloc_file_pseudo(inode, klet_space_mnt, name, O_RDWR,
				 &klet_space_fops);
	if (IS_ERR(file)) {
		iput(inode);
		module_put(THIS_MODULE);
		return file;
	}
	file->private_data = sp;
	return file;
}

/*
 * Makes the area in @sp's mm. vm_mmap() works on current->mm only, so the
 * calling carrier adopts the new address space for the length of the call and
 * goes back to whatever it had: two page-table loads per process creation.
 */
static int klet_space_make_area(struct klet_space *sp)
{
	struct mm_struct *prev, *back;
	struct vm_area_struct *vma;
	unsigned long ret;
	bool ok = false;

	mmget(sp->mm);
	prev = kernelet_switch_mm(sp->mm); /* we now own prev's reference */

	ret = vm_mmap(sp->file, KLET_AREA_START,
		      KLET_AREA_END - KLET_AREA_START,
		      PROT_READ | PROT_WRITE | PROT_EXEC,
		      MAP_SHARED | MAP_FIXED, KLET_AREA_START);
	if (!IS_ERR_VALUE(ret) && ret == KLET_AREA_START) {
		mmap_read_lock(sp->mm);
		vma = vma_lookup(sp->mm, KLET_AREA_START);
		ok = vma && vma->vm_start == KLET_AREA_START &&
		     vma->vm_end == KLET_AREA_END &&
		     (vma->vm_flags & VM_PFNMAP) && (vma->vm_flags & VM_SHARED);
		mmap_read_unlock(sp->mm);
	}

	back = kernelet_switch_mm(prev); /* consumes prev's, returns ours */
	if (back)
		mmput(back);

	if (IS_ERR_VALUE(ret))
		return (int)ret;
	if (!ok)
		return -EINVAL;
	sp->start = KLET_AREA_START;
	sp->end = KLET_AREA_END;
	return 0;
}

/*
 * Every service that edits a space's page table takes the address space's
 * read lock and finds the area afresh rather than keeping a pointer to it,
 * because a vm_area_struct is only guaranteed to exist while that lock is
 * held. Returns the area
 * with the lock held, or NULL with it released.
 */
static struct vm_area_struct *klet_space_lock_area(struct klet_space *sp)
{
	struct vm_area_struct *vma;

	mmap_read_lock(sp->mm);
	vma = vma_lookup(sp->mm, sp->start);
	if (!vma || vma->vm_file != sp->file || !(vma->vm_flags & VM_PFNMAP)) {
		mmap_read_unlock(sp->mm);
		return NULL;
	}
	return vma;
}

/*
 * The pmd for @va if a page table exists there, else NULL. Page-table pages
 * of the area are freed only in exit_mmap(), which the endovisor's
 * reference holds off, so the walk needs no lock to stay valid.
 */
static pmd_t *klet_space_pmd(struct mm_struct *mm, unsigned long va)
{
	pgd_t *pgd;
	p4d_t *p4d;
	pud_t *pud;
	pmd_t *pmd, pmdv;

	pgd = pgd_offset(mm, va);
	if (pgd_none(READ_ONCE(*pgd)))
		return NULL;
	p4d = p4d_offset(pgd, va);
	if (p4d_none(READ_ONCE(*p4d)))
		return NULL;
	pud = pud_offset(p4d, va);
	if (pud_none(READ_ONCE(*pud)) || pud_leaf(READ_ONCE(*pud)))
		return NULL;
	pmd = pmd_offset(pud, va);
	pmdv = pmdp_get_lockless(pmd);
	if (pmd_none(pmdv) || pmd_leaf(pmdv))
		return NULL;
	return pmd;
}

/*
 * Runs @fn on the entries of [va, va + len), which must lie within one page
 * table that already exists, under that table's PTE lock.
 *
 * pte_offset_map_lock() is what the design names, but __pte_offset_map_lock()
 * is not exported to modules in v6.16, and follow_pfnmap_start(), which is,
 * "must not be used to modify PTE content". apply_to_page_range() is exported
 * and, in its create variant, calls @fn for every slot (the v6.12 bug of the
 * apply_to_existing_page_range() loop is on the !create path only); with the
 * pmd known to exist it allocates nothing.
 */
static int klet_space_ptes(struct mm_struct *mm, unsigned long va,
			   unsigned long len, pte_fn_t fn, void *data)
{
	if (!klet_space_pmd(mm, va))
		return -ENOENT;
	return apply_to_page_range(mm, va, len, fn, data);
}

struct klet_pte_ctx {
	unsigned long pfn;
	pgprot_t prot;
	bool done;
};

static int klet_pte_is_pfn(pte_t *pte, unsigned long addr, void *data)
{
	struct klet_pte_ctx *ctx = data;
	pte_t e = ptep_get(pte);

	ctx->done = pte_present(e) && pte_special(e) && pte_pfn(e) == ctx->pfn;
	return 0;
}

/*
 * Rewrites one present entry's protection in place with one compare-and-swap,
 * so that a lockless reader never sees it absent (Linux's own
 * ptep_modify_prot_start() clears it first) and the hardware's accessed and
 * dirty updates are not lost. pte_modify() keeps the frame number, the special
 * bit and A/D.
 */
static int klet_pte_protect(pte_t *pte, unsigned long addr, void *data)
{
	struct klet_pte_ctx *ctx = data;
	pte_t old = ptep_get(pte), new;

	if (!pte_present(old))
		return -EINVAL; /* create=true calls us for an empty slot too */
	do {
		new = pte_modify(old, ctx->prot);
	} while (!try_cmpxchg64((u64 *)&pte->pte, (u64 *)&old.pte,
				pte_val(new)));
	ctx->done = true;
	return 0;
}

/* ------------------------------------------------------------------ */
/* vm_create, vm_destroy, vm_activate                                 */
/* ------------------------------------------------------------------ */

s64 klet_do_vm_create(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;
	struct klet_space *sp = NULL;
	struct mm_struct *mm;
	struct file *file;
	unsigned int i;
	int err;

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

	/*
	 * An inode of its own: anon_inode_getfile() would hand every space the one
	 * shared anonymous inode, and every space's area would then sit in one
	 * i_mmap tree, which every rmap walk over any of them would traverse.
	 */
	file = klet_space_file(sp);
	if (IS_ERR(file)) {
		/* An LSM may refuse it (security_inode_init_security_anon). */
		pr_err("kernelet: vm_create: cannot create space file: %ld\n",
		       PTR_ERR(file));
		mmput(mm);
		mutex_unlock(&inst->spaces_lock);
		return -KLET_NOMEM;
	}

	sp->inst = inst;
	WRITE_ONCE(sp->id, i + 1);
	WRITE_ONCE(sp->mm, mm);
	sp->file = file;
	sp->dying = false;
	sp->cleared = false;
	sp->rec = &inst->space_recs[i];
	init_waitqueue_head(&sp->wq);
	memset(sp->rec->lock, 0, sizeof(sp->rec->lock));

	err = klet_space_make_area(sp);
	if (err) {
		pr_err("kernelet: vm_create: cannot make the area: %d\n", err);
		fput(file);
		mmput(mm);
		WRITE_ONCE(sp->mm, NULL);
		sp->file = NULL;
		mutex_unlock(&inst->spaces_lock);
		return -KLET_NOMEM;
	}

	/*
	 * Not dumpable, as the carriers are (main.c, klet_load_binary): a
	 * tenant's memory is reachable through a process whose address space
	 * this is, and only root may read it. mm_alloc() copied the flags of
	 * the carrier's own address space already; this does not depend on it.
	 */
	set_mask_bits(&mm->flags, MMF_DUMPABLE_MASK, SUID_DUMP_DISABLE);
	WRITE_ONCE(sp->rec->root_paddr, (u64)__pa(mm->pgd));
	sp->rec->gen++;
	atomic_set(&sp->users, 1); /* the space's own reference */
	smp_store_release(&sp->live, true);
	KSTAT_INC(inst, spaces);
	mutex_unlock(&inst->spaces_lock);

	if (atomic64_read(&inst->mem_stats->spaces) <= 4)
		pr_info("kernelet: space %u created: root %#llx, area [%#lx, %#lx), its own inode, mm owner %s\n",
			sp->id, sp->rec->root_paddr, sp->start, sp->end,
#ifdef CONFIG_MEMCG
			READ_ONCE(mm->owner) ? "a task" : "none"
#else
			"n/a"
#endif
		);
	return sp->id;
}

/*
 * Clears every entry of the area and flushes, under the read lock, so that no
 * page table anywhere maps a frame of the grant whoever still holds a
 * reference to the address space.
 */
static void klet_space_zap_all(struct klet_space *sp)
{
	struct vm_area_struct *vma = klet_space_lock_area(sp);

	if (!vma)
		return;
	zap_vma_ptes(vma, sp->start, sp->end - sp->start);
	mmap_read_unlock(sp->mm);
}

/* Tears a space down. Called with spaces_lock held. */
static void klet_space_teardown(struct klet_inst *inst, struct klet_space *sp)
{
	struct mm_struct *mm = sp->mm;
	struct file *file = sp->file;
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

	// All in-flight operations are drained. Never trust a guest claim
	// that the space is empty, including on forced sandbox teardown.
	if (mm && !READ_ONCE(sp->cleared))
		klet_space_zap_all(sp);

	kfree(sp->report);
	sp->report = NULL;
	WRITE_ONCE(sp->rec->root_paddr, 0);
	WRITE_ONCE(sp->mm, NULL);
	sp->file = NULL;
	/*
	 * The endovisor's reference. A carrier that still has this mm adopted keeps
	 * its own and drops it when it next adopts something else, or dies; only
	 * then does exit_mmap() free the page tables.
	 */
	if (file)
		fput(file);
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
/* vm_map                                                             */
/* ------------------------------------------------------------------ */

/*
 * Linux's pgprot_t, built from Linux's own constants and the three bits; the
 * kernelet never supplies page-table bits. R must be set: a page without read
 * permission has no Linux entry at all (vOSTD keeps it in its withheld set).
 * RAM is write-back, which is also what track_pfn_insert() imposes on it.
 */
static int klet_prot_to_pgprot(u32 prot, pgprot_t *out)
{
	unsigned long vm_flags = VM_SHARED | VM_READ;

	if (prot & ~KLET_PROT_VALID)
		return -KLET_INVALID;
	if (!(prot & KLET_PROT_READ))
		return -KLET_INVALID;
	if (prot & KLET_PROT_LARGE)
		return -KLET_INVALID; /* 4 KiB pages only, in this version */
	if (prot & KLET_PROT_CACHE_MASK)
		return -KLET_INVALID; /* write-back only */
	if (prot & KLET_PROT_WRITE)
		vm_flags |= VM_WRITE;
	if (prot & KLET_PROT_EXEC)
		vm_flags |= VM_EXEC;
	*out = vm_get_page_prot(vm_flags);
	return 0;
}

/* Called with the area's read lock held. */
static s64 klet_space_insert(struct klet_space *sp, struct vm_area_struct *vma,
			     u64 va, u64 host_paddr, u64 page_index,
			     pgprot_t pgprot)
{
	unsigned long pfn = host_paddr >> PAGE_SHIFT;
	struct klet_pte_ctx ctx = { .done = false };
	vm_fault_t ret;

	if (!klet_owns_frame(sp->inst, host_paddr, page_index))
		return -KLET_NOT_OWNED;
	if ((va & ~PAGE_MASK) || va < sp->start || va >= sp->end)
		return -KLET_INVALID;

	ret = vmf_insert_pfn_prot(vma, va, pfn, pgprot);
	if (ret & VM_FAULT_OOM)
		return -KLET_LIMIT; /* no page-table page */
	if (ret != VM_FAULT_NOPAGE)
		return -KLET_INVALID;

	/*
	 * insert_pfn() leaves an existing entry alone and still says
	 * VM_FAULT_NOPAGE, so the slot is checked afterwards, under its PTE lock:
	 * it must hold the entry just made. A different frame there means the
	 * range lock failed to exclude a writer, a vOSTD bug.
	 */
	ctx.pfn = pfn;
	klet_space_ptes(sp->mm, va, PAGE_SIZE, klet_pte_is_pfn, &ctx);
	if (!ctx.done)
		return -KLET_INVALID;
	return 0;
}

static void klet_test_sleep(u32 prot)
{
	if ((prot & KLET_PROT_TEST_SLEEP) && klet_test_hooks)
		msleep(klet_test_sleep_ms);
}

s64 klet_do_vm_map(struct klet_carrier *c, u64 id, u64 va, u64 host_paddr,
		   u32 prot, u64 page_index)
{
	struct vm_area_struct *vma;
	struct klet_space *sp;
	pgprot_t pgprot;
	s64 err;

	err = klet_prot_to_pgprot(prot, &pgprot);
	if (err)
		return err;
	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -KLET_INVALID;
	KSTAT_INC(c->inst, maps);
	klet_test_sleep(prot);
	vma = klet_space_lock_area(sp);
	if (!vma) {
		klet_space_put(sp);
		return -KLET_INVALID;
	}
	WRITE_ONCE(sp->cleared, false);
	err = klet_space_insert(sp, vma, va, host_paddr, page_index, pgprot);
	mmap_read_unlock(sp->mm);
	klet_space_put(sp);
	return err;
}

/* ------------------------------------------------------------------ */
// A full-range exclusive cursor pins the space until the caller copies
// the report. Never write through a caller-supplied pointer. A NULL result
// means that the ordinary unmap path can run without any prior changes.
const struct kernelet_zap_report *klet_do_vm_collect(struct klet_carrier *c,
						     u64 id)
{
	struct kernelet_zap_report *report = NULL;
	struct klet_space *sp;
	struct vm_area_struct *vma;

	static_assert(sizeof(*report) == PAGE_SIZE);
	sp = klet_space_get(c->inst, id);

	if (!sp)
		return NULL;
	mmap_write_lock(sp->mm);
	vma = vma_lookup(sp->mm, sp->start);
	if (!vma || vma->vm_file != sp->file || !(vma->vm_flags & VM_PFNMAP) ||
	    vma->vm_start != sp->start || vma->vm_end != sp->end)
		goto out;

	if (!sp->report)
		sp->report = kzalloc(sizeof(*sp->report), GFP_KERNEL);
	report = sp->report;
	if (!report)
		goto out;

	KSTAT_INC(c->inst, unmaps);
	kernelet_zap_collect_page(vma, report);
	WRITE_ONCE(sp->cleared, !report->more);
out:
	mmap_write_unlock(sp->mm);
	klet_space_put(sp);
	return report;
}

/* ------------------------------------------------------------------ */
/* vm_unmap: zap_vma_ptes(), flushed before it returns                */
/* ------------------------------------------------------------------ */

/*
 * zap_vma_ptes() clears every present entry of the range, special ones
 * included, and flushes it through Linux's own gather-and-finish before it
 * returns. It is void, and silently does nothing for a range not wholly inside
 * the area, which is why the range is clipped to the area first. The count of
 * entries cleared is vOSTD's own, from its walk before the call.
 */
s64 klet_do_vm_unmap(struct klet_carrier *c, u64 id, u64 va, u64 len)
{
	struct vm_area_struct *vma;
	struct klet_space *sp;
	u64 end;

	if ((va & ~PAGE_MASK) || (len & ~PAGE_MASK) || len == 0 ||
	    va + len < va)
		return -KLET_INVALID;
	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -KLET_INVALID;
	KSTAT_INC(c->inst, unmaps);
	/* Clip to the area: nothing outside it is ever mapped. */
	end = min_t(u64, va + len, sp->end);
	if (va < sp->start)
		va = sp->start;
	if (va >= end) {
		klet_space_put(sp);
		return 0;
	}
	if (va == sp->start && end == sp->end) {
		s64 ret = -KLET_INVALID;

		// Exclude every mapping service until the zap and its synchronous
		// flush have completed. Only publish the proof for the exact VMA.
		mmap_write_lock(sp->mm);
		vma = vma_lookup(sp->mm, va);
		if (vma && vma->vm_file == sp->file &&
		    (vma->vm_flags & VM_PFNMAP) && vma->vm_start == va &&
		    vma->vm_end == end) {
			zap_vma_ptes(vma, va, end - va);
			WRITE_ONCE(sp->cleared, true);
			ret = 0;
		}
		mmap_write_unlock(sp->mm);
		klet_space_put(sp);
		return ret;
	}
	vma = klet_space_lock_area(sp);
	if (!vma) {
		klet_space_put(sp);
		return -KLET_INVALID;
	}
	zap_vma_ptes(vma, va, end - va); /* clears and flushes */
	mmap_read_unlock(sp->mm);
	klet_space_put(sp);
	return 0;
}

struct klet_replace_ctx {
	struct mm_struct *mm;
	unsigned long old_pfn;
	pte_t entry;
	bool done;
};

// Called with the PTE lock held. Both frames stay pinned through the flush.
// No operation after the clear can fail or require a new page-table page.
static int klet_pte_replace(pte_t *pte, unsigned long addr, void *data)
{
	struct klet_replace_ctx *ctx = data;
	pte_t old = ptep_get(pte);

	if (!pte_present(old) || !pte_special(old) ||
	    pte_pfn(old) != ctx->old_pfn)
		return -EINVAL;

	ptep_get_and_clear(ctx->mm, addr, pte);
	flush_tlb_mm_range(ctx->mm, addr, addr + PAGE_SIZE, PAGE_SHIFT, false);
	set_pte_at(ctx->mm, addr, pte, ctx->entry);
	ctx->done = true;
	return 0;
}

s64 klet_do_vm_replace(struct klet_carrier *c, u64 id, u64 va, u64 old, u64 new,
		       u32 prot)
{
	struct klet_replace_ctx ctx = {};
	struct klet_space *sp;
	struct vm_area_struct *vma;
	pgprot_t pgprot;
	struct page *page;
	s64 err = -KLET_INVALID;

	if (((va | old) & ~PAGE_MASK) || klet_prot_to_pgprot(prot, &pgprot))
		return -KLET_INVALID;
	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -KLET_INVALID;
	if (va < sp->start || va >= sp->end)
		goto out;
	page = klet_grant_data_page(sp->inst, new);
	if (!page) {
		err = -KLET_NOT_OWNED;
		goto out;
	}
	vma = klet_space_lock_area(sp);
	if (!vma)
		goto out;
	if (va >= vma->vm_start && va < vma->vm_end) {
		ctx.mm = sp->mm;
		ctx.old_pfn = old >> PAGE_SHIFT;
		ctx.entry = pte_mkspecial(pfn_pte(page_to_pfn(page), pgprot));
		klet_space_ptes(sp->mm, va, PAGE_SIZE, klet_pte_replace, &ctx);
		if (ctx.done) {
			KSTAT_INC(c->inst, maps);
			KSTAT_INC(c->inst, unmaps);
			err = 0;
		}
	}
	mmap_read_unlock(sp->mm);
out:
	klet_space_put(sp);
	return err;
}

/* ------------------------------------------------------------------ */
/* vm_protect: one page, rewritten in place, not flushed              */
/* ------------------------------------------------------------------ */

s64 klet_do_vm_protect(struct klet_carrier *c, u64 id, u64 va, u32 prot)
{
	struct klet_pte_ctx ctx = { .done = false };
	struct vm_area_struct *vma;
	struct klet_space *sp;
	s64 err;

	err = klet_prot_to_pgprot(prot, &ctx.prot);
	if (err)
		return err;
	if (va & ~PAGE_MASK)
		return -KLET_INVALID;
	sp = klet_space_get(c->inst, id);
	if (!sp)
		return -KLET_INVALID;
	KSTAT_INC(c->inst, protects);
	if (va < sp->start || va >= sp->end) {
		klet_space_put(sp);
		return -KLET_INVALID;
	}
	vma = klet_space_lock_area(sp);
	if (!vma) {
		klet_space_put(sp);
		return -KLET_INVALID;
	}
	if (klet_space_ptes(sp->mm, va, PAGE_SIZE, klet_pte_protect, &ctx))
		ctx.done = false;
	mmap_read_unlock(sp->mm);
	klet_space_put(sp);
	if (!ctx.done)
		return -KLET_INVALID; /* no entry there: a vOSTD bug */
	KSTAT_INC(c->inst, protected_);
	return 1;
}

// Only the host constructs PTEs. The caller supplies frame addresses.
struct klet_pte_batch {
	struct klet_vm_page entries[KLET_VM_BATCH_MAX];
	struct vm_area_struct *vma;
	unsigned int next;
	unsigned int protected;
};

static int klet_copy_source(pte_t *pte, unsigned long addr, void *data)
{
	struct klet_pte_batch *batch = data;
	struct klet_vm_page *entry = &batch->entries[batch->next];
	pte_t old = ptep_get(pte);

	if (entry->va != addr || !pte_present(old) || !pte_special(old) ||
	    !(pte_flags(old) & _PAGE_USER) ||
	    pte_pfn(old) != entry->paddr >> PAGE_SHIFT)
		return -EINVAL;

	if (pte_write(old)) {
		ptep_set_wrprotect(batch->vma->vm_mm, addr, pte);
		batch->protected ++;
	}
	// Preserve the already validated parent PFN, PAT and execute permissions.
	// A/D updates racing with the snapshot only belong to the parent.
	entry->child = pte_mkyoung(pte_mkclean(pte_wrprotect(old)));
	batch->next++;
	return 0;
}

static int klet_install_pte(pte_t *pte, unsigned long addr, void *data)
{
	struct klet_pte_batch *batch = data;
	struct klet_vm_page *entry = &batch->entries[batch->next];

	if (entry->va != addr || !pte_none(ptep_get(pte)))
		return -EINVAL;
	set_pte_at(batch->vma->vm_mm, addr, pte, entry->child);
	update_mmu_cache(batch->vma, addr, pte);
	batch->next++;
	return 0;
}

// apply_to_page_range() allocates missing destination tables and holds the
// PTE lock across a run. Do not allocate a missing source or fill holes.
static int klet_walk_runs(struct klet_pte_batch *batch, struct klet_space *sp,
			  struct vm_area_struct *vma, unsigned int count,
			  bool source)
{
	batch->vma = vma;
	while (batch->next < count) {
		unsigned int first = batch->next, last = first + 1;
		unsigned long va = batch->entries[first].va;
		unsigned long len;
		int ret;

		while (last < count &&
		       batch->entries[last].va ==
			       va + (last - first) * PAGE_SIZE &&
		       (batch->entries[last].va & PMD_MASK) == (va & PMD_MASK))
			last++;
		len = (last - first) * PAGE_SIZE;
		if (source)
			ret = klet_space_ptes(sp->mm, va, len, klet_copy_source,
					      batch);
		else
			ret = apply_to_page_range(sp->mm, va, len,
						  klet_install_pte, batch);
		if (ret || batch->next != last)
			return -EINVAL;
	}
	return 0;
}

// Snapshot the array once. Verify the entire request before changing a PTE.
static int klet_load_batch(struct klet_pte_batch *batch, struct klet_space *dst,
			   const struct klet_vm_page *entries, u64 count)
{
	unsigned int i;

	if (!count || count > KLET_VM_BATCH_MAX || !entries ||
	    (u64)entries + count * sizeof(*entries) < (u64)entries ||
	    copy_from_kernel_nofault(batch->entries, entries,
				     count * sizeof(*entries)))
		return -KLET_INVALID;

	for (i = 0; i < count; i++) {
		struct klet_vm_page *e = &batch->entries[i];
		struct page *page;

		if ((e->va & ~PAGE_MASK) ||
		    (i && e->va <= batch->entries[i - 1].va) ||
		    e->va < dst->start || e->va >= dst->end)
			return -KLET_INVALID;
		page = klet_grant_data_page(dst->inst, e->page_index);
		if (!page)
			return -KLET_NOT_OWNED;
		e->paddr = page_to_phys(page);
	}
	return 0;
}

// A failure after some insertions still transfers exactly those references.
static s64 klet_install_batch(struct klet_pte_batch *batch,
			      struct klet_space *dst, unsigned int count)
{
	struct vm_area_struct *vma = klet_space_lock_area(dst);
	int err;

	if (!vma)
		return -KLET_INVALID;
	if (vma->vm_start != dst->start || vma->vm_end != dst->end) {
		mmap_read_unlock(dst->mm);
		return -KLET_INVALID;
	}
	batch->next = 0;
	WRITE_ONCE(dst->cleared, false);
	err = klet_walk_runs(batch, dst, vma, count, false);
	mmap_read_unlock(dst->mm);
	if (!batch->next)
		return err;
	atomic64_add(batch->next, &dst->inst->mem_stats->maps);
	return batch->next;
}

s64 klet_do_vm_map_batch(struct klet_carrier *c, u64 id,
			 const struct klet_vm_page *entries, u64 count,
			 u32 prot)
{
	struct klet_pte_batch batch;
	struct klet_space *dst;
	pgprot_t pgprot;
	unsigned int i;
	s64 ret;

	if (klet_prot_to_pgprot(prot, &pgprot))
		return -KLET_INVALID;
	dst = klet_space_get(c->inst, id);
	if (!dst)
		return -KLET_INVALID;
	ret = klet_load_batch(&batch, dst, entries, count);
	if (ret)
		goto out;
	for (i = 0; i < count; i++) {
		unsigned long pfn = batch.entries[i].paddr >> PAGE_SHIFT;

		batch.entries[i].child = pte_mkspecial(pfn_pte(pfn, pgprot));
	}
	ret = klet_install_batch(&batch, dst, count);
out:
	klet_space_put(dst);
	return ret;
}

// Both exclusive cursors and the cloned frame references stay live until
// return. Never nest two mmap locks or PTLs. A short copy is terminal and
// conveys exactly the installed prefix, even if more parents lost write.
s64 klet_do_vm_copy_batch(struct klet_carrier *c, u64 id,
			  const struct klet_vm_page *entries, u64 count,
			  u64 parent)
{
	struct klet_pte_batch batch;
	struct klet_space *src, *dst;
	struct vm_area_struct *vma;
	s64 err = -KLET_INVALID;

	if (parent == id)
		return err;
	src = klet_space_get(c->inst, parent);
	if (!src)
		return err;
	dst = klet_space_get(c->inst, id);
	if (!dst)
		goto put_src;
	err = klet_load_batch(&batch, dst, entries, count);
	if (err)
		goto out;
	// klet_load_batch checked that the addresses are strictly increasing.
	err = -KLET_INVALID;
	if (batch.entries[0].va < src->start ||
	    batch.entries[count - 1].va >= src->end)
		goto out;
	vma = klet_space_lock_area(src);
	if (!vma)
		goto out;
	batch.next = 0;
	batch.protected = 0;
	if (vma->vm_start == src->start && vma->vm_end == src->end)
		err = klet_walk_runs(&batch, src, vma, count, true);
	mmap_read_unlock(src->mm);
	if (batch.protected) {
		atomic64_add(batch.protected, &c->inst->mem_stats->protects);
		atomic64_add(batch.protected, &c->inst->mem_stats->protected_);
	}
	if (!err)
		err = klet_install_batch(&batch, dst, count);
out:
	klet_space_put(dst);
put_src:
	klet_space_put(src);
	return err;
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
		flush_tlb_mm_range(sp->mm, 0, TLB_FLUSH_ALL, 0, false);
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
