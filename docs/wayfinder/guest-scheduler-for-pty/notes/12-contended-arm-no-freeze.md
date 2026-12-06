---
label: wayfinder:note
ticket: 05-freeze-and-sched-ext-correlation
---

# Ten more boots, including an explicit host-contention arm: the freeze still does not reproduce

Live, 2026-12-06, current build (`cang` 2mva + guest-init `pklda6ia`, hash-verified
pairing), the freeze-prone storm shape (8 writers x 60 frames, 110 s), the fixed
detector (`--arm-after 15`, so the +2 s startup gap cannot score). Evidence:
`/var/tmp/freeze2/summary.tsv`; every boot's report and stall-capable probe kept.

| arm | condition | boots | freezes | output |
|---|---|---|---|---|
| quiet | storm alone, scx on | 5 | **0** | 1.34-1.48 GB, 486k-535k frames, full 110 s |
| contended | storm while a second cang guest kept 24 vCPUs busy | 5 | **0** | 1.42-1.63 GB, 514k-582k frames, full 110 s |

The contended arm exists because the two historical freezes happened while another
session was looping VM benchmarks on this host, and host contention was the best
remaining explanation. **It does not reproduce either**: with a competing guest
saturating the host's CPUs, the storm still forwarded 1.4-1.6 GB per boot and never
stalled. If anything the contended boots were slightly *faster* (1.63 GB in one),
which is what a host-wide load does when the guest is not the bottleneck.

No stall dump exists to read an owner from, because no stall was scored - so CPU
starvation, reclaim and terminal work are all still unobserved under a freeze, and
the instrument for distinguishing them remains untested against a real event.

## Where that leaves the count

Freezes on record: **2**, both on a pre-instrument build, both while another session
ran VM benchmarks on this host. Boots since without one: **46** (12 scheduler-off,
10 old-build on/off, 6 TUI-shaped, 18 storm on the current build including these
10). For 0 events in 46 boots the 95 % upper bound on the rate is about **6.4 %**
(rule of three: 3/46), so "it would happen anyway, we just have not run enough" is
possible but no longer a useful hypothesis: 46 boots is the most any single effort
here has spent, and it bought a bound rather than a reproduction.

## Recommendation

Stop trying to reproduce it. The map should close on: the freeze is **not
reproducible on demand** under any workload or scheduler state we can create (storm,
TUI, scx on/off, quiet/contended); the two historical events coincided with host
contention from another session, which is the best-supported explanation and is
itself unproven; and the scheduler is not implicated. Record the bound and the
condition, close [05](../tickets/05-freeze-and-sched-ext-correlation.md) and the
map on that, and leave any future occurrence to the arm's now-working instrumentation
(`pump=`, `age_ms`, PSI, reclaim, kernel lines) rather than to another campaign.
