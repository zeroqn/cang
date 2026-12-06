---
label: wayfinder:note
ticket: 05-freeze-and-sched-ext-correlation
---

# Root cause of the three "failed boots": `/` at 99 %, made full by the arm retaining false-positive captures

Asked for the root cause rather than a plausible story, so this is the chain with
the numbers that prove each link. The arm's own log carried the smoking gun; I had
deleted the task directories before looking, and had no right to call it before
reading it.

## The chain

1. **The old detector false-positived at +2 s on ten boots**
   ([note 09](09-freeze-does-not-reproduce-on-the-old-build.md)). Each was scored
   `FROZE`, and a scored stall makes the arm keep its evidence.
2. **Keeping evidence cost 125 GB.** Ten retained task directories = **109 GB** on
   `/home/dev/disp` (8.4 GB rootfs snapshot each), and the same runs left their
   capture in `/var/tmp/repro` = **16 GB** on `/`.
3. **`/` reached 99 %: 111 GB used of 118, 1.5 GB free.**
4. **The arm's guard fired before the storm**: its own log says
   `stopping early: only 1481 MiB free on /var/tmp/repro/new-on-1`, `samples.tsv`
   is header-only, and the launch was killed ~3 s in - which is the
   `attach teardown: remote loop done` at +3 s in the CLI log. **No boot failed.
   The arm aborted three of them.**
5. **The report then blamed the path**: `FAIL output advances`, `FAIL pump status
   advances`, `FAIL no stall` - an abort scored as a measurement.

## Two arm defects, both fixed

- **A refusal must not be scored.** `--min-free-bytes` (default 1.5 GiB) is now
  checked **before the launch**, writes `preflight=low-disk` plus the free bytes,
  and exits **2**. An aborted preflight creates no task directory, starts no VM and
  produces no scored line. Measured: `ARM_EXIT=2`, task dirs 0, report contains only
  the preflight lines.
- The old in-loop check was a safety net that fired *after* launching, so it left a
  snapshot behind (observed: one task directory appeared on a "refused" run). Both
  checks now exist; the pre-launch one is the one that matters.

## What this says about the earlier attribution

The three boots were never evidence for or against anything. Worse, the false
positives that *caused* the exhaustion were the same verdicts that had been hardening
into "bpfland is the cause" - a single instrument defect produced both a wrong
conclusion and the resource state that then produced three more.

Reclaimed: task directories to 0, `/var/tmp/repro` captures deleted (small reports
and the arm's stderr kept in `/var/tmp/repro-evidence`, 81 MB), `/` back to 17 GB free.
