# A workspace disk image inside a directory cang owns

Status: accepted and **implemented** (2026-12-01). `--workspace-disk PATH` names a
**directory**; cang creates it inside its keep-id user namespace and keeps exactly
one image in it, `PATH/workspace.raw`. A path to a regular file is refused with the
move printed. Nothing else about the disk changed: it is still a btrfs filesystem
in a sparse host file, attached to the guest over virtio-blk, and still grown by
`cang disk resize` or by the auto-grow rule.

What the directory buys is the thing cang could not buy before: a `rm -rf` of the
tree around the disk now stops at that directory with `Permission denied` and leaves
the image alone, because the directory and the image are owned by the caller's
**first subordinate uid/gid** rather than by the caller. cang never `chown`s anything
to get there - the same keep-id namespace that already runs the VM worker creates
them, so ownership is a consequence of *who ran the code*.

The protection is deliberately an **accident barrier, not a security boundary**.
The same user re-enters that mapping with `cang unshare -- rm -rf PATH`, which is also
the only reclaim cang offers (there is no `cang workspace delete`), and the ids are
host-local by construction.

## Context

A workspace disk was one file the user named (`cang ./work.raw`), created and
written by the CLI process as the invoking user. Nothing stopped the obvious
accident: `rm -rf` of the directory the image sat in took the image with it, and an
image is a whole tree - sources, `target/`, the cargo home, magic-context's store, the
writable `/nix` upper.

Four candidates were measured or priced before this decision
(`docs/wayfinder/workspace-disk-protection/notes/01-ownership-vs-directory-probe-2026-12-01.md`):

- **chown the image file.** Buys nothing. A file owned by another id inside a
  directory the caller owns is still unlinkable: `rm` exits 0 and the file is gone.
  `rm` needs write on the *parent*, not on the entry.
- **`chattr +i` on the image.** Needs `CAP_LINUX_IMMUTABLE` (root), and cang could
  not write the image while the flag is set on it.
- **A real `cang:cang` owner.** A genuine boundary would need a user and group to
  exist, which needs root once, and then cang running as that uid - crossing the
  launch directory, `~/.pi`, `~/.cargo` and every forwarded socket (X11, pipewire,
  ssh agent). It is a service model, not a flag. An unprivileged namespace cannot
  borrow a uid it was not given: `newuidmap` grants only the caller's own uid plus
  `/etc/subuid`.
- **A directory owned by another id.** Measured as the one that works: a directory
  owned by the subordinate id with a child inside survives `rm -rf` at mode `0700`
  **and** at `0755` (the caller never has write on it), `mv` of it fails (rename
  needs write on the directory for its `..` entry), and `cang unshare -- rm -rf`
  removes it. An *empty* such directory is removable - `rmdir` needs only write on
  the parent - which is the one hole, and it is measured rather than argued
  (`notes/06-live-arm-2026-12-01.md`, row 8).

Where the protection comes from is the namespace cang already had. The VM worker
has run inside a keep-id user namespace since before this effort
(`runtime/session/supervisor/identity.rs`: `--map-users`/`--map-groups`,
`--setuid 0`, `--keep-caps`), and only the VM step was wrapped
(`runtime/maintenance/namespace.rs`). Wrapping the *disk* operations instead of the
whole CLI was forced by two measurements of that namespace:

- `getuid()` inside it is **0**, so a re-exec'd CLI would derive `/tmp/cang-0` for
  its attach sockets while a plain `cang attach` looks in `/tmp/cang-1000`;
- every directory the CLI creates (the state root, per-task dirs) would become the
  subordinate id's and unreadable from a plain invocation - one-sidedly, because
  the namespace side holds `CAP_DAC_OVERRIDE` over mapped ids and the caller never
  does.

## Decision

**The unit is a directory, the image inside it is `PATH/workspace.raw`, and the
mutating operations run as the id the keep-id namespace maps.**

- Every entry point names the directory: the bare positional, `--workspace-disk`,
  `cang workspace serve|init|stop|status`, `cang disk resize --workspace-disk`,
  `cang nix gc --workspace-disk`. A block device stays accepted unchanged.
