// VM-free A/B model of virtio_console TX backpressure policies.
//
// Baseline models drivers/char/virtio_console.c:put_chars() with
// __send_to_port(..., nonblock=false): the writer queues one buffer under
// outvq_lock with local interrupts disabled and spins until the host
// returns it.
//
// Policy models the candidate: never wait in put_chars; TTY output returns
// -EAGAIN when the 32-slot ring is full and stays in HVC's 4 KiB outbuf;
// kernel-console output drops and counts bytes when the ring is full.
//
// Constants mirror the pinned guest source:
//   RING_SLOTS    32     cang libkrun console queue depth
//   TTY_OUTBUF    4096   hvc_alloc(..., PAGE_SIZE) in virtio_console.c
//   CONSOLE_CHUNK 16     N_OUTBUF in drivers/tty/hvc/hvc_console.c
//
// This is a deterministic state-machine check, not a throughput benchmark.

#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define RING_SLOTS 32
#define TTY_OUTBUF 4096
#define CONSOLE_CHUNK 16
#define INF_STALL UINT64_MAX

enum policy { POLICY_BASELINE, POLICY_BACKPRESSURE };
enum put_result { PUT_SENT, PUT_EAGAIN, PUT_BLOCKED_FOREVER };

struct env {
	enum policy policy;
	uint64_t tick;
	uint64_t stall_end; /* 0: never stalled, INF_STALL: never recovers */
	int ring_used;
	size_t ring_bytes[RING_SLOTS];
	size_t outbuf_pending;

	size_t delivered;
	size_t dropped;
	size_t current_queued;
	size_t offered_total;
	size_t written_total;
	size_t max_ring_used;
	size_t max_outbuf_pending;
	unsigned long backpressure_events;
	unsigned long blocked_calls;
	uint64_t blocked_ticks;
	bool blocked_forever;
};

static void host_service(struct env *e)
{
	if (e->stall_end == INF_STALL || e->tick < e->stall_end)
		return;
	for (int i = 0; i < e->ring_used; i++) {
		e->delivered += e->ring_bytes[i];
		e->current_queued -= e->ring_bytes[i];
	}
	e->ring_used = 0;
}

static enum put_result env_put(struct env *e, size_t bytes, bool console)
{
	host_service(e);

	/* Baseline: queue then wait under outvq_lock with IRQs off. */
	if (e->policy == POLICY_BASELINE) {
		if (e->ring_used >= RING_SLOTS) {
			/* Cannot happen in the baseline because each call waits. */
			e->backpressure_events++;
			if (console) {
				e->dropped += bytes;
				return PUT_SENT;
			}
			return PUT_EAGAIN;
		}
		e->ring_bytes[e->ring_used++] = bytes;
		e->current_queued += bytes;
		if (e->ring_used > (int)e->max_ring_used)
			e->max_ring_used = e->ring_used;

		if (e->stall_end == INF_STALL) {
			e->blocked_calls++;
			e->blocked_forever = true;
			return PUT_BLOCKED_FOREVER;
		}
		if (e->tick < e->stall_end) {
			e->blocked_calls++;
			e->blocked_ticks += e->stall_end - e->tick;
			e->tick = e->stall_end;
		}
		host_service(e);
		return PUT_SENT;
	}

	/* Policy: nonblocking; full ring is backpressure or a counted drop. */
	if (e->ring_used >= RING_SLOTS) {
		e->backpressure_events++;
		if (console) {
			e->dropped += bytes;
			return PUT_SENT; /* consumed by the console drop policy */
		}
		return PUT_EAGAIN; /* hvc_push keeps hp->outbuf for retry */
	}
	e->ring_bytes[e->ring_used++] = bytes;
	e->current_queued += bytes;
	if (e->ring_used > (int)e->max_ring_used)
		e->max_ring_used = e->ring_used;
	return PUT_SENT;
}

/* One hvc_write() call offering offered bytes to the TTY path. */
static size_t tty_write(struct env *e, size_t offered)
{
	size_t remaining = offered;
	size_t written = 0;

	e->offered_total += offered;
	while (remaining > 0 && !e->blocked_forever) {
		size_t space, copy, push;
		enum put_result r;

		e->tick++;
		host_service(e);

		space = TTY_OUTBUF - e->outbuf_pending;
		copy = remaining < space ? remaining : space;
		e->outbuf_pending += copy;
		remaining -= copy;
		written += copy;
		if (e->outbuf_pending > e->max_outbuf_pending)
			e->max_outbuf_pending = e->outbuf_pending;

		/* hvc_push() calls put_chars(hp->outbuf, hp->n_outbuf). */
		push = e->outbuf_pending;
		if (push == 0)
			break;
		r = env_put(e, push, false);
		if (r == PUT_BLOCKED_FOREVER)
			break;
		if (r == PUT_EAGAIN)
			break; /* hvc_push returns 0; hvc_write breaks */
		e->outbuf_pending = 0;
	}
	e->written_total += written;
	return written;
}

