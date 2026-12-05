---
label: wayfinder:note
ticket: 01-bpfland-flag-semantics
---

# scx_bpfland 1.1.4's flags, from the pinned code: none of them adds wakeup preemption, and the guest's own `nice -20` already multiplies the pump's slice by 86.7

Read-only source study, 2026-12-05. No VM was booted, no code was edited, no cang
build was run.

## What was read (and what had to be realised)

| alias | artifact | how |
|---|---|---|
| `SCX` | `/nix/store/24kchgvjxbap150ks4lqx4camqdnpq4y-source` — the scx **v1.1.4** source tree (`scheds/rust/scx_bpfland/src/{main.rs,bpf/main.bpf.c,bpf/intf.h}`, `scheds/include/scx/common.bpf.h`, `scheds/include/scx/compat.bpf.h`, `rust/scx_utils/src/{topology.rs,autopower.rs}`) | the shipped `scx_full-1.1.4` store path (`/nix/store/4mag8g62cn4b7gpvj0j2c2wnpr4hpppv-scx_full-1.1.4`) is **`bin/` only** — no sources. Realised from `/nix/store/vdagh6wi5dnlfsb015rbavii83hi5vh8-source.drv`, whose `.drv` records `url = https://github.com/sched-ext/scx/archive/refs/tags/v1.1.4.tar.gz`, `rev = refs/tags/v1.1.4`. |
| `KRN` | `/nix/store/1pmrvbg56rly33v67d14sghsxcdzp2pw-linux-7.3.5.tar.xz` — the pinned kernel source (member prefix `linux-7.3.5/`), realised from `hl08ai9hx5b7nylv456mqk3s7aria6lm-linux-7.3.5.tar.xz.drv` | `nix-store -r`; the tarball is a store path now, so it is re-readable with `tar -xJf … path/to/file` |

Two artefact corrections worth recording before anything else:

- **`kernel/sched/ext.c` does not exist at linux-7.3.5.** sched_ext is a *directory*
  in this tree: the watchdog, the ops hook and the exit reporting are in
  `KRN:kernel/sched/ext/ext.c` (11 330 lines), alongside `idle.c` (CPU selection,
  kick, cpuperf), `sub.c`, `arena.c`, `cid.c`, and an internal header
  `kernel/sched/ext/internal.h`. `include/linux/sched/ext.h` survives but is not
  where the ops-flag enum lives any more (`internal.h:132-232`).
- **The BPF C file's initialisers are not the effective defaults.** `main.bpf.c`
  declares `const volatile bool sticky_tasks = true` (`SCX:…/bpf/main.bpf.c:70`),
  `local_kthreads = true` (`:80`) and `local_pcpu = true` (`:91`), but `main.rs`
  **unconditionally overwrites** all three rodata words at load:
  `rodata.local_pcpu = opts.local_pcpu` (`SCX:…/main.rs:312`),
  `rodata.no_wake_sync = opts.no_wake_sync` (`:313`),
  `rodata.sticky_tasks = opts.sticky_tasks` (`:314`),
  `rodata.local_kthreads = opts.local_kthreads || opts.throttle_us > 0` (`:338`).
  clap's default for each of those is `SetTrue`/false (`:131-143,151-162`), and
  `throttle_us` defaults to 0 (`:114-115`). So **all three are OFF at runtime**,
  and a note (or an arm list) that reads only `main.bpf.c` would build its
  baseline on three flags that are in fact already defaulted off.

Version of the binary that actually ships in the image, for the record:
`scx_bpfland --version` → `scx_bpfland 1.1.4 x86_64-unknown-linux-gnu`.

## The path bpfland takes a wakeup down (needed to read the table)

`ops.select_cpu` (`main.bpf.c:745`) picks a CPU and, if it finds an **idle** one,
direct-dispatches the task into that CPU's DSQ (`:764-773`) and returns it, which
skips `ops.enqueue`. Otherwise the task goes to `ops.enqueue` (`:837`), which
looks for an idle CPU again (`:898-916`) and, failing that, inserts it into the
**per-node** vtime DSQ (`:922`) and kicks the CPU with `SCX_KICK_IDLE`
(`:913,930`).

