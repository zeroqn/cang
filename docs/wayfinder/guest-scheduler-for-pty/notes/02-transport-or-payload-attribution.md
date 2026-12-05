---
label: wayfinder:note
ticket: 03-transport-or-payload-attribution
---

# Is the 15% the pump or the payload? Neither: nobody is runnable-starved, and the gap does not reproduce in a matched pair

Live arms, 2026-12-05, one host, interleaved, the arm's 8-writer storm
(`--apps 8 --burst-frames 60 --quiet 0.05`, 70 s, 500 ms keystroke probes), with a
guest-side probe that samples per-thread runtime and runnable-wait from
`/proc/*/task/*/schedstat` once a second. Evidence: `/var/tmp/attr-on-3` (bpfland
default) and `/var/tmp/attr-off-1` (`--scx off`), `schedstat.tsv` in each.

Five boots were spent on this ticket: three void (one probe defect each) and two
that produced the numbers below.

## The instrument

`/proc/<tid>/schedstat` is three numbers: runtime ns, **time spent runnable but
waiting for a CPU** (run_delay), and timeslices. The distinction is the whole
point: a thread that has been *given* the CPU and runs slowly is a different
problem from a thread that wanted the CPU and did not get it. The probe records,
once per second:

- the session pump - the `cang-guest-init` process's **main thread** (it runs the
  coalesce/frame/write-the-port loop), plus its spawned `cang-pty-reader` and
  `session-pty-port-input` threads;
- the eight writers, by pid (`$!` from each `app &`);
- the guest's aggregate `cpu` line from `/proc/stat`, for busy share.

It writes through `/workspace`, so the host reads the probe as an ordinary file.

## The reading

Per-window of the run (both arms, ~64 s of sampled storm):

| | bpfland (default) | `--scx off` (fair) |
|---|---|---|
| bytes forwarded | 1.017 GB (70 s) | 1.046 GB (70 s) |
| pump main thread | 28.0 s runtime, **0.08 s run_delay** (0.3 %), 43 % CPU | 36.1 s runtime, **0.17 s run_delay** (0.5 %), 57 % CPU |
| `cang-pty-reader` | 23.6 s runtime, 0.06 s delay (0.3 %), 36 % CPU | 19.6 s runtime, 0.05 s delay (0.2 %), 31 % CPU |
| forwarding CPU per second | 0.79 s | 0.85 s |
| writers (aggregate) | 270 s runtime, 0.26 s delay (0.1 %) | 227 s runtime, 0.11 s delay (0.0 %) |
| keystroke p50 / p95 | 8 / 16 ms | 8 / 20 ms |

Three conclusions, each a *mechanism* measurement rather than a rate comparison:

1. **The transport is not starved under either scheduler.** Every thread that
   matters shows runnable-wait under 0.5 % - the pump, the PTY reader, and the
   writers. "bpfland delays the pump's wakeup out of CPU" is **refuted for this
   workload**; if that were the mechanism, `run_delay` is exactly where it would
   appear.
2. **bpfland shifts CPU between the payload and the pump, and the delivered bytes
   are unchanged.** The writers get 43 s more CPU and the pump 8 s less over the
   same window, and 1.017 GB comes out instead of 1.046 GB (3 %). The forwarding
   path is also *cheaper per byte* under bpfland: 51.6 s of pump+reader CPU for
   1.017 GB (19.7 MB per CPU-second) against 55.7 s for 1.046 GB (18.8 MB per
   CPU-second).
3. **The earlier 15 % did not reproduce.** The paired campaign's arms had
   overlapping distributions (`--scx on` 1.362-1.711 GB, `off` 1.673-2.032 GB,
   n=5 each, 110 s storms), and this matched 70 s pair reads 1.017 vs 1.046 GB.
   A mean difference across five boots whose ranges touch is not a scheduler
   effect until a paired, longer campaign separates them.

## What this does to the map

- [04](../tickets/04-curated-set-vs-fair-class.md)'s campaign was going to chase
  a 15 % gap that had to be explained first. There is no 15 % to chase in a
  matched pair, and no starvation to remove, so the campaign's premise is weaker
  than the map assumed: **its job is now to measure whether any flag moves a
  quantity that exists**, at 8 boots.
- [02](../tickets/02-candidate-flag-set.md) gains this: the only mechanism left
  with a positive case is *placement* (which core, how soon a wakeup lands), not
  *starvation* - and a flag that only re-arranges CPU between payload and pump
  does not change delivered bytes.
- The one measurable scheduler effect found here is **cheaper forwarding per
  CPU-second under bpfland**, which is an argument for keeping it, not for tuning
  it - and it is not what the original 15 % claim said.

## Caveats, stated as caveats

- **n=1 per arm.** The starvation reading is a mechanism measurement and robust
  in kind; the 3 % rate agreement is one pair and settles nothing about the rate.
- The storms are 70 s here and 110 s in the campaign: both are the same shape
  (`--apps 8 --burst-frames 60 --quiet 0.05`), so the rates are comparable
  (14.5 vs 14.9 MB/s here; 14.4 vs 16.5 MB/s there).
- The probe itself costs ~40 `/proc` reads per second (1 s cadence, one pass
  each), which is noise next to 4-5 CPUs of storm.

## Probe defects this ticket paid for (kept so the next arm does not)

- **The pump is not PID 1.** Sampling `/proc/1/task/*` read libkrun's `init.krun`
  (540 ms of runtime for a whole run) while the pump was busy in the
  `cang-guest-init` process below it. Sample by *name* across `/proc/*/task/*`.
- **`"$app_no:$!"` puts the label first.** `${spec%%:*}` then yields the app
  number, not the pid, so every writer reported PID 1's numbers. `"$!:app$app_no"`.
- **`&` in a `${var//pattern/replacement}` expansion is the matched text**, as in
  sed - and routing it through a variable does not help, because the expanded
  value is scanned afterwards (measured: `${y//A/$v}` with `v="&"` leaves every
  `A`). `\&` is the literal ampersand.
- **Summing absolute `schedstat` values per interval and then differencing the
  totals** inflates the answer by the number of intervals (64): difference per
  thread first, then sum.
- A probe emitted to the tty is indistinguishable from a keystroke echo. The
  storm's only stdout write is its frame, and the probe's own prints go to its
  file (`>/dev/null 2>&1` on the probe).