/* khvcd retry of hp->outbuf after the host has recovered. */
static void tty_retry_pending(struct env *e)
{
	while (e->outbuf_pending > 0 && !e->blocked_forever) {
		size_t push = e->outbuf_pending;
		enum put_result r;

		e->tick++;
		host_service(e);
		r = env_put(e, push, false);
		if (r == PUT_EAGAIN || r == PUT_BLOCKED_FOREVER)
			break;
		e->outbuf_pending = 0;
	}
}

/* One hvc_console_print() call; the console path is chunked by N_OUTBUF. */
static void console_write(struct env *e, size_t offered)
{
	size_t remaining = offered;

	e->offered_total += offered;
	while (remaining > 0 && !e->blocked_forever) {
		size_t chunk = remaining < CONSOLE_CHUNK ?
			       remaining : CONSOLE_CHUNK;
		enum put_result r;

		remaining -= chunk;
		e->tick++;
		host_service(e);
		r = env_put(e, chunk, true);
		if (r == PUT_BLOCKED_FOREVER)
			break;
		e->written_total += chunk;
	}
}

static void env_finish(struct env *e)
{
	if (!e->blocked_forever)
		host_service(e);
}

static void env_init(struct env *e, enum policy p, uint64_t stall_end)
{
	memset(e, 0, sizeof(*e));
	e->policy = p;
	e->stall_end = stall_end;
}

static void print_row(const char *scenario, const char *arm,
		      const struct env *e)
{
	printf("%s,%s,blocked_calls=%lu,blocked_ticks=%llu,"
	       "delivered=%zu,dropped=%zu,queued=%zu,outbuf=%zu,"
	       "max_ring=%zu,max_outbuf=%zu,backpressure=%lu,"
	       "written=%zu,blocked_forever=%s\n",
	       scenario, arm,
	       e->blocked_calls,
	       (unsigned long long)e->blocked_ticks,
	       e->delivered, e->dropped, e->current_queued,
	       e->outbuf_pending, e->max_ring_used, e->max_outbuf_pending,
	       e->backpressure_events, e->written_total,
	       e->blocked_forever ? "yes" : "no");
}