`SCX_KICK_IDLE` kicks **only an idle CPU** (`KRN:kernel/sched/ext/ext.c:9792-9807`,
`can_skip_idle_kick()` at `:9799`), and bpfland never uses `SCX_KICK_PREEMPT`
except inside the CPU-throttle timer, which is off by default (`main.bpf.c:1298-1304`
is the only `SCX_KICK_PREEMPT` in the program; `:1379` gates that timer on
`throttle_ns != 0`). The core will not preempt on its own either:
`sched_ext: Preemption between SCX tasks is implemented by resetting the victim
task's slice to 0 … Nothing to do` (`KRN:…/ext.c:2399-2407`), and even when the
CPU does reschedule, `pick_task_scx` keeps the previous task if it is still queued
with slice left (`SCX_DSP_PREV`, `KRN:…/ext.c:3009-3013`).

So on a fully busy guest, a woken pump thread waits for **the running task's slice
to expire**, and the slice is decremented and tested only where
`update_curr_scx()` runs — at the tick (`KRN:…/ext.c:3922-3938`), on
dequeue/put_prev/pick (`:2344,2997,3184`). The tick is the enforcement point:
`CONFIG_HZ=250` for every x86_64 guest config (`config-libkrunfw_x86_64-kvm:443` `CONFIG_HZ_250=y`,
`:446` `CONFIG_HZ=250`), so **a slice below ~4 ms is indistinguishable from
4 ms**, and a slice of 86 ms is an 86 ms wait. That arithmetic drives every "expected
effect" column below, and it is the single most important thing an arm can vary.

## The flags

Defaults as printed by `scx_bpfland --help` and as assigned in `main.rs`; "pump" =
the guest's console-port PTY session path (`cang-guest-init`'s `session-pty-port-pump`
and `session-pty-port-input` threads, `crates/cang-guest-init/src/guest_init/runtime/session.rs:831-834,1055-1061`,
poll timeout 100 ms `:29`, depth-4 reader queue `:35`); "payload" = the CPU-bound
writer (`bash`).