- One `internal` child per operation -
  `<cang> internal workspace-disk-op <prepare|grow> <path> [bytes] [--format]` -
  wrapped by `namespace::wrap` and answering with one stdout line
  (`workspace-disk <created|reused> <bytes>`). Reads and the validate-only commands
  (`nix gc`, `disk resize`) stay in the CLI, because the modes make them valid.
- Modes are `0755` for the directory and `0644` for the image, both set explicitly
  (the image so a stray `umask` cannot make `blkid` report no filesystem for a
  healthy image). `0700` protects identically and hides every read-out; `0750` is
  `0700` for any caller whose gid is not the mapping's.
- A refused path says what to do: a regular file gets the move
  (`mkdir bar; mv work.raw bar/workspace.raw; cang unshare -- chown -R 1:1 bar`), a
  directory owned by another subordinate id gets `cang unshare -- chown -R 1:1 PATH`,
  one owned by an id this machine cannot see gets
  `sudo chown -R <subuid-start>:<subgid-start> PATH`.
- There is no delete path for a workspace image. The reclaim is
  `cang unshare -- rm -rf PATH` and it is documented, not offered as a verb.

## Consequences

- **Scripts that name a file stop working**, by design: `cang work.raw` is refused
  with the three-line recipe above, and the image it points at is untouched. The
  migration moves the image rather than copying it, so it costs nothing but the
  `chown`.
- **Diagnostics that assume an openable image lose meaning**: everything that
  printed "extend it with `truncate -s`" or "delete it" now names `cang disk resize
  --workspace-disk PATH` or the `cang unshare` reclaim, and a size read-out
  distinguishes "no image here" (`ENOENT`, `ENOTDIR`) from "cannot reach it".
- **The image is host-local.** A caller-side `cp`/`rsync` is impossible; the move
  recipe is `cang unshare -- cp -a` on both sides, and the destination either shares
  the ids or needs the drift remedy. `cang disk export` was considered and left out
  of this decision.
- **An empty directory is removable.** A failed `mkfs` removes the image and leaves
  the directory empty, and that directory can be deleted by the caller. Nothing is
  lost (it holds no image) and the next launch fills it, so no keeper file is
  created - which also keeps "an empty directory is cang's to fill" true for the
  launch and for `workspace_seed`.
- **The ids are not stable**: `/etc/subuid` can be reassigned, and a machine
  without a subordinate range cannot own a workspace disk at all (that fails with
  a message naming `/etc/subuid`, and a block device is the path that needs no
  range).
- **The relay mount is unaffected.** The pump is a plain child of the CLI, so the
  host's view of the launch directory keeps the caller's uid while the image it
  mirrors from is the subordinate id's (`notes/06`, row 7b).

## Evidence

- `docs/wayfinder/workspace-disk-protection/notes/01-ownership-vs-directory-probe-2026-12-01.md`
  - what stops `rm`, measured: the file, the directory, 0700 vs 0755, an empty
  directory, `mv`, and the `cang unshare` re-entry.
- `.../notes/02-path-contract-recipe-2026-12-01.md` - the migration recipe executed
  as the refusal prints it, and why the `mv` precedes the `chown`.
- `.../notes/03-namespace-seam-arm-2026-12-01.md` and `.../notes/06-live-arm-2026-12-01.md`
  - the seam armed on the child, then the whole thing armed from a real boot: a
  completed launch, the ownership, `rm -rf` exiting 1, the in-namespace check, the
  escape hatch, the resize, and the empty-directory case.
- `.../notes/04-mode-variants-probe-2026-12-01.md` - the six mode combinations.
- `.../notes/05-id-drift-arm-2026-12-01.md` - a drifted owner and the remedy that
  reaches it.

The path contract, the seam's protocol and every refusal are written out in
`docs/design/2026-12-01-cang-workspace-disk-directory-design.md`; the user-facing
side is `docs/usage.md`'s "A workspace on its own disk" and `docs/security.md`'s
"The workspace disk directory".
