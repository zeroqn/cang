---
label: wayfinder:grilling
title: Which flag candidates get arms, in what order, and what is the stop rule?
status: closed
blocked_by: ["01-bpfland-flag-semantics"]
claimed_by: ""
---

## Question

**[01](01-bpfland-flag-semantics.md) landed, [03](03-transport-or-payload-attribution.md)
removed the premise, and [note 07](../notes/07-performance-profile-is-a-no-op.md) has
since removed the placement family entirely.**
Per [note 01](../notes/01-bpfland-flag-semantics.md): **no flag on the list adds
wakeup preemption** (bpfland only `SCX_KICK_IDLE`; the one `SCX_KICK_PREEMPT` sits
in the off-by-default throttle timer), slice expiry is tested at `task_tick_scx`
with `CONFIG_HZ=250`, so **`--slice-us` shorter than 4000 buys nothing**, `--disable-numa`
is a guaranteed no-op in a guest with `# CONFIG_NUMA is not set`, `--slice-us-lag`
moves only a deadline, and the flags whose help text warns of stalls or latency
risk (`--local-pcpu`, `--local-kthreads`, `--sticky-tasks`, `--no-wake-sync`) all
have a *negative* mechanism for this path. What is left with a plausible positive
mechanism is placement-shaped: **`--primary-domain all`** (stop deprioritising the
long tail until saturation) - and nothing else.

So this ticket decides, with bob, three things rather than ten:

- **`--primary-domain performance` was asked about and answered: it is a no-op.**
  One boot showed `auto`, `performance`, `powersave` and `all` all resolve to
  `primary CPU domain = 0x3ffffff`, bit-identical, because the guest reports a
  uniform `cpu_capacity=1024`, no core types and no EPP files
  ([note 07](../notes/07-performance-profile-is-a-no-op.md)). So it cannot change
  a scheduling decision, let alone a freeze, and it needs no arm.
- **Is bpfland even working?** Verified: `state=enabled`, **`switch_all=1`**,
  `nr_rejected=0`, and with exactly three busy loops `tasks -> r: 4/26` - the loops
  plus the shell, tracked and dispatched by bpfland itself. The `state=disabled` a
  guest shows after the process exits is the designed unregister path. What is
  degenerate is the *topology* (SMT off, one NUMA node, one domain, uniform capacity,
  no EPP), which is why no flag has signal
  ([note 08](../notes/08-verifying-the-scheduler-is-live.md)).
- **Is the flag campaign worth its boots at all?** 03 found **no starvation to
  remove** (pump runnable-wait 0.3 % vs 0.5 %, writers 0.1 %) and only 3 % between
  the arms in a matched pair, where the campaign's mean said 15 %. So the options
  are: run `--primary-domain all` (plus one `--preferred-idle-scan` arm) to see
  whether *placement* moves anything that exists, or record "no flag set is a
  candidate" and go straight to [06](06-ship-decision.md) - whose first question
  is now whether the 15 % premise survives a paired longer campaign at
  all.
- **Does the `nice` lever enter the campaign?** 01 calls `INTERACTIVE_NICE`
  (`runtime/priority.rs:11`) "the cheapest untried lever" and notes the pump's
  `-20` already scales its slice 86.68x. Whether to move the *workload's* nice up
  instead is a guest-init change, not a scheduler flag - in scope here, but its
  arms spend from the same budget.
- **The stop rule and the budget**: the map allocated 16 boots to
  [04](04-curated-set-vs-fair-class.md) when a list was imagined; with two flags
  and one nice variant that is **8 boots** (interleaved, two per arm), and the
  rest returns to [05](05-freeze-and-sched-ext-correlation.md)'s freeze rate.

The answer records the decided candidate set (possibly empty), the refused flags
with 01's reason for each, and the stop rule - so [04](04-curated-set-vs-fair-class.md)
runs without re-deciding anything.

## Resolution

**No bpfland flag set is a candidate for the PTY path.** The candidate list collapsed
to nothing, each reason established by evidence rather than preference:

- **`--primary-domain performance` (the "performance profile") is a no-op here.** One
  boot showed `auto`, `performance`, `powersave` and `all` all resolve to
  `primary CPU domain = 0x3ffffff`, bit-identical, because the guest reports uniform
  `cpu_capacity=1024`, no `core_type` and no EPP files
  ([note 07](../notes/07-performance-profile-is-a-no-op.md)).
- **The rest of the placement family falls with it**: `--preferred-idle-scan` needs
  ranked cores that do not exist, `--disable-smt` is redundant with `SMT off`,
  `--disable-numa` is dead in a single-node guest, `-f/--cpufreq` has no governor to
  drive ([note 01](../notes/01-bpfland-flag-semantics.md)).
- **The flags with a positive-looking mechanism have none**: `--slice-us` below 4000 is
  unenforceable at `CONFIG_HZ=250`, and no flag adds wakeup preemption (note 01).
- **There is nothing to fix**: no thread on the path is runnable-starved (pump 0.3 %,
  writers 0.1 %, `run_delay` 0.00), and bpfland is demonstrably in control
  (`switch_all=1`, `tasks -> r: 4/26` with three busy loops)
  ([notes 02](../notes/02-transport-or-payload-attribution.md),
  [08](../notes/08-verifying-the-scheduler-is-live.md)).
- **The one non-flag lever** - `INTERACTIVE_NICE`, already `-20` and honoured through
  `p->scx.weight` - is not a scheduler change and is already set.

Every flag above was refused before any boot, so the campaign had nothing to run.
0 boots.