| flag | default | what it changes in the code | expected effect on the pump (a wake-every-few-hundred-µs producer/consumer) | expected effect on the payload (a CPU-bound, full-slice task) | risk |
|---|---|---|---|---|---|
| `-s/--slice-us` | 1000 µs | rodata `slice_max` (`main.rs:315`); the budget in `task_slice()` — `scale_by_task_weight(p, slice_max) / MAX(nr_wait,1)` (`main.bpf.c:723-737`) — plus `task_dl()`'s queue-pressure arithmetic (`:671-672,687`) | Only the budget *granted when it is dispatched*. It does not decide who wins or when it is woken. Below ~4 ms it is unenforceable (tick, HZ=250); at 1 ms the pump's own (nice-scaled, see §1) budget is **86.68 ms**, so `--slice-us` only re-scales a budget that `nice` has already inflated 86.68× — the length is set by the weight first | Directly sets both run length and (via `nr_wait`) fairness granularity: raising it cuts context-switch overhead (throughput) and *lengthens every wakeup's wait*; lowering it below ~4 ms buys nothing | A raised value is zero-sum against the pump's latency; a lowered value silently does nothing |
| `-L/--slice-min-us` | 0 | floor in `task_slice()` — `MAX(slice, slice_min)` (`main.bpf.c:736`) | Binds only when `slice_max·weight/100/nr_wait` falls below it. At storm queue depths the pump's slice is ~10.8 ms (8 queued), so the floor never binds. A large value (≥ pump slice) lengthens the pump's own run — the opposite of what the map wants | The one lever that can stop `slice_max/nr_wait` collapsing under a storm (1 ms ÷ 8 = 125 µs at the minimum), i.e. a throughput lever at high queue depth | Raising it lengthens *everyone's* run, including the task the pump has to wait behind |
| `-l/--slice-us-lag` | 40000 µs (40 ms) | **Not a slice lever.** Feeds `task_dl()` only: `awake_max = scale_by_task_weight_inverse(p, slice_lag)`, the cap on `awake_vtime` credit (`main.bpf.c:677,704-705`), and the vtime floor `vtime_min = vtime_now - scale_by_task_weight(p, slice_lag*lag_scale)` (`:696-698`) | This *is* the wakeup-priority lever: it caps how much "I slept, so I deserve the CPU" credit a task can bank, scaled by `lag_scale` (its EWMA wakeup frequency, capped at `MAX_WAKEUP_FREQ`=64, `:29,1136-1140`) | Makes long-running tasks' deadlines look *older* relative to sleepers — the help text's "spikey" (`main.rs:103-107`) is exactly this | Starves the payload: with `lag_scale`≈64 the credit allowance is 2.56 s of vtime (bpf `:690-696`), i.e. a build can be structurally out-prioritised |
| `-w/--no-wake-sync` | off | clears `SCX_WAKE_SYNC` from `wake_flags` before the placement helper (`main.bpf.c:559-563`) which then goes to `__scx_bpf_select_cpu_and` (`:609,617`); the kernel's helper contains the sync-wakeup bias: "If WAKE_SYNC, try to migrate the wakee to the waker's CPU" (`KRN:kernel/sched/ext/idle.c:523-538`) | Removes the kernel's producer→consumer hand-off (the wakee on the waker's CPU / the waker's local DSQ). For a pump that is *woken by the very thread that just produced data*, that is the coupling the help text warns about (`main.rs:145-152`) | Nothing directly; it changes placement of the payload only when the payload wakes a consumer | Turning it on is the *anti*-producer/consumer direction; the help text's "more uniform load distribution" is bought precisely with pump latency |
| `-p/--local-pcpu` | off | per-CPU tasks (`nr_cpus_allowed == 1 || is_migration_disabled`) go straight to `SCX_DSQ_LOCAL` instead of the deadline-ordered per-CPU DSQ (`main.bpf.c:883-892`) | No effect under the default full affinity; the pump is not a per-CPU task. Becomes relevant only if a *workload CPU reserve* pins threads to one CPU | Payload tasks with narrowed affinity jump the deadline queue → higher priority for it; unmigratable tasks can only be served by their one CPU | The upstream help names the risk itself: "can introduce unfairness and potentially **trigger stalls**" (`main.rs:125-131`) — a CPU-local insert is servable only by that CPU |
| `-k/--local-kthreads` | off (forced on only if `--throttle-us > 0`, `main.rs:338`) | single-CPU kthreads go straight to `SCX_DSQ_LOCAL`, bypassing both DSQs (`main.bpf.c:863-868`) | Indirect: it can steal a vCPU from under the pump for a long-ish kthread run, but kthreads are short. Help: "noticeable interactivity issues … with heavy I/O or network traffic" (`main.rs:134-143`) | Removes kthread work from the payload's competition → marginal throughput | Documented interactivity damage on exactly the I/O-heavy shape a PTY storm is |
| `-S/--sticky-tasks` | **off** (C says true, `main.bpf.c:70`; Rust overwrites, `main.rs:314`) | `is_task_sticky()` = `sticky_tasks && avg_runtime < 10 µs` (`main.bpf.c:783-786`, EWMA updated in `stopping` `:1102`); sticky tasks insert to `SCX_DSQ_LOCAL` on their previous CPU (`:851-856`) and `task_should_migrate()` suppresses migration while running (`:818-828`) | **This is the flag most likely to hurt the pump.** `avg_runtime` starts at 0, so every task is sticky at first; and a pump thread that wakes, runs <10 µs and sleeps is sticky *by definition* — it would be pinned to its previous CPU and forbidden to migrate to an idle one while running | Mildly positive: fewer DSQ insertions, less lock contention under a storm (`main.rs:154-160`) | Upstream's own warning: "can negatively impact on latency"; for a wakeup-latency target the mechanism is the one that *blocks* the migration the pump needs |
| `-m/--primary-domain` | `auto` | resolved in `resolve_energy_domain()` (`main.rs:425-441`) to a cpumask; `primary_all = domain.weight() == *NR_CPU_IDS` (`:319`); when not all, `pick_idle_cpu` searches the primary mask first (`main.bpf.c:608-612`) and the scan path prefers it (`:499-516`) | Restricting the domain *helps* the pump only if it concentrates placement near the waker; it more often narrows where an idle CPU can be found, i.e. raises placement failure | On a VM the useful value is `all` (or a hex mask covering all vCPUs); `performance`/`powersave` need `CoreType` data the guest may not report | If the domain ends up empty/narrow, direct dispatch is lost and the pump waits on `-EBUSY` (`:764,776`) |
| `-P/--preferred-idle-scan` | off | switches placement from the kernel helper to bpfland's own cpumask scan, ordered by `cpu_capacity` (`main.rs:321-334`; `main.bpf.c:556-557,479-537`) | Changes *where* an idle CPU is chosen: prev_cpu is still tried first (`:454-458`), then highest-capacity first. It **skips** bpfland's waker-CPU bias (`:566-585`) and the kernel's sync-wakeup logic entirely — the same coupling `--no-wake-sync` removes, but unconditionally | No priority change; placements are capacity-ordered, which on a homogeneous VM is the same order as `prev_cpu,0,1,2,…` | On a VM with uniform `cpu_capacity` this is close to a no-op; the cost is a per-placement cpumask scan (`:460-470`) instead of the kernel's hint |
| `--disable-smt` | off | `smt_enabled = !disable_smt && topo.smt_enabled` (`main.rs:245`), which gates the SMT-contention migration (`main.bpf.c:415-433,949-955`), the full-idle-core preference (`:486,500-525`) and `init_smt_domains()` (`main.rs:376`) | Removes "give it a chance to migrate elsewhere if the sibling is busy" — i.e. removes one *reason the pump would move*. Net effect on the pump: fewer migrations (good for cache), fewer chances to find a truly free core (bad for latency) | Removes `keep_running()`'s refusal to stay on an contended core (`:954`), so a payload task keeps a contended core instead of migrating | On a VM the vCPU topology may report no SMT siblings at all, in which case `topo.smt_enabled` is already false and the flag changes nothing (unavailable without booting) |
| `--disable-numa` | off | `numa_enabled = !disable_numa && nr_nodes > 1` (`main.rs:256`); gates the node DSQ helpers (`main.bpf.c:272-277,323-343`) and `SCX_OPS_BUILTIN_IDLE_PER_NODE` (`main.rs:345-349`) | **A no-op in cang's guest.** With `# CONFIG_NUMA is not set` there is no `/sys/devices/system/node`, `Topology` falls back to one default node (`SCX:rust/scx_utils/src/topology.rs:394-401`), so `nr_nodes > 1` is already false | Same: the node DSQ degenerates to DSQ id `nr_cpu_ids + 0` | None — it is already the effective state; proposing it as an arm wastes a boot |

