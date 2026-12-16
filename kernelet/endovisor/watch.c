// SPDX-License-Identifier: GPL-2.0
// The watch timer delivers virtual interrupts and notices fatal signals
// even when guest code makes no host calls. On Linux with none or voluntary
// preemption it also supplies a host scheduling point on interrupt return.
// A preempt notifier arms the timer on the destination CPU after migration.
//
// A remote kick requests an immediate firing because the IPI callback lacks
// the interrupted registers. Preserve the periodic deadline so a kick neither
// advances the guest clock nor delays the next tick.

#include <linux/hrtimer.h>
#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/percpu.h>
#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/smp.h>

#include <asm/irq_regs.h>
#include <asm/ptrace.h>

#include "kernelet.h"

static DEFINE_PER_CPU(struct hrtimer, klet_watch_timer);
static bool klet_watch_ready;

/*
 * Set by klet_watch_fire_now() and cleared by the callback: the next firing on
 * this processor was requested, and `klet_watch_period_end` is the expiry of
 * the period that the request cut short.
 */
static DEFINE_PER_CPU(bool, klet_watch_requested);
static DEFINE_PER_CPU(ktime_t, klet_watch_period_end);

/*
 * Points the interrupted instruction pointer at the image's virtual-interrupt
 * stub, if the kernelet can take an interrupt right now. Returns true if it did.
 *
 * `irq_off` is set here rather than by the stub, so that a second redirect cannot
 * happen before the stub has taken the interrupted instruction pointer onto the
 * task's stack. That is exactly what hardware does to IF, and the stub clears it at
 * the end, as `iret` would.
 */
static bool klet_virq_redirect(struct klet_carrier *c, struct pt_regs *regs)
{
	u64 limit;

	/*
	 * The upcall is pushed onto whichever kernelet stack the current OSTD task
	 * is on, which vOSTD publishes. Leave Linux its own reserve on that stack —
	 * a hard interrupt can land there too — plus room for the upcall itself.
	 */
	limit = READ_ONCE(c->vrec.stack_limit);
	if (!limit || regs->sp < limit ||
	    regs->sp - limit < KLET_UPCALL_HEADROOM)
		return false;

	WRITE_ONCE(c->vrec.virq_ip, regs->ip);
	/* Order: mask first, then divert, so the stub always sees it masked. */
	WRITE_ONCE(c->vrec.irq_off, 1);
	regs->ip = (unsigned long)c->inst->entry->virq_entry;
	atomic_inc(&c->inst->n.virqs);
	return true;
}

// Return true if a pending fatal signal caused us to mark the carrier
// for eviction and account for its termination in guest code.
static bool klet_evict_on_fatal_signal(struct klet_carrier *c)
{
	if (!fatal_signal_pending(current))
		return false;
	c->evicted = true;
	c->doomed = true;
	c->killed_in = "kernelet code";
	atomic_inc(&c->inst->n.kills_in_kernelet);
	return true;
}

// The stub runs on the interrupted guest stack until it obtains this pointer.
void *klet_yield_linux_sp(void)
{
	return klet_current_carrier()->linux_sp;
}

// Run on the parked Linux stack after hard IRQ exit. This is a host
// scheduling point, so keep guest execution accounting active across it.
// No guest service or upcall can overwrite yield_ip while we are in host text.
unsigned long klet_yield_body(void)
{
	struct klet_carrier *c = klet_current_carrier();

	if (cond_resched())
		atomic_inc(&c->inst->n.stub_rescheds);

	// A stop or fatal signal may have arrived while the carrier was off CPU.
	if (READ_ONCE(c->inst->dying) || READ_ONCE(c->inst->stopped) ||
	    klet_evict_on_fatal_signal(c))
		return 0;
	return READ_ONCE(c->yield_ip);
}

static enum hrtimer_restart klet_watch_fn(struct hrtimer *timer)
{
	struct pt_regs *regs = get_irq_regs();
	struct klet_inst *inst;
	struct klet_carrier *c;
	bool tick = true, requested;

	/*
	 * A requested firing is a tick as well only if the period it cut short
	 * has run out in the meantime.
	 */
	requested = this_cpu_read(klet_watch_requested);
	if (requested) {
		this_cpu_write(klet_watch_requested, false);
		if (ktime_before(hrtimer_cb_get_time(timer),
				 this_cpu_read(klet_watch_period_end)))
			tick = false;
	}

	/*
	 * The timer lives exactly as long as this processor is running a carrier of
	 * a live sandbox, whichever sandbox that is. Nothing else has to be tracked.
	 */
	if (!current->carrier_hooks) {
		return HRTIMER_NORESTART;
	}
	c = klet_current_carrier();
	inst = c->inst;
	if (c->state == KLET_DEAD || inst->dying || inst->stopped) {
		return HRTIMER_NORESTART;
	}

