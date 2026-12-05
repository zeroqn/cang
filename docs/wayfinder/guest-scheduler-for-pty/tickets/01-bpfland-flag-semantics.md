---
label: wayfinder:research
title: What do bpfland 1.1.4's flags actually do to a wakeup-latency-sensitive producer/consumer?
status: resolved
blocked_by: []
claimed_by: "pi (agent subagent, 2026-12-05)"
---

## Question

`scx_bpfland` is started with no flags, so every candidate in
[02](02-candidate-flag-set.md) is a guess until the pinned version's own source
says what each flag does. Resolve, from the **pinned** artifacts rather than from
documentation of some later release:

- **`scx_full-1.1.4`** (`/nix/store/*-scx_full-1.1.4`): for each of `--slice-us`,
  `--slice-min-us`, `--slice-us-lag`, `--no-wake-sync`, `--local-pcpu`,
  `--sticky-tasks`, `--primary-domain`, `--preferred-idle-scan`, `--disable-smt`,
  read the BPF and user-space code (`scheds/rust/scx_bpfland/src/bpf/main.bpf.c`
  and `main.rs`) and answer: what exactly does the default value do to (a) a task
  that wakes on a socket/pipe every few hundred microseconds - the pump's shape -
  and (b) a CPU-bound task that runs for a full slice - the payload's shape?
  Which flags change the *wakeup* path versus only the *slice* path?
- **nice/priority**: does bpfland honour `nice` (`-20` on the pump and input
  threads, `runtime/priority.rs:11`), ignore it, or derive priority from wakeup
  statistics instead? If it ignores nice, the guest's existing `-20` does nothing
  under bpfland and [04](../MAP.md) must not credit it.
- **The stall watchdog**: at the pinned kernel (`linux-7.3.5`), what triggers
  `sched_ext: ... disabled (runnable task stall)` - which condition, which
  threshold, is it configurable, and what does it sample? The kernel source
  tarball cited by the sibling map was GC'd from this store; realise the
  pinned source (`nix-store -r /nix/store/hl08ai9hx5b7nylv456mqk3s7aria6lm-linux-7.3.5.tar.xz.drv`
  or the equivalent) and cite `kernel/sched/ext.c` and
  `Documentation/scheduler/sched-ext.rst` by line. State whether a
  stall-at-7.5-s message means bpfland made a bad decision or the kernel's
  watchdog simply fired on a long starvation.
- **Which flags the pinned *kernel* even accepts**: bpfland's BPF part needs
  kernel features (CO-RE fields, ops flags). Name any flag whose code path
  depends on a kernel capability the cang defconfig lacks, so the candidate list
  does not propose an arm that cannot load.

Deliver `notes/01-bpfland-flag-semantics.md` with a per-flag table (flag, default,
what it changes, expected effect on the pump, expected effect on the payload,
risk) plus the watchdog answer, every claim cited `file:line`. Do not run a VM.

## Resolution

Answered, in [notes/01-bpfland-flag-semantics.md](../notes/01-bpfland-flag-semantics.md)
(per-flag table + the three sections, every claim cited by line).

- **`nice` is honoured, hard, through `p->scx.weight`** (nice −20 → 8668, nice 0 →
  100, `KRN:kernel/sched/ext/ext.c:4048-4053`), scaled by a divisor of 100 rather
  than 1024 (`SCX:scheds/include/scx/common.bpf.h:987-998`, alias in the note), so the guest's
  existing `-20` multiplies the pump's slice by **86.68×** (1 ms → 86.7 ms) as well
  as its vtime priority. [04](04-curated-set-vs-fair-class.md) must count that
  slice inflation as a cost, not just the priority as a win.
- **None of the eleven flags adds wakeup preemption.** bpfland kicks only idle CPUs
  (`bpf/main.bpf.c:913,930`, `ext.c:9792-9807`) and the only `SCX_KICK_PREEMPT` is
  in the off-by-default throttle timer, so on a busy vCPU a woken pump thread
  waits for the running task's slice to be tested at the tick —
  `CONFIG_HZ=250`, i.e. a 4 ms floor.
- **The 7.5 s stall is the kernel watchdog, and its threshold is 5 s.**
  `.timeout_ms = STARVATION_MS` (5000) at `bpf/main.bpf.c:1408`, sampled every
  half timeout (`ext.c:6482-6497`), reported as `p->comm failed to run for
  N.NNNs` (`ext.c:3853-3868`) ⇒ 7.516 s is the sampling instant at the top edge
  of the 5.0–7.5 s window, not a threshold.
- **Three effective defaults are not what the BPF C says**: `sticky_tasks`,
  `local_pcpu`, `local_kthreads` are `= true` in `main.bpf.c:70,80,91` but
  `main.rs:312-314,338` overwrite them to false at load.
- **Kernel gates**: bpfland can only load where `CONFIG_SCHED_CLASS_EXT=y` +
  `CONFIG_DEBUG_INFO_BTF=y`, which is the x86_64 config family only (not
  aarch64/riscv64/SEV/TDX/Windows); `CONFIG_NUMA` is unset, so `--disable-numa`
  is a no-op in cang's guest.