Two structural facts behind the table, both worth carrying into
[02](../tickets/02-candidate-flag-set.md):

- **`slice_lag` is a *deadline* flag, not a slice flag** (`main.bpf.c:677,696` are
  its only uses). Any arm that lists it under "slice tuning" has the mechanism
  backwards.
- **None of the eleven adds wakeup preemption.** There is no `--preempt` at 1.1.4
  (the map already recorded that) and the program has no other route to
  preempt a running task (`SCX_KICK_IDLE` only, `:913,930`; the sole
  `SCX_KICK_PREEMPT` is in the off-by-default throttle timer, `:1298-1304`).
  Placement flags can only help when a CPU *is* idle; when all are busy, the pump
  waits for a slice to expire at a tick.

## (1) Does `nice` do anything under bpfland?

**Yes, hard — and more than it would under the fair class.** bpfland never reads
`nice` itself (`grep nice` over the whole `scx_bpfland/src` tree: 0 hits; the
priority is *derived* from wakeup statistics as well, via `awake_vtime`/`wakeup_freq`).
What it reads is the kernel-maintained weight:

- the kernel stores the fair class's nice-derived weight into the sched_ext task
  struct: `weight = sched_prio_to_weight[p->static_prio - MAX_RT_PRIO]` then
  `p->scx.weight = sched_weight_to_cgroup(weight)`
  (`KRN:kernel/sched/ext/ext.c:4048-4053`), and redoes it on a nice change through
  `set_load_weight(p, true)` → `reweight_task` → `reweight_task_scx()`
  (`KRN:kernel/sched/core.c:1534-1552`, `KRN:kernel/sched/ext/ext.c:4385-4409`,
  `KRN:kernel/sched/syscalls.c:90`);