	if (requested)
		atomic_inc(&inst->n.watch_fires);
	/*
	 * 0. A fatal signal to a carrier that is running kernelet code. Linux acts
	 * on it only on the way to user mode, and kernelet code that calls no
	 * service never goes there: evict the carrier, as the sweep does, which
	 * sends it back to its Linux stack to die, and its death ends the sandbox
	 * (klet_carrier_lifeline_closed). Whatever the kernelet held, guards
	 * included, is abandoned with it, as on any eviction. A carrier asleep or
	 * in a service is left to klet_svc_body, one in user mode to Linux.
	 */
	if (regs && !user_mode(regs) && klet_in_image_text(inst, regs->ip) &&
	    klet_in_kernelet(c) && klet_evict_on_fatal_signal(c)) {
		regs->ip = (unsigned long)klet_exit_stub;
		return HRTIMER_NORESTART;
	}

	/* 1. The tick: this sandbox's timer interrupt. */
	if (tick) {
		atomic_inc(&inst->n.ticks);
		/* The bit wakes the guest; the counters retain coalesced samples. */
		if (regs && user_mode(regs) && READ_ONCE(c->user_live))
			atomic64_inc(&c->vrec.user_ticks);
		else
			atomic64_inc(&c->vrec.kernel_ticks);
		klet_virq_raise(c, KLET_VIRQ_TICK);
	}

	if (!regs)
		goto again;

	// A guest preemption guard only prevents a guest task switch.
	// Only the virtual interrupt mask blocks delivery to a ready stack.
	if (user_mode(regs) || !klet_in_image_text(inst, regs->ip) ||
	    !klet_in_kernelet(c)) {
		if (!tick)
			atomic_inc(&inst->n.fires_elsewhere);
		goto again;
	}

	if (klet_irq_off(c)) {
		if (!tick)
			atomic_inc(&inst->n.fires_masked);
	} else {
		bool redirected = klet_virq_redirect(c, regs);

		if (redirected && !tick)
			atomic_inc(&inst->n.fires_redirected);
	}

	// Under none and voluntary, returning to kernel code skips the
	// scheduler. Insert a host scheduling point even if guest IRQs are
	// masked. Save the selected continuation so an upcall still runs
	// when Linux resumes the carrier.
	if (need_resched() && !preempt_model_preemptible()) {
		WRITE_ONCE(c->yield_ip, regs->ip);
		regs->ip = (unsigned long)klet_yield_stub;
	}

again:
	if (!tick) {
		/* Back to the period the request cut short. */
		hrtimer_set_expires(timer,
				    this_cpu_read(klet_watch_period_end));
		return HRTIMER_RESTART;
	}
	hrtimer_forward_now(timer, ns_to_ktime(KLET_WATCH_INTERVAL_NS));
	return HRTIMER_RESTART;
}

/*
 * Makes this processor's watch timer expire now, for a kick. Called in hard
 * interrupt context on this processor (the kick's IPI handler), where
 * hrtimer_start() of an active timer is legal: the timer is pinned here, and
 * its callback cannot be running, because it too runs in hard interrupt
 * context on this processor. A request already outstanding is enough.
 */
void klet_watch_fire_now(void)
{
	struct hrtimer *timer = this_cpu_ptr(&klet_watch_timer);
	ktime_t end;

	if (!klet_watch_ready || this_cpu_read(klet_watch_requested))
		return;

	if (hrtimer_active(timer))
		end = hrtimer_get_expires(timer);
	else
		end = ktime_add_ns(ktime_get(), KLET_WATCH_INTERVAL_NS);
	this_cpu_write(klet_watch_period_end, end);
	this_cpu_write(klet_watch_requested, true);
	hrtimer_start(timer, 0, HRTIMER_MODE_REL_PINNED_HARD);
}

/*
 * Arms this processor's watch timer if it is not already running. Called when a
 * carrier starts and from its preempt notifier's sched_in, which together cover
 * every way a carrier can come to be on a processor: a wake-up, a migration, and
 * resuming after Linux preempted it inside kernelet code.
 */
void klet_watch_arm(void)
{
	struct hrtimer *timer;

	if (!klet_watch_ready)
		return;

	timer = get_cpu_ptr(&klet_watch_timer);
	if (!hrtimer_active(timer)) {
		hrtimer_start(timer, ns_to_ktime(KLET_WATCH_INTERVAL_NS),
			      HRTIMER_MODE_REL_PINNED_HARD);
	}
	put_cpu_ptr(&klet_watch_timer);
}

void klet_watch_init(void)
{
	int cpu;

	for_each_possible_cpu(cpu)
	{
		struct hrtimer *timer = per_cpu_ptr(&klet_watch_timer, cpu);

		hrtimer_setup(timer, klet_watch_fn, CLOCK_MONOTONIC,
			      HRTIMER_MODE_REL_HARD);
	}
	klet_watch_ready = true;
}

/*
 * hrtimer_cancel() waits for a running callback, so after this no callback is
 * running or will start, which is what makes it safe for the module's text to go
 * away next.
 */
void klet_watch_exit(void)
{
	int cpu;

	klet_watch_ready = false;
	for_each_possible_cpu(cpu)
		hrtimer_cancel(per_cpu_ptr(&klet_watch_timer, cpu));
}
