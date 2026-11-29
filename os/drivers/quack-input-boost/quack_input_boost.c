// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

/*
 * QuackOS minimal out-of-tree touchscreen & wake-key cpufreq input-boost driver.
 *
 * Watches touchscreens (EV_ABS ABS_MT_POSITION_X / ABS_X) and hardware wake
 * keys (KEY_POWER, KEY_VOLUMEUP, KEY_VOLUMEDOWN) via an input_handler. On
 * activity, schedules high-priority work (rate-limited at 20 ms) to raise each
 * online cpufreq policy's FREQ_QOS_MIN floor to cpuinfo.max_freq (or
 * max_freq_khz) for boost_ms milliseconds.
 */

#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/atomic.h>
#include <linux/cpufreq.h>
#include <linux/cpumask.h>
#include <linux/init.h>
#include <linux/input.h>
#include <linux/jiffies.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/percpu.h>
#include <linux/pm_qos.h>
#include <linux/slab.h>
#include <linux/workqueue.h>

#define QUACK_BOOST_MIN_MS        20U
#define QUACK_BOOST_MAX_MS        5000U
#define QUACK_BOOST_RATE_LIMIT_MS 20U

static unsigned int boost_ms = 250;
module_param(boost_ms, uint, 0644);
MODULE_PARM_DESC(boost_ms, "Boost duration in milliseconds (clamped 20..5000, default 250)");

static bool enabled = true;
module_param(enabled, bool, 0644);
MODULE_PARM_DESC(enabled, "Enable input-driven cpufreq floor boosting (default true)");

static unsigned int max_freq_khz;
module_param(max_freq_khz, uint, 0644);
MODULE_PARM_DESC(max_freq_khz, "Target boost floor in kHz (0 = policy cpuinfo.max_freq)");

struct quack_boost_slot {
	struct freq_qos_request req;
	bool registered;
};

static DEFINE_PER_CPU(struct quack_boost_slot, boost_slots);
static DEFINE_MUTEX(boost_mutex);
static cpumask_t visited_policies;

static atomic_long_t last_boost_jiffies;
static bool tearing_down;

static void quack_boost_work_fn(struct work_struct *work);
static void quack_unboost_work_fn(struct work_struct *work);

static DECLARE_WORK(boost_work, quack_boost_work_fn);
static DECLARE_DELAYED_WORK(unboost_work, quack_unboost_work_fn);

static void quack_boost_work_fn(struct work_struct *work)
{
	unsigned int cpu;
	unsigned int dur_ms;
	unsigned int cap_khz;

	if (!READ_ONCE(enabled) || READ_ONCE(tearing_down))
		return;

	dur_ms = clamp_t(unsigned int, READ_ONCE(boost_ms),
			 QUACK_BOOST_MIN_MS, QUACK_BOOST_MAX_MS);
	cap_khz = READ_ONCE(max_freq_khz);

	mutex_lock(&boost_mutex);
	cpumask_clear(&visited_policies);

	for_each_online_cpu(cpu) {
		struct cpufreq_policy *policy;
		struct quack_boost_slot *slot;
		s32 target_khz;
		int ret;

		policy = cpufreq_cpu_get(cpu);
		if (!policy)
			continue;

		if (cpumask_test_cpu(policy->cpu, &visited_policies)) {
			cpufreq_cpu_put(policy);
			continue;
		}
		cpumask_set_cpu(policy->cpu, &visited_policies);

		slot = per_cpu_ptr(&boost_slots, policy->cpu);
		if (!slot->registered) {
			ret = freq_qos_add_request(&policy->constraints, &slot->req,
						   FREQ_QOS_MIN,
						   FREQ_QOS_MIN_DEFAULT_VALUE);
			if (ret < 0) {
				pr_warn_once("freq_qos_add_request(cpu%u) failed: %d\n",
					     policy->cpu, ret);
				cpufreq_cpu_put(policy);
				continue;
			}
			slot->registered = true;
		}

		target_khz = cap_khz ? min_t(u32, cap_khz, policy->cpuinfo.max_freq)
				     : policy->cpuinfo.max_freq;
		ret = freq_qos_update_request(&slot->req, target_khz);
		if (ret < 0)
			pr_debug("freq_qos_update_request(cpu%u, %d) failed: %d\n",
				 policy->cpu, target_khz, ret);

		cpufreq_cpu_put(policy);
	}

	mutex_unlock(&boost_mutex);

	if (!READ_ONCE(tearing_down))
		mod_delayed_work(system_highpri_wq, &unboost_work,
				 msecs_to_jiffies(dur_ms));
}

static void quack_unboost_work_fn(struct work_struct *work)
{
	unsigned int cpu;

	mutex_lock(&boost_mutex);
	for_each_possible_cpu(cpu) {
		struct quack_boost_slot *slot = per_cpu_ptr(&boost_slots, cpu);

		if (!slot->registered)
			continue;
		freq_qos_update_request(&slot->req, FREQ_QOS_MIN_DEFAULT_VALUE);
	}
	mutex_unlock(&boost_mutex);
}