int main(void)
{
	printf("scenario,arm,blocked_calls,blocked_ticks,delivered,"
	       "dropped,queued,outbuf,max_ring,max_outbuf,backpressure,"
	       "written,blocked_forever\n");

	/* 1. Normal host service: both policies must preserve every byte. */
	{
		const size_t tty_bytes = 256 * 1024;
		const size_t console_bytes = 4096;
		struct env b, p;

		env_init(&b, POLICY_BASELINE, 0);
		env_init(&p, POLICY_BACKPRESSURE, 0);
		assert(tty_write(&b, tty_bytes) == tty_bytes);
		assert(tty_write(&p, tty_bytes) == tty_bytes);
		env_finish(&b);
		env_finish(&p);
		assert(b.delivered == tty_bytes && b.dropped == 0);
		assert(p.delivered == tty_bytes && p.dropped == 0);
		assert(b.blocked_calls == 0 && p.blocked_calls == 0);
		assert(p.max_ring_used <= 1);
		print_row("normal_tty", "baseline", &b);
		print_row("normal_tty", "policy", &p);

		env_init(&b, POLICY_BASELINE, 0);
		env_init(&p, POLICY_BACKPRESSURE, 0);
		console_write(&b, console_bytes);
		console_write(&p, console_bytes);
		env_finish(&b);
		env_finish(&p);
		assert(b.delivered == console_bytes && b.dropped == 0);
		assert(p.delivered == console_bytes && p.dropped == 0);
		assert(b.blocked_calls == 0 && p.blocked_calls == 0);
		print_row("normal_console", "baseline", &b);
		print_row("normal_console", "policy", &p);
	}

	/* 2. Host stalls forever: baseline wedges one vCPU; policy stays bounded. */
	{
		const size_t tty_bytes = 256 * 1024;
		const size_t console_bytes = 4096;
		struct env b, p;

		env_init(&b, POLICY_BASELINE, INF_STALL);
		env_init(&p, POLICY_BACKPRESSURE, INF_STALL);
		tty_write(&b, tty_bytes);
		assert(b.blocked_forever && b.blocked_calls == 1);
		assert(b.ring_used == 1 && b.delivered == 0);

		assert(tty_write(&p, tty_bytes) == 33 * TTY_OUTBUF);
		assert(!p.blocked_forever && p.blocked_calls == 0);
		assert(p.max_ring_used == RING_SLOTS);
		assert(p.current_queued == RING_SLOTS * TTY_OUTBUF);
		assert(p.outbuf_pending == TTY_OUTBUF);
		assert(p.dropped == 0 && p.delivered == 0);
		assert(p.backpressure_events == 1);
		print_row("stalled_tty", "baseline", &b);
		print_row("stalled_tty", "policy", &p);

		env_init(&b, POLICY_BASELINE, INF_STALL);
		env_init(&p, POLICY_BACKPRESSURE, INF_STALL);
		console_write(&b, console_bytes);
		assert(b.blocked_forever && b.blocked_calls == 1);
		assert(b.ring_used == 1 && b.dropped == 0);

		console_write(&p, console_bytes);
		assert(!p.blocked_forever && p.blocked_calls == 0);
		assert(p.max_ring_used == RING_SLOTS);
		assert(p.current_queued == RING_SLOTS * CONSOLE_CHUNK);
		assert(p.dropped == console_bytes - RING_SLOTS * CONSOLE_CHUNK);
		assert(p.current_queued + p.dropped == console_bytes);
		assert(p.backpressure_events ==
		       (console_bytes / CONSOLE_CHUNK) - RING_SLOTS);
		print_row("stalled_console", "baseline", &b);
		print_row("stalled_console", "policy", &p);
	}

	/* 3. Host stalls 40 ticks then recovers. */
	{
		const size_t tty_bytes = 256 * 1024;
		const size_t console_bytes = 4096;
		struct env b, p;
		size_t first, rest;

		env_init(&b, POLICY_BASELINE, 40);
		env_init(&p, POLICY_BACKPRESSURE, 40);

		/* Baseline blocks one vCPU for the stall, then delivers all. */
		assert(tty_write(&b, tty_bytes) == tty_bytes);
		env_finish(&b);
		assert(b.blocked_calls == 1 && b.blocked_ticks == 39);
		assert(b.delivered == tty_bytes && b.dropped == 0);

		/* Policy returns without blocking, retains 4 KiB, then catches up. */
		first = tty_write(&p, tty_bytes);
		assert(first == 33 * TTY_OUTBUF);
		assert(p.blocked_calls == 0 && !p.blocked_forever);
		assert(p.current_queued == RING_SLOTS * TTY_OUTBUF);
		assert(p.outbuf_pending == TTY_OUTBUF);
		assert(p.max_ring_used == RING_SLOTS);

		/* Recovery: host time passes, khvcd flushes outbuf, caller retries. */
		p.tick = 40;
		tty_retry_pending(&p);
		rest = tty_write(&p, tty_bytes - first);
		assert(rest == tty_bytes - first);
		env_finish(&p);
		assert(p.outbuf_pending == 0 && p.current_queued == 0);
		assert(p.delivered == tty_bytes && p.dropped == 0);
		assert(p.blocked_calls == 0);
		print_row("recover_tty", "baseline", &b);
		print_row("recover_tty", "policy", &p);

		/* Console: baseline blocks then delivers all; policy counts drops. */
		env_init(&b, POLICY_BASELINE, 40);
		env_init(&p, POLICY_BACKPRESSURE, 40);
		console_write(&b, console_bytes);
		env_finish(&b);
		assert(b.blocked_calls == 1 && b.blocked_ticks == 39);
		assert(b.delivered == console_bytes && b.dropped == 0);

		console_write(&p, console_bytes);
		env_finish(&p);
		assert(p.blocked_calls == 0 && !p.blocked_forever);
		/* Ticks 1..39: 32 queued, 7 dropped; tick 40 recovers. */
		assert(p.dropped == 7 * CONSOLE_CHUNK);
		assert(p.delivered == console_bytes - p.dropped);
		assert(p.current_queued == 0);
		print_row("recover_console", "baseline", &b);
		print_row("recover_console", "policy", &p);
	}

	/* 4. Policy invariants: memory and queue accounting stay bounded. */
	{
		struct env p;
		env_init(&p, POLICY_BACKPRESSURE, INF_STALL);
		(void)tty_write(&p, 1 << 20);
		assert(p.max_ring_used == RING_SLOTS);
		assert(p.max_outbuf_pending == TTY_OUTBUF);
		assert(p.current_queued + p.outbuf_pending <=
		       RING_SLOTS * TTY_OUTBUF + TTY_OUTBUF);
		print_row("bounded_memory", "policy", &p);
	}

	printf("PASS: offline state-machine A/B\n");
	return 0;
}
