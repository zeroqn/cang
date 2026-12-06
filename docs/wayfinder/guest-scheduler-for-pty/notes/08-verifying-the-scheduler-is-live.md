---
label: wayfinder:note
ticket: 02-candidate-flag-set
---

# Verifying that bpfland is actually scheduling: four checks, one boot, no reliance on "state=enabled"

Asked because the scheduler *looks* broken. It is not - but three things that look
like breakage are normal, and one of them (the degenerate topology) is real. The
recipe below is what "verify it works" means here, and each line is the kernel's own
account rather than cang's claim. Live, 2026-12-06, one boot per check set:
`/var/tmp/scxws/scx-verify.log`, `/var/tmp/scxws/scx-verify2.log` (kept).

## The four checks

| check | how | reading |
|---|---|---|
| the class is live | `cat /sys/kernel/sched_ext/state` | `enabled` while bpfland runs |
| **all** tasks switched, not a subset | `cat /sys/kernel/sched_ext/switch_all` | **`1`** after load (cang's `scx.status` claims `switch_all=1`; this is the kernel agreeing) |
| nothing is being refused | `cat /sys/kernel/sched_ext/nr_rejected`, `enable_seq` | `0`, `1` |
| **bpfland is scheduling our tasks** | `scx_bpfland --stats 1`, then start *exactly* three busy loops | `tasks -> r: 4/26` - the three loops plus the shell, i.e. four runnable tasks inside bpfland's class. If the class were not in control this would read `r: 0`/`1` |

Dispatch counters move with the workload (`dispatch -> d:` in the thousands while the
loops run, tens when they end), and `dmesg | grep sched_ext` shows only the clean
unregister on kill - no `SCX_EXIT`, no `stall`, in either boot. CPU pressure stayed
near zero (`some avg10=0.09`, `full avg10=0.00`), i.e. the guest was not
CPU-saturated while it dispatched.

## Three things that *look* broken and are not

1. **`state=disabled` after the scheduler exits.** bpfland is a user-space process;
   terminating it unregisters the class and the kernel returns every task to the
   fair class. `dmesg` says so: `sched_ext: BPF scheduler "bpfland_..." disabled
   (unregistered from user space)`. That is the designed exit path, not a crash.
2. **`switch_all=0` when nothing is loaded.** The file reflects "is a scheduler
   switching everything right now"; it is `0` on a guest with no sched_ext class in
   use - and `1` the moment bpfland loads (check 2).
3. **`--primary-domain performance` resolving to the same mask as the default**
   ([note 07](07-performance-profile-is-a-no-op.md)) is the topology, not a bug.

## What *is* degenerate, and it is worth naming

bpfland's own startup log, in this guest: `SMT off`, `NUMA nodes: 1`, `Disabling
NUMA optimizations`, `primary CPU domain = 0x3ffffff`, and the topology reads
`cpu_capacity` uniformly 1024 with no `core_type` and no EPP files. So bpfland runs
with **no SMT siblings, one NUMA node, one CPU domain and no fast/slow core
distinction**: its placement and interactivity heuristics have no signal to work
with, and it degenerates to an earliest-deadline policy over a flat 24-vCPU domain
with `nice` as the only real input. That is the honest explanation of why no flag
moved anything, and it is the finding worth carrying, not "the scheduler is broken".

## Reusable recipe

Any future "is the scheduler actually working?" question is four `cat`s and one
`--stats 1` run with a *known* number of busy loops, in one boot, under
`--scx off` with the scheduler started from the payload (so the arm does not even
need a rebuild).
