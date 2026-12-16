// SPDX-License-Identifier: GPL-2.0
/*
 * Where the endovisor and Linux's scheduler meet.
 *
 * 1. A preempt notifier arms the watch timer on the CPU where a carrier
 *    resumes and accounts for time spent off CPU in guest kernel code.
 *
 * 2. **vcpu_on_spin.** A spin lock that has spun a thousand times may be waiting
 *    for a vCPU Linux has descheduled. yield_to() a sibling vCPU carrier that is
 *    runnable but not running, which is what a paravirtualised guest's
 *    `kvm_vcpu_on_spin` does for the same reason.
 *
 * 3. **The reschedule IPI.** A kick to a vCPU whose carrier is running right now
 *    on another processor does not want to wait for that processor's next watch
 *    tick, so it is an inter-processor interrupt whose handler makes that
 *    processor's watch timer fire at once, and the timer's callback redirects
 *    the interrupted kernelet code into the upcall stub.
 */

#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/smp.h>
#include <linux/jiffies.h>
#include <linux/ktime.h>

#include <asm/ptrace.h>

#include "kernelet.h"

/*
 * "Is this task on a processor right now?"
 *
 * task_curr() is not exported, so this reads the field it is built on.
 * task_struct::on_cpu exists under CONFIG_SMP and is set by the scheduler around
 * a context switch; a stale read only means the endovisor makes a slightly worse
 * choice, never an incorrect one.
 */
static inline bool klet_task_on_cpu(struct task_struct *t)
{
#ifdef CONFIG_SMP
	return READ_ONCE(t->on_cpu) != 0;
#else
	return t == current;
#endif
}

// Linux can resume a carrier on any CPU without going through the endovisor.
// Rearm the timer there and account for time spent off CPU in guest code.
static void klet_sched_in(struct preempt_notifier *pn, int cpu)
{
	struct klet_carrier *c =
		container_of(pn, struct klet_carrier, pnotifier);

	(void)cpu;

	if (c->off_cpu_ns) {
		u64 now = ktime_get_mono_fast_ns();

		if (now > c->off_cpu_ns) {
			u64 stolen = now - c->off_cpu_ns;

			c->vrec.stolen_ns += stolen;
			atomic_add((int)(stolen / NSEC_PER_MSEC),
				   &c->inst->n.stolen_ms);
		}
		c->off_cpu_ns = 0;
	}

	klet_watch_arm();
}

static void klet_sched_out(struct preempt_notifier *pn,
			   struct task_struct *next)
{
	struct klet_carrier *c =
		container_of(pn, struct klet_carrier, pnotifier);

	(void)next;

	/* Only time spent off a processor *while running kernelet code* is stolen. */
	if (klet_in_kernelet(c))
		c->off_cpu_ns = ktime_get_mono_fast_ns();
	else
		c->off_cpu_ns = 0;
}

static struct preempt_ops klet_preempt_ops = {
	.sched_in = klet_sched_in,
	.sched_out = klet_sched_out,
};

void klet_sched_init(void)
{
	preempt_notifier_inc();
}

void klet_sched_exit(void)
{
	preempt_notifier_dec();
}

void klet_sched_attach(struct klet_carrier *c)
{
	if (c->pnotifier_on)
		return;
	preempt_notifier_init(&c->pnotifier, &klet_preempt_ops);
	// Cover the first CPU here. The notifier covers every later switch-in.
	preempt_disable();
	preempt_notifier_register(&c->pnotifier);
	c->pnotifier_on = true;
	klet_watch_arm();
	preempt_enable();
}

void klet_sched_detach(struct klet_carrier *c)
{
	if (!c->pnotifier_on)
		return;
	c->pnotifier_on = false;
	preempt_notifier_unregister(&c->pnotifier);
}

/* ------------------------------------------------------------------ */
/* vcpu_on_spin                                                       */
/* ------------------------------------------------------------------ */

/*
 * The kernelet has been spinning on a lock. If a sibling vCPU's carrier is
 * runnable but not running, the lock's holder is probably it, so give it the
 * processor.
 */
void klet_do_on_spin(struct klet_carrier *c)
{
	struct klet_inst *inst = c->inst;
	unsigned int i;

	/*
	 * At most once per tick per vCPU. A spin lock that is merely contended calls
	 * this often, and handing the processor away every time would turn a fast
	 * lock into a slow one.
	 */
	if (c->last_on_spin == jiffies)
		return;
	c->last_on_spin = jiffies;

	atomic_inc(&inst->n.on_spins);

	for (i = 0; i < inst->nr_vcpus; i++) {
		struct klet_carrier *o;
		struct task_struct *t;

		spin_lock(&inst->lock);
		o = inst->vcpus[i];
		if (o && o != c)
			klet_carrier_get(o);
		else
			o = NULL;
		spin_unlock(&inst->lock);
		if (!o)
			continue;

		t = o->task;
		if (t && task_is_running(t) && !klet_task_on_cpu(t)) {
			// Linux may decline the hint, for example for a throttled group.
			int r = yield_to(t, false);

			if (r > 0) {
				atomic_inc(&inst->n.yield_tos);
				klet_carrier_put(o);
				return;
			}
			klet_carrier_put(o);
			break;
		}
		klet_carrier_put(o);
	}
}

/* ------------------------------------------------------------------ */
/* The reschedule IPI                                                 */
/* ------------------------------------------------------------------ */

/*
 * Runs in hard interrupt context on the processor the target carrier is on.
 * The handler of this vector is not given the interrupted registers
 * (get_irq_regs() is NULL here: smp_call_function_single()'s vector never
 * calls set_irq_regs()), so it cannot redirect the interrupted kernelet code
 * itself. It makes the processor's watch timer fire at once instead, and the
 * timer's callback, which is given the registers, delivers the KICK the caller
 * has already raised: into the upcall stub if the kernelet can take it, and
 * otherwise when it unmasks interrupts, as for any pending interrupt.
 */
static void klet_kick_ipi(void *arg)
{
	struct klet_carrier *c = arg;

	if (!current->carrier_hooks || current->carrier_hooks != &c->hooks)
		return;
	atomic_inc(&c->inst->n.kick_ipis);
	klet_watch_fire_now();
}

void klet_kick_remote(struct klet_carrier *c)
{
	struct task_struct *t = c->task;
	int cpu;

	if (!t)
		return;
	if (READ_ONCE(c->state) != KLET_RUNNING || READ_ONCE(c->depth) != 0)
		return;
	if (!klet_task_on_cpu(t))
		return;

	/*
	 * A service runs preemptible, so the processor this one is on may change
	 * under the test; raw_smp_processor_id() says so, and a stale answer is
	 * harmless either way. If the caller has moved onto the target's
	 * processor, smp_call_function_single() runs the handler right here, and
	 * it finds the caller, not the target, in `current` and does nothing;
	 * if it has moved off it, the target may go one tick without a kick, as
	 * when it moves itself. The KICK bit is set already, and the next watch
	 * tick or IRQ unmask delivers it.
	 */
	cpu = task_cpu(t);
	if (cpu == raw_smp_processor_id())
		return;

	/*
	 * Fire and forget: if the carrier moved or stopped running kernelet code
	 * in the meantime, the handler simply finds nothing to do.
	 */
	smp_call_function_single(cpu, klet_kick_ipi, c, 0);
}