static void quack_boost_event(struct input_handle *handle,
			      unsigned int type, unsigned int code, int value)
{
	unsigned long now;
	unsigned long prev;
	unsigned long window;

	if (!READ_ONCE(enabled) || READ_ONCE(tearing_down))
		return;

	if (type == EV_SYN)
		return;

	if (type == EV_KEY && value == 0)
		return;

	now = jiffies;
	prev = atomic_long_read(&last_boost_jiffies);
	window = msecs_to_jiffies(QUACK_BOOST_RATE_LIMIT_MS);

	if (time_after(now, prev + window)) {
		if (atomic_long_try_cmpxchg(&last_boost_jiffies, &prev, now))
			queue_work(system_highpri_wq, &boost_work);
	}
}

static int quack_boost_connect(struct input_handler *handler,
			       struct input_dev *dev,
			       const struct input_device_id *id)
{
	struct input_handle *handle;
	int err;

	handle = kzalloc(sizeof(*handle), GFP_KERNEL);
	if (!handle)
		return -ENOMEM;

	handle->dev = dev;
	handle->handler = handler;
	handle->name = "quack-input-boost";

	err = input_register_handle(handle);
	if (err)
		goto err_free;

	err = input_open_device(handle);
	if (err)
		goto err_unreg;

	pr_info("attached input device: %s\n", dev_name(&dev->dev));
	return 0;

err_unreg:
	input_unregister_handle(handle);
err_free:
	kfree(handle);
	return err;
}

static void quack_boost_disconnect(struct input_handle *handle)
{
	input_close_device(handle);
	input_unregister_handle(handle);
	kfree(handle);
}

static const struct input_device_id quack_boost_ids[] = {
	{
		.flags = INPUT_DEVICE_ID_MATCH_EVBIT | INPUT_DEVICE_ID_MATCH_ABSBIT,
		.evbit = { BIT_MASK(EV_ABS) },
		.absbit = { [BIT_WORD(ABS_MT_POSITION_X)] = BIT_MASK(ABS_MT_POSITION_X) },
	},
	{
		.flags = INPUT_DEVICE_ID_MATCH_EVBIT | INPUT_DEVICE_ID_MATCH_ABSBIT,
		.evbit = { BIT_MASK(EV_ABS) },
		.absbit = { [BIT_WORD(ABS_X)] = BIT_MASK(ABS_X) },
	},
	{
		.flags = INPUT_DEVICE_ID_MATCH_EVBIT | INPUT_DEVICE_ID_MATCH_KEYBIT,
		.evbit = { BIT_MASK(EV_KEY) },
		.keybit = { [BIT_WORD(KEY_POWER)] = BIT_MASK(KEY_POWER) },
	},
	{
		.flags = INPUT_DEVICE_ID_MATCH_EVBIT | INPUT_DEVICE_ID_MATCH_KEYBIT,
		.evbit = { BIT_MASK(EV_KEY) },
		.keybit = { [BIT_WORD(KEY_VOLUMEUP)] = BIT_MASK(KEY_VOLUMEUP) },
	},
	{
		.flags = INPUT_DEVICE_ID_MATCH_EVBIT | INPUT_DEVICE_ID_MATCH_KEYBIT,
		.evbit = { BIT_MASK(EV_KEY) },
		.keybit = { [BIT_WORD(KEY_VOLUMEDOWN)] = BIT_MASK(KEY_VOLUMEDOWN) },
	},
	{ },
};
MODULE_DEVICE_TABLE(input, quack_boost_ids);

static struct input_handler quack_boost_handler = {
	.event = quack_boost_event,
	.connect = quack_boost_connect,
	.disconnect = quack_boost_disconnect,
	.name = "quack_input_boost",
	.id_table = quack_boost_ids,
};

static int __init quack_boost_init(void)
{
	int err;

	WRITE_ONCE(tearing_down, false);
	atomic_long_set(&last_boost_jiffies,
			jiffies - msecs_to_jiffies(QUACK_BOOST_RATE_LIMIT_MS + 10));

	err = input_register_handler(&quack_boost_handler);
	if (err) {
		pr_err("input_register_handler failed: %d\n", err);
		return err;
	}

	pr_info("loaded (boost_ms=%u, max_freq_khz=%u, enabled=%d)\n",
		clamp_t(unsigned int, boost_ms, QUACK_BOOST_MIN_MS, QUACK_BOOST_MAX_MS),
		max_freq_khz, enabled);
	return 0;
}

static void __exit quack_boost_exit(void)
{
	unsigned int cpu;

	WRITE_ONCE(tearing_down, true);
	input_unregister_handler(&quack_boost_handler);
	cancel_work_sync(&boost_work);
	cancel_delayed_work_sync(&unboost_work);

	mutex_lock(&boost_mutex);
	for_each_possible_cpu(cpu) {
		struct quack_boost_slot *slot = per_cpu_ptr(&boost_slots, cpu);

		if (!slot->registered)
			continue;
		freq_qos_update_request(&slot->req, FREQ_QOS_MIN_DEFAULT_VALUE);
		freq_qos_remove_request(&slot->req);
		slot->registered = false;
	}
	mutex_unlock(&boost_mutex);

	pr_info("unloaded\n");
}

module_init(quack_boost_init);
module_exit(quack_boost_exit);

MODULE_LICENSE("GPL");
MODULE_AUTHOR("Andrea Mattera");
MODULE_DESCRIPTION("QuackOS minimal touchscreen and wake-key cpufreq input boost");
