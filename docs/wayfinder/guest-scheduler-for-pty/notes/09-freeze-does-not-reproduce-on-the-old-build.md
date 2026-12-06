---
label: wayfinder:note
ticket: 05-freeze-and-sched-ext-correlation
---

# The freeze does not reproduce on the build that froze either: 10 boots, 0 real stalls, and a detector that cried wolf at +2 s

Live, 2026-12-06, the discriminator this map never ran: the **pre-drain build**
(`3xgkcvxn`, the one whose 2 freezes started all of this) with scx **on vs off**,
5 boots each, alternating; plus 3 boots of the current build. Evidence:
`/var/tmp/repro/summary.tsv` (kept).

## Result

| arm | boots | healthiest | 2 of them |
|---|---|---|---|
| old build, **scx on** | 5 | 1.52-1.78 GB, 523k-628k frames, full 110 s | all five reached their full duration |
| old build, **scx off** | 5 | 1.63-1.87 GB, 599k-661k frames | four full 110 s; one ended at 54 s (761 MB) |
| current build, scx on | 3 | **failed to launch** (4 KB, ~120 ms) | needs its own look, not a freeze |

**No real stall in any of the ten old-build boots.** Every one was flagged
`FROZE`, and every flag was the arm's detector firing at +2 s: the storm's first
frames arrive as a burst and then pause while the payload starts, so a 2 s quiet
window appears ~2 s in, and the detector - armed by the first output - scored it.
The runs then continued and forwarded 1.5-1.9 GB, which a genuinely stalled
session cannot do. (The pump's own counters agree: `frames=628758`,
`age_ms=0` on the flagged boots.)

So the build that froze twice in ~6 boots has since run **10 clean boots**, with
the scheduler on and off. The freeze is not reproducible on it either.

## What that means for the attribution

- "bpfland is the root cause" was already unsupported (2/6 vs 0/1, p ≈ 0.5), and it
  is now weaker still: the arms' difference cannot be measured because **neither arm
  freezes**.
- **The one confounder worth naming**: the two historical freezes happened while
  another pi session on this host was looping a vhost-user VM benchmark (its
  `relay-pump` processes had to be cleaned up mid-run, and a fresh VM tree appeared
  during the storm). Host contention is a better-supported explanation than the
  scheduler, and neither has been proven.

## The arm change this forced

`--arm-after` (default 15 s): a stall cannot be scored until that much of the storm
has elapsed. Ten healthy boots is enough evidence that the old rule was a false
alarm generator, and a false "FROZE" is worse than a missed one - it is the kind of
number that hardens into a conclusion.

## Still open

- The current build's three boots failing in ~120 ms is a *launch* failure, not a
  freeze, and nothing in this map explains it yet (the arm reports
  `task=<unknown>`, so the task never started; the guest-init path used exists).