- `sched_weight_to_cgroup()` maps that to the 1..10000 cgroup scale
  `clamp(round(weight * 100 / 1024), 1, 10000)` (`KRN:kernel/sched/sched.h:266-271`),
  so **nice 0 → 1024 → 100** and **nice −20 → 88761 → 8668**
  (`KRN:kernel/sched/core.c:10673-10674`);
- bpfland scales *both* its slice and its vtime by that number, with a divisor of
  100 rather than 1024: `scale_by_task_weight(p,v) = v * p->scx.weight / 100`
  and `scale_by_task_weight_inverse(p,v) = v * 100 / p->scx.weight`
  (`SCX:scheds/include/scx/common.bpf.h:987-998`).

Consequences, as arithmetic on the code rather than measurement:

- **slice**: `task_slice()` = `slice_max * weight/100 / nr_wait`
  (`main.bpf.c:734`). A nice-0 payload thread gets **1 ms / nr_wait**; a nice −20
  pump thread gets **86.68 ms / nr_wait** — a 86.68× longer uninterruptible run
  (checked at the 4 ms tick, so really 86.68 ms), and the *pump itself* is the
  task that gets it.
- **vtime**: `stopping()` adds `slice * 100 / weight` (`:1108-1110`), so the
  pump's virtual clock advances **86.68× slower** — its deadline is essentially
  always the minimum in both DSQs (`is_deadline_min`, `:307-316`), which is why
  `--slice-us-lag` and the awake-credit machinery have very little left to buy it.
- the interactive heuristic is *weight-consistent*, not weight-amplified: the
  sleep-credit cap is `awake_max = slice_lag * 100 / weight` (`:677`), i.e. 40 ms
  of vtime for nice 0 and 461 µs for nice −20 — the same 40 ms of the task's own
  runtime, because that task's vtime also accrues 86.68× slower. So `nice` and the
  interactivity heuristic do **not** double-count the same way; `nice` adds slice
  length and deadline, the heuristic adds sleep credit.

So [04](../tickets/04-curated-set-vs-fair-class.md) may credit
`runtime/priority.rs:11`'s `INTERACTIVE_NICE = -20` only for the *priority* it
buys, and must count the **86.68× slice inflation** as a cost paid by every other
task on the pump's vCPU. Under the fair class the same nice-20 is a 87:1 share
ratio, not a 87:1 run length — the two schedulers do not price it the same way.
Whether that is the mechanism behind the measured p95 23.0 ms / 568 156 frames
is for [03](../tickets/03-transport-or-payload-attribution.md) and
[05](../tickets/05-freeze-and-sched-ext-correlation.md) to measure; this note
only states that the code makes it possible.

## (2) The sched_ext runnable-task-stall watchdog at linux-7.3.5

**Condition** (`KRN:kernel/sched/ext/ext.c:3834-3876`): a delayed work item walks
`rq->scx.runnable_list` on every online CPU under `rq_lock_irqsave`, and for each
task compares the *recorded* wait start against the scheduler's timeout:

```
if (time_after(jiffies, last_runnable + READ_ONCE(sch->watchdog_timeout)))
        __scx_exit(sch, SCX_EXIT_ERROR_STALL, 0, cpu_of(rq),
                   "%s[%d] failed to run for %u.%03us", p->comm, p->pid, …);
```

