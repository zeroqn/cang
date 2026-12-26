// VM-free state-machine model of the virtio_console guest->host control TX
// bounded wait added by 0024-virtio-console-bound-control-tx-spin.patch.
//
// It models the single shared portdev->cpkt buffer protected by c_ovq_lock:
//   - one cpkt may be queued; after a timeout it stays "in flight" until a
//     later send reclaims its used buffer;
//   - a send while a previous cpkt is still in flight drops the new event
//     without overwriting cpkt;
//   - the spin loop is bounded by CONSOLE_CONTROL_TX_TIMEOUT_MS (modeled as
//     TIMEOUT_SPINS ticks), unlike the original unbounded cpu_relax() loop.
//
// This is a deterministic state-machine check, not a live guest test.

#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

#define TIMEOUT_SPINS 50

struct dev {
	bool broken;
	bool add_fail;
	bool queued;
	bool used;
	bool in_flight;
	unsigned long tick;
	unsigned long host_returns_at; /* ULONG_MAX: never */
	unsigned long spins_this_call;
	unsigned long max_spins;
	unsigned int delivered;
	unsigned int dropped;
	unsigned int timeouts;
	unsigned int reclaimed;
	unsigned int overwritten_in_flight;
	unsigned int cpkt_generation;
};

static bool get_buf(struct dev *d)
{
	if (d->used) {
		d->used = false;
		return true;
	}
	return false;
}

static void host_progress(struct dev *d)
{
	if (d->queued && d->tick >= d->host_returns_at) {
		d->queued = false;
		d->used = true;
	}
}

static void send_control_msg(struct dev *d, unsigned int event)
{
	d->spins_this_call = 0;
	host_progress(d);

	if (d->in_flight) {
		if (!d->broken && !get_buf(d)) {
			/* Previous cpkt has not returned; drop this event. */
			d->dropped++;
			return;
		}
		d->in_flight = false;
		d->reclaimed++;
	}

	if (d->queued || d->used)
		d->overwritten_in_flight++;

	d->cpkt_generation = event;

	if (d->broken || d->add_fail)
		return;

	d->queued = true;
	unsigned long deadline = d->tick + TIMEOUT_SPINS;
	for (;;) {
		host_progress(d);
		if (get_buf(d)) {
			d->delivered++;
			return;
		}
		if (d->broken)
			return;
		if (d->tick > deadline) {
			d->in_flight = true;
			d->timeouts++;
			return;
		}
		d->tick++;
		d->spins_this_call++;
		if (d->spins_this_call > d->max_spins)
			d->max_spins = d->spins_this_call;
	}
}

static struct dev fresh(unsigned long returns_at)
{
	struct dev d = {
		.host_returns_at = returns_at,
	};
	return d;
}

int main(void)
{
	/* Normal: host returns within the bound; every event is delivered. */
	struct dev d = fresh(3);
	unsigned long base = d.tick;
	for (unsigned int i = 1; i <= 8; i++)
		send_control_msg(&d, i);
	assert(d.delivered == 8 && d.dropped == 0 && d.timeouts == 0);
	assert(d.reclaimed == 0 && !d.in_flight && d.overwritten_in_flight == 0);
	assert(d.max_spins <= TIMEOUT_SPINS);
	printf("normal delivered=%u max_spins=%lu\n", d.delivered, d.max_spins);
	(void)base;

	/* Permanent stall: first send times out, later sends drop without
	 * overwriting cpkt and without spinning. */
	d = fresh(UINT64_MAX);
	send_control_msg(&d, 1);
	assert(d.in_flight && d.timeouts == 1 && d.delivered == 0);
	unsigned long first_spins = d.spins_this_call;
	assert(first_spins <= TIMEOUT_SPINS + 1);
	for (unsigned int i = 2; i <= 8; i++)
		send_control_msg(&d, i);
	assert(d.in_flight && d.timeouts == 1);
	assert(d.dropped == 7 && d.delivered == 0);
	assert(d.overwritten_in_flight == 0);
	assert(d.spins_this_call == 0);
	printf("stall spins=%lu dropped=%u overwritten=%u\n", first_spins,
	       d.dropped, d.overwritten_in_flight);

	/* Stall then recover: a later send reclaims the in-flight cpkt and
	 * delivers; the send during the stall was dropped. */
	d = fresh(UINT64_MAX);
	send_control_msg(&d, 1);
	assert(d.in_flight);
	send_control_msg(&d, 2);
	assert(d.dropped == 1 && d.in_flight);
	d.host_returns_at = d.tick;
	d.queued = true; /* the host later returns the timed-out cpkt */
	send_control_msg(&d, 3);
	assert(!d.in_flight && d.reclaimed == 1);
	assert(d.delivered == 1 && d.dropped == 1);
	assert(d.overwritten_in_flight == 0);
	printf("recover delivered=%u reclaimed=%u dropped=%u\n", d.delivered,
	       d.reclaimed, d.dropped);

	/* Broken queue: no unbounded spin and no in-flight leak. */
	d = fresh(UINT64_MAX);
	send_control_msg(&d, 1);
	d.broken = true;
	send_control_msg(&d, 2);
	assert(!d.in_flight);
	assert(d.delivered == 0 && d.dropped == 0);
	printf("broken in_flight=%d spins=%lu\n", d.in_flight,
	       d.spins_this_call);

	/* add_outbuf failure: no in-flight state, no spin. */
	d = fresh(0);
	d.add_fail = true;
	send_control_msg(&d, 1);
	assert(!d.in_flight && d.timeouts == 0 && d.spins_this_call == 0);
	printf("add_fail in_flight=%d\n", d.in_flight);

	puts("PASS");
	return 0;
}
