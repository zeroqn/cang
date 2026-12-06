---
label: wayfinder:note
ticket: 08-input-lane-latency-for-a-raw-mode-reader
---

# The keystroke latency figures were measuring my harness, not cang: a host-only control reproduces 0.9-1.7 s

The control this map asked for, run VM-free: the **same payload loop, the same perl tap,
the same typist, a real pty via `script`** - and no cang, no guest, no virtio-console
port. Scripts: `stamp.sh` + `stamp_control.sh` (in the session scratch), output kept.

## Result

| measurement | chain | p50 |
|---|---|---|
| arm, 1 painter (notes 13-16) | typist -> cang -> guest -> cang -> tap | **1284-1435 ms** |
| host control, 1 painter | typist -> bash payload -> pty -> script -> tap | **845-910 ms** |
| host control with the payload stamping its own read time | send->read leg | not resolvable (join defect) |
| the same, output leg | payload's write -> tap | **1656 ms** |

**The output leg alone costs 1.66 s on the host, with nothing from cang in the path.**
Raw mode changes it by nothing (845 ms vs 910 ms).

So the ~1.4 s "sparse-output latency" this map has been chasing since
[note 13](13-concurrent-tui-latency.md) is **dominated by the harness**: the payload
writing a marker into a pty that another process is painting, and `script`+perl carrying
it to the tap. Nothing in those numbers is cang's cost, and the split in
[note 16](16-downstream-of-the-relay.md) - "4 ms host side, 1431 ms downstream" - put the
boundary in the right place only by accident: everything downstream of the relay in that
arm was *my payload plus my tap*.

## Why the earlier fast numbers were fast

The storm and TUI arms measured p50 **7-10 ms** for a keystroke. Those probes were answered
by the **line discipline's echo** - the kernel wrote the byte back, and my payload never
touched it. Every measurement where the *payload* writes the marker (the lock-step id,
the `K<letter>` marker, `@id#ms`) carries this harness cost. That is one coherent
explanation for the whole 30x spread this map recorded, and it is mine, not the path's.

## What survives, and what does not

**Survives** (none of it depends on the tap):
- the freeze is not reproducible: 46 boots, three workloads, scheduler on and off, host
  contention arm included;
- bpfland is live (`switch_all=1`, `r:4/26`), not implicated, and its knobs are no-ops
  because the guest's topology is degenerate (one NUMA node, SMT off, uniform capacity);
- no thread on the path is runnable-starved (pump 0.3 %, writers 0.1 %, `run_delay` 0.00);
- the pump's own work is ~63 ms across a run, all 128 drains would-block, the coalesce
  bound is never hit;
- three real cang fixes landed on the way: the guest stage profile was never reported on
  child exit, an arm preflight abort used to be scored as a measurement, and the relay
  gained a host-clock timing log.

**Does not survive**: every keystroke-latency number produced by a payload-written marker
- 262-279 ms under five painters, 1284 ms at one, the 1.4 s, and the "worst at lowest
output" story that followed from them. They measured a pty being written by two parties
and carried through `script` into perl, not cang's interactive path.

## The lesson, stated for the next session

A round-trip probe needs its **response** to be produced by the thing under test, not by
the harness that also floods the same channel. The only trustworthy interactive figure this
effort produced is the one where the *kernel* answered (echo): 7-10 ms. Everything a
payload wrote into a busy pty measured the payload.