- **what it samples**: tasks that are runnable *but not running*. A task leaves the
  list only when it actually starts running (`set_next_task_scx()` →
  `clr_task_runnable(p, true)`, `:3063-3082`), which also arms
  `SCX_TASK_RESET_RUNNABLE_AT`; the timestamp is stamped on the task's *next*
  enqueue (`set_task_runnable()`, `:2138-2145`). `ops_dequeue` deliberately does
  **not** reset it (`:2230-2240`), so the number printed is the total time a task
  went without ever being scheduled.
- **threshold**: `sch->watchdog_timeout = msecs_to_jiffies(ops->timeout_ms)`
  (`:7438-7441`), and **bpfland sets it to 5000 ms**: `#define STARVATION_MS
  5000ULL` (`main.bpf.c:13`) is used both for the deadline arithmetic
  (`:671,687`) and as `.timeout_ms = STARVATION_MS` in the ops definition
  (`main.bpf.c:1408`). With no `ops->timeout_ms` the default is
  `SCX_WATCHDOG_MAX_TIMEOUT = 30 * HZ` (`kernel/sched/ext/types.h:20`).
- **sampling period**: half the shortest timeout —
  `intv = max(min(intv, sch->watchdog_timeout / 2), 1)` (`:6482-6497`), i.e.
  **2.5 s** for bpfland, on `system_dfl_wq` (`:3885-3895`).
- **tunable?** Only by the scheduler's own `ops.timeout_ms` at load/struct_ops
  update, validated to ≤ 30 s (`:8253-8257`). There is no sysfs file, no module
  parameter and no boot knob for it — the only module parameters in the file are
  `slice_bypass_us` and `bypass_lb_intv_us` (`:250-252`), and every
  `/sys/kernel/sched_ext` attribute is read-only (`*-show` handlers,
  `:5415-5660`). cang cannot change it from outside; it would take a different
  scheduler binary.
- **the message's arithmetic**: a task is checked at samples that are 2.5 s apart,
  so the *first* sample at which it can be caught is between 5.0 s and 7.5 s after
  it became runnable. The reported `dur_ms` is `jiffies_to_msecs(now - runnable_at)`
  (`:3853`), printed as `%u.%03us` (`:3866-3868`). **"failed to run for 7.516s"
  therefore sits at the top edge of the 5.0–7.5 s window (plus jiffy/workqueue
  lag) — it is the sampling instant, not the threshold.** Anyone reading 7.5 s as
  "the watchdog threshold is 7.5 s" will get the arithmetic wrong.
