---
label: wayfinder:grilling
title: Which diagnostics and refusals survive the image becoming owner-only?
status: closed
blocked_by: ["03-what-the-path-contract-becomes"]
claimed_by: "pi (2026-12-01)"
---

## Question

Several messages and read-outs today assume the caller can open the image. Walk
each one and decide what it becomes, with the exact new text where it changes:

- `raw_btrfs.rs:272` - the too-small refusal tells the user to `truncate -s ...`,
  which cannot work on a file they cannot open. It must name `cang disk resize`.
- `raw_btrfs.rs:257` `validate_existing`'s size report, and
  `workspace_grow.rs:168` `validate_for_report` - both stat the image to print a
  size; say whether that stays a plain-`stat` read (only possible at 0755, per
  `02`) or moves into the namespace.
- `workspace_grow.rs:242` `grew_line` / `:260` `refused_line` - the auto-grow
  messages, including the host-headroom refusal, which must keep naming real
  numbers.
- `cang disk resize` (`disk_resize.rs:154`) - what it prints before, during and
  after a grow it cannot verify from the caller's side.
- `cang workspace status` / `cang ps` - do they touch the image at all, or only
  the lease and the per-task records?
- `--preserve-debug` and any post-mortem copy: does anything copy or read the
  image from the host after a guest dies?
- The trap in probe 4: the caller's `test -e` returns false for an intact image.
  Nothing cang prints may say "missing" for a path it merely could not reach -
  say which error (EACCES vs ENOENT) each message is keyed on.

## Resolution (2026-12-01)

Bob's three answers, each applied and pinned by a test:

1. **A cang-native action plus the escape hatch** in the two refusals whose advice
   the caller can no longer execute.
2. **No reclaim verb** - `cang workspace reclaim` is out of scope, and the map's
   Out-of-scope section says why.
3. **Key on `ENOENT`; surface anything else** - and never read an unreachable image
   as a missing one.

### The walk, item by item

| where | was | is |
|---|---|---|
| `validate_existing` too-small | `truncate -s <hint> <path>` - dead, the image is not the caller's | `cang disk resize --workspace-disk <dir> <hint>` |
| `validate_existing` not-btrfs | "point --workspace-disk at another file or delete it" | "at another directory, or reclaim this one with `podman unshare rm -rf <dir>`" |
| `validate_existing` size report | a plain `stat` of the image | unchanged - at `0755`/`0644` (`02`) a plain `stat` is valid, so no read joins the helper |
| `prepare_device` `--workspace-size` refusal | "pass --workspace-disk with an image path" | "with a directory to get an image cang creates and grows" |
| `workspace_grow::validate_for_report` | `symlink_metadata(path).len()` - **the directory's 4096** since `04` | `workspace::size_for` - the image's length (a real bug: every auto-grow decision was comparing a disk against an inode) |
| `grew_line` / `refused_line` | the unit + real numbers | unchanged, and `refused_line`'s remedy was already `cang disk resize --workspace-disk <dir> <size>` |
| `cang disk resize` messages | the *image* in the failure context and the report row | the directory the caller typed, and `workspace_rerun_command` already prints it |
| `cang workspace status` / `cang ps` | record, lease, mountpoint, per-task records - no image | unchanged, and it prints the path the user gave |
| `--preserve-debug` / post-mortem | the task dir only; nothing copies or reads the workspace image | unchanged |
| `cang nix gc`'s hint | "for example `cang nix gc --workspace-disk work.raw`" | "the same directory the launch named, for example `cang nix gc --workspace-disk work`" |

### The missing-versus-unreachable rule, in one place

`size_for` now answers the creation size for exactly two errors - `ENOENT` (a
directory with no image yet, which is the ordinary pre-launch state) and `ENOTDIR`
(a regular file where a directory belongs, which is the old spelling and is refused
by `prepare`) - and **surfaces everything else**, with the path. `unit_dir` and
`inspect_existing_regular_file` already keyed on `NotFound`; `size_for` was the one
place that swallowed any error into "no image". The new test
`a_size_read_out_never_calls_an_unreachable_image_missing` builds the trap on
purpose: `chmod 000` on the directory, then asserts the read-out fails with
"failed to inspect" instead of answering the creation size.

With `02`'s modes that trap is unreachable from the CLI for a healthy image; the
rule exists so a later mode change cannot resurrect it.

### The reclaim verb, ruled out

Recorded in the map's Out of scope: a `cang workspace reclaim` would be exactly the
accidental-delete surface this effort exists to remove, one keystroke away from a
lost disk. `podman unshare rm -rf <dir>` stays a documented escape hatch, printed
only by the refusal that needs it.

### Gate

`cargo fmt --check` PASS, `cargo clippy --all-targets --all-features -- -D warnings`
PASS, **1409 tests, 0 failed** across the seven CI packages, `cargo deny check` all
ok. Crate tests 26 (was 25), `cang` lib 804 (was 803).
