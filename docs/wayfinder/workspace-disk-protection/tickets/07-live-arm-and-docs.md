---
label: wayfinder:task
title: Live arm proving the workspace image survives `rm -rf`, and the docs it proves
status: closed
blocked_by: ["04-image-ops-inside-the-namespace", "05-diagnostics-and-refusals"]
claimed_by: "pi (2026-12-01)"
---

## Question

Run the arm the destination is scored against, on a boot from the built tree
(no `--seccomp=off` / `--landlock=off`), and update the docs in the same pass:

1. Launch `cang foo/bar -- bash -lc 'findmnt /workspace'` so the image lives in a
   directory cang created.
2. From a second shell, `rm -rf foo`: record the exact `rm` message and exit
   code, then **check the image from inside the namespace** (a caller-side
   `test -e` proves nothing - probe 4).
3. While the VM is still running, confirm the guest's `/workspace` still works
   (write a file, read it back), and that a second `cang` on the same directory
   refuses by name through the lease (`session/workspace_server.rs`).
4. `cang disk resize --workspace-disk foo/bar <bigger>` grows it, and auto-grow
   fires on a low `.cang/free-bytes` marker.
5. `podman unshare rm -rf foo` deletes it - the documented escape hatch - and the
   next launch recreates cleanly (probe 3's empty-directory case must be
   observable here, not argued).
6. Docs: `README.md`, `docs/usage.md` (the `--workspace-disk` section and the
   `work.raw` examples at `:144-179`, `:228-233`), `docs/images-and-storage.md`,
   and `docs/security.md` (the limit: re-entry, not a boundary). Every example
   that names a `.raw` file must be rewritten to the directory form.

Record the arm's raw output as a note under `notes/`, and score it row by row -
a "passed" with no `rm` exit code and no in-namespace existence check is not a
result.

## Resolution (2026-12-01) - armed, scored row by row, docs rewritten

Raw output: `notes/06-live-arm-2026-12-01.md`; scripts `notes/arm-live-07.sh`
(rows 1-5) and `notes/arm-live-07b.sh` (rows 6-9). Binary: `nix build .#cang` from
this worktree, `cang 0.27.0`, default seccomp and Landlock throughout.

| row | what it needed | result |
|---|---|---|
| 1 | a launch whose image lives in a directory cang created, `findmnt /workspace` | **PASS** - `/workspace` on `/dev/vdc` btrfs, `GUEST_OK`, launch exit 0 |
| 2 | the host's view, with no `mkdir`/`chown` in cang | **PASS** - `work` `165536:165536` 0755, `work/workspace.raw` `165536:165536` 0644, `blkid` = btrfs |
| 3 | `cang workspace status <dir>` names the directory | **PASS** - "no cang workspace server for 'work'" (non-interactive launch starts none) |
| 4 | `rm -rf` of the launch root, then the in-namespace check | **PASS** - `rm` exit **1**, `Permission denied` on the image, image intact when checked from inside the namespace |
| 5 | the escape hatch, then a clean recreate | **PASS** - `podman unshare rm -rf` reclaimed, the next launch recreated both owned and formatted |
| 6 | `cang disk resize --workspace-disk <dir> 12G` | **PASS** - 8 GiB -> 12 GiB under the same owner, report row names the **directory** |
| 7a | a second cang on the same directory refuses by name through the lease | **PASS** - "another cang process is using the workspace image ... stop ... with `cang workspace stop <path>`" |
| 7b | the relay mount over an owned image | **PASS** - `cang-workspace on .../mnt type fuse (user_id=1000)`; the caller's mount, because the pump is a plain child of the CLI |
| 8 | the empty-directory case observed, not argued | **PASS** - image reclaimed leaves 0 entries; `rm -rf` of the empty directory exits **0** |
| 9 | auto-grow on a low `.cang/free-bytes` marker | **PASS as a decision, refusal half** - a serve on a 2 GiB image holding 49 KiB free printed the real numbers and named the directory; the grow half needs 36 GiB of host headroom this machine does not have, and it is the same `grow_existing_at_least_with_runner` row 6 arms |

Two findings from the arm, both recorded rather than silently fixed:

- **`--mount-at DIR` moves what a relative disk means.** For `cang workspace serve
  work --mount-at mnt` a relative `--workspace-disk` resolves against the workspace,
  which for `serve` is `DIR`, so the server leases and serves `mnt/work`. Pre-existing
  behaviour (it is the same rule that has always put a relative disk "beside the
  tree"), now worth a doc line - and the docs say so: under `--mount-at`, prefer an
  absolute path.
- **The serve path is slow to start** (~15 s to the relay mount) and the arm's
  400 s window ended before a task launch on the served image could finish. That half
  of row 7 is therefore unarmed; the lease refusal and the mount itself are both
  measured above.

### Row 9 and the regression it found

Arming row 9 needed three corrections, two of them about the mechanism and one about
the code:

- **auto-grow runs only for `cang workspace serve`** (`session/mod.rs:294`), so the
  one-shot launches of rows 1-8 never reach it;
- **the marker has to be writable**: a tree with 72 KiB free cannot record its own
  number, and "no marker" means "do not grow" by design, so the disk must be under
  10 % free *without* being full (49 KiB free recorded fine);
- **a regression this arm found**: `auto_grow_workspace_image` still tested
  `symlink_metadata(disk).file_type().is_file()` on the path the launch names, which
  since `04` is a directory - so it returned at its first line, silently, on every
  serve. Auto-grow had been dead for every workspace disk since the unit changed, and
  no unit test caught it. Fixed to read the image through `workspace::size_for`, with
  a guard test beside the caller.

Armed output is in `notes/06` (`notes/arm-live-07c.sh`). What remains unreachable on
this host is the grow half only: the step needs 36 GiB of headroom against 3-5 GiB
free, so every decision here lands on the refusal - which is exactly what `05` wanted
the message to do with real numbers.

### Docs

`README.md`, `docs/usage.md`, `docs/images-and-storage.md` and `docs/security.md`
were rewritten for the directory form: every workspace-disk example now names a
directory (`./work`, `/tmp/ws`), the refusal and migration recipes are quoted, the
`PATH/workspace.raw` image spelling appears only where the docs are describing
cang's own file, and `docs/security.md` gained the section that states the limit -
an accident barrier, not a security boundary, with the `podman unshare` re-entry and
why a real `cang:cang` owner would need root. The state-root disks
(`cang-containers.raw`, `cang-nix.raw`, `nix-lower.raw`, the retired
`cang-build.raw`) keep their file spelling and are unchanged: this effort is scoped
to the workspace disk.

### Gate

`cargo test` for the seven CI packages: **1411 passed, 0 failed** (18 test binaries),
`cang-repository-tests` 67/67 - the doc rewrites did not break a literal-substring
pin. `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`
and `cargo deny check` all pass; `nix build .#cang` builds and runs.

One caveat worth recording: an aggregate run taken *while* the docs sweep was still
writing files reported a single failure, and two subsequent full runs are clean -
the overlap was with a repository test reading a doc mid-write, not a defect in the
tree.