- **does a 7.5 s stall mean bpfland decided badly?** The watchdog fires only after
  ≥ 5 s of continuous runnable-but-not-running, and sched_ext blames the scheduler
  that owns the task's DSQ (`:3862-3863`), so yes: a task got essentially no CPU
  for ≥ 5 s under bpfland. It is not a fairness opinion — it is a hard "no CPU for
  5 s" — and the kernel's response is by design the safe one: the message pair
  `sched_ext: BPF scheduler "…" disabled (runnable task stall)`
  (`scx_exit_reason()`, `:6436-6464`; printed at `:6585-6602`) is followed by
  reverting every task to the fair class (`:6605-6630`, and the documented
  contract `KRN:Documentation/scheduler/sched-ext.rst:63-65`: "Terminating the
  sched_ext scheduler program, triggering `SysRq-S`, or detection of any
  internal error including stalled runnable tasks aborts the BPF scheduler and
  reverts all tasks back to the fair-class scheduler"). So the failure mode is
  "back to CFS", not "wedged guest" — which is exactly why `scx.rs:11-13` never
  waits for or tears down its child.
  What the code *cannot* tell us is which of bpfland's decisions parked the task:
  a CPU-local insert is servable only by that CPU (which is why upstream flags
  `--local-pcpu` as stall-prone, `main.rs:129-130`), a per-CPU DSQ is drained
  only by its own CPU's `ops.dispatch`, and `keep_running()` will refill a
  long-slice task (`main.bpf.c:1001-1002`) rather than let it go.

## (3) Kernel gates: which flags need a kernel capability, and does cang's guest have it?

The program as a whole is gated on `CONFIG_SCHED_CLASS_EXT` + BTF; the *flags*
add nothing on top of that. Per-config, from `deps/libkrunfw/config-*` (cang's
local build copies `config-libkrunfw_x86_64-kvm` over `config-libkrunfw_x86_64`,
`nix/pkgs/libkrunfw.nix:145`):

| capability | x86_64 / x86_64-kvm / -lto / -kvm-lto | aarch64, riscv64, sev_x86_64, tdx_x86_64, windows_x86_64 |
|---|---|---|
| `CONFIG_SCHED_CLASS_EXT=y` | **y** (`config-libkrunfw_x86_64-kvm:139`, `config-libkrunfw_x86_64:139`, `…-kvm-lto:138`, `…-lto:138`) | **absent** — no line at all in those five files ⇒ `sched_ext` is not built ⇒ **no bpfland arm is possible on an aarch64/riscv64/SEV/TDX/Windows guest**; the guest reports `state=skipped reason=kernel-without-sched-ext` (`components/scx.rs:38,78,82-84`) |
| `CONFIG_DEBUG_INFO_BTF=y` (CO-RE, `/sys/kernel/btf/vmlinux`) | **y** (`config-libkrunfw_x86_64-kvm:3463`, `config-libkrunfw_x86_64:3463`, `…-kvm-lto:3467`, `…-lto:3467`) | absent |
| `CONFIG_BPF_SYSCALL=y` | y (all nine configs) | y |
| `CONFIG_BPF_JIT=y` | y (`config-libkrunfw_x86_64-kvm:123`, `…_x86_64:123`) | `# CONFIG_BPF_JIT is not set` (aarch64:105, riscv64:117, tdx:115) |
| `CONFIG_NUMA` | **not set** (`config-libkrunfw_x86_64-kvm:419`) | not set everywhere |
| `CONFIG_HZ` | **250** (`config-libkrunfw_x86_64-kvm:446`, `…-kvm-lto:443`) | 100 (aarch64:419, riscv64:385) |
| `CONFIG_SCHED_SMT`, `CONFIG_SCHED_MC` | y, y (`config-libkrunfw_x86_64-kvm:679,681`) | y |
| `CONFIG_CPU_FREQ` | **not set** (`config-libkrunfw_x86_64:569`, `…-kvm:569`) | not set |

The shipped firmware is a prebuilt release asset, `libkrunfw-x86_64-kvm-lto.tgz`
(`nix/pins.nix:273`), i.e. the same variant family as the `-kvm-lto` config; whether
the *published* asset was built from that exact file is not checkable in this
checkout (unavailable — it is built in the fork's own CI).

Per-flag consequences:

- **`--disable-numa`**: dead. `# CONFIG_NUMA is not set` means no
  `/sys/devices/system/node`; `Topology` then instantiates a single default node
  (`SCX:rust/scx_utils/src/topology.rs:394-401`), `nr_nodes > 1` is false and
  `numa_enabled` is already false (`main.rs:256`). It cannot be the arm.
- **`--primary-domain`, `--preferred-idle-scan`, `--disable-smt`**: need
  `bpf_cpumask`/idle-mask kfuncs and capability data, not kernel *config* — all
  present where `SCHED_CLASS_EXT` is (`KRN:kernel/sched/ext/idle.c:1107-1190`,
  `BTF_ID_FLAGS` lists at `:1578-1580`). Their quality depends on sysfs topology
  data the VM may report flatly (uniform `cpu_capacity`, no SMT siblings), which
  is unavailable without booting — so an arm must *read back* what bpfland logged
  ("SMT on/off", "NUMA nodes: N", "primary CPU domain = 0x…", `main.rs:253,272-277,444`)
  before it claims to have varied them. The guest's own log is
  `/run/cang/scx.log` (`components/scx.rs:32`).
- **`--local-pcpu`, `--sticky-tasks`, `--local-kthreads`, `--no-wake-sync`,
  `--slice-*`**: pure rodata arithmetic and DSQ choice — no kernel capability
  beyond the class itself. They are the only flags that can be arms on any guest
  that can load bpfland at all.
- **`--cpufreq` and `--idle-resume-us`** (not candidates, recorded so nobody
  re-adds them): `# CONFIG_CPU_FREQ is not set`, so `scx_bpf_cpuperf_set()`
  (`KRN:…/ext.c:10479-10490`) has no governor to talk to, and
  `update_cpu_idle_resume_latency` needs pm_qos files a VM need not have
  (`main.rs:285-297`). Inert.
- **The ops flags bpfland sets unconditionally** are all accepted by this kernel:
  `SCX_OPS_ENQ_EXITING`, `_ENQ_LAST`, `_ENQ_MIGRATION_DISABLED`,
  `_ALLOW_QUEUED_WAKEUP` and `_BUILTIN_IDLE_PER_NODE` (`main.rs:341-349`) appear in
  `SCX_OPS_ALL_FLAGS` (`KRN:kernel/sched/ext/internal.h:144-226`). Note what
  `ALLOW_QUEUED_WAKEUP` costs (`internal.h:179-193`): some wakeups skip
  `ops.select_cpu()` entirely and arrive at `ops.enqueue()` on the wakee's CPU,
  i.e. bpfland's direct-dispatch path is *not* taken for every wakeup even
  without any flag.

## What this settles for the candidate list

Derived only from the above; the arms still have to be run.

1. **No flag on this list can add wakeup preemption**, so no flag can beat the
   tick floor when every vCPU is busy. An arm built to cut p95 must either free a
   vCPU for placement or shorten the run length — and the shortest run length on
   offer is `--slice-us`, capped below by `CONFIG_HZ=250`'s 4 ms.
2. **The guest's `nice -20` is a live lever in the same direction** (86.68× slice
   *and* 86.68× deadline), applied by cang's own code
   (`crates/cang-guest-init/src/guest_init/runtime/priority.rs:11`), not by
   bpfland. If the campaign wants a cheaper p95, "the pump is nicest, and bpfland
   pays that in run length" is as much a candidate as any flag — and it is not a
   bpfland flag at all.
3. The flags with a plausible *positive* mechanism for the pump are
   `--primary-domain all`-shaped placement and nothing else; the flags with a
   *negative* mechanism are `--sticky-tasks` (pins the short-running waker),
   `--no-wake-sync` (removes the producer→consumer hand-off),
   `--local-kthreads` (upstream's own interactivity warning); `--disable-numa`
   is a guaranteed no-op; `--slice-us-lag` is a deadline lever, not a slice lever.
4. A stall reading of ~7.5 s is the watchdog's 5 s threshold seen at a 2.5 s
   sampling instant — do not let a campaign gate treat 7.5 s as its threshold, and
   do not read "disabled (runnable task stall)" as a wedge: the kernel has already
   returned every task to the fair class by the time the line is printed.

## Unavailable in this session

- The SMT and `cpu_capacity` topology the guest actually reports (needs a boot; it
  decides whether `--disable-smt`/`--preferred-idle-scan`/`--primary-domain
  auto` mean anything).
- The power profile `auto` resolves to in a cang guest (`fetch_power_profile`,
  `SCX:rust/scx_utils/src/autopower.rs:62-104`; `# CONFIG_CPU_FREQ is not set`
  makes the EPP path empty, so `Unknown → epp_to_cpumask(Powermode::Any)` = all
  CPUs, `main.rs:430-435`, is the expected resolution but was not observed).
- Whether the published `libkrunfw-x86_64-kvm-lto.tgz` bytes were built from
  `config-libkrunfw_x86_64-kvm-lto` (the fork's CI owns that).
- Anything about how these flags behave live: no VM was booted, by instruction.
