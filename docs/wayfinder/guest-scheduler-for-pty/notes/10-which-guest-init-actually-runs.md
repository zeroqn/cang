---
label: wayfinder:note
ticket: 05-freeze-and-sched-ext-correlation
---

# Is the right cang-guest-init running? Verified by hash inside the guest - and the three failed boots explained

Asked directly, so answered directly. Two checks, no inference from log lines.

## 1. `--guest-init` really is the binary that runs

`--guest-init` is an **override mount**, not an exec path: cang execs the image's own
`/nix/store/<image>/bin/cang-guest-init` and bind-mounts the passed binary over it
(`resolve_guest_init_with_entrypoint`, `rootfs/guest_init.rs:17-37`). So the launch
log naming the *image's* store path is correct and says nothing about which bytes
run - which is exactly why a log line cannot answer this question.

The answer comes from inside the guest: `sha256sum` the exec path.

| `--guest-init` passed | hash the guest reports at the exec path |
|---|---|
| `pklda6ia` (current source, `c5baa551`) | **`c5baa5510286e5bd…`** |
| `xcqs7grc` (image's own, `1fc4d4af`) | **`1fc4d4af806f13b9…`** |

Both match the host-side binary exactly. **The override works, and we have been
running the binary we passed.** Also: `c5baa551` is byte-identical to `pklda6ia`,
i.e. the "unknown" `i9anvhnx` was simply the current source's guest-init built
earlier - not a stale or foreign binary.

## 2. So why did three boots die in ~3 s?

Not the binary: the same `cang` + same `pklda6ia` + same image boots fine with a
trivial payload (`HELLO-FROM-PAYLOAD`). The cause was **its own predecessor**: those
three boots ran immediately after ten boots the *old* detector had labelled `FROZE`
at +2 s, and the arm keeps a task directory as evidence when a stall is scored. Ten
retained rootfs snapshots = **109 GB across 13 directories** on a 150 GB filesystem,
and each VM asks for 13 GB of the host's 16 GB. Resource exhaustion, in other words,
caused by a false positive - and the failure mode it produced (`task=<unknown>`,
4 KB captured, empty kernel console) looked like a boot defect rather than a
resource one.

The disk is reclaimed (`/home/dev/disp/cang/ws/tasks` back to 0, 49 GB free).

## What to keep

- **Never answer "which binary ran?" from a log line**: the override mount makes the
  logged path the *image's*. Hash the file at the exec path from inside the guest.
- **A false stall verdict is expensive twice**: it hardens into a conclusion *and*
  it retains ~8.4 GB per boot, which then poisons the next three boots. The
  `--arm-after` fix removes that path; a resource constraint in the arm
  (free-space/VM-worker check before booting) would remove the second.
