# cang's workspace disk: a directory cang owns

Design note for ADR 0011 (`docs/adr/0011-workspace-disk-in-a-directory-cang-owns.md`).
Written after the code and its arm, so it states what ships.

## The path contract

Every entry point names a **directory**:

| invocation | `PATH` | the image |
|---|---|---|
| `cang PATH` (bare positional) | directory | `PATH/workspace.raw` |
| `cang --workspace-disk PATH` | directory | `PATH/workspace.raw` |
| `cang workspace serve\|init\|stop\|status PATH` | directory | `PATH/workspace.raw` |
| `cang disk resize --workspace-disk PATH SIZE` | directory | `PATH/workspace.raw` |
| `cang nix gc --workspace-disk PATH` | directory | `PATH/workspace.raw` |
| `--workspace-disk /dev/sdX` | block device | the device, unchanged |

- `IMAGE_FILE_NAME = "workspace.raw"` and `image_path(unit)` live in
  `crates/cang-workspace-disk`; `WorkspaceDisk` carries **both** paths (`unit` - the
  directory the caller typed - and `path` - the image), so no caller derives one
  from the other and every message can name what the user wrote.
- A relative path resolves against the launch directory. With
  `cang workspace serve <dir> --mount-at DIR` the workspace *is* `DIR`, so a relative
  disk lands under it: prefer an absolute path there.
- Creation belongs to the launch. `cang disk resize` and `cang nix gc` validate only
  (`unit_dir(unit, false)`), and a missing image is refused with
  "no cang workspace disk at ..." rather than created.

## Refusals, and which errno they key on

| state of `PATH` | answer |
|---|---|
| missing | create it (`0755`) and then the image |
| an existing empty directory owned by cang's id | fill it (the failed-`mkfs` state) |
| a directory owned by the caller's own uid | refuse: that is their tree, cang does not take it over |
| a symlink | refuse by name |
| missing image inside the directory, for `resize`/`gc` | "no cang workspace disk at ..." (`ENOENT`/`ENOTDIR` only) |
| unreadable, any other errno | surface the errno with the path - never "missing" |
| a regular file | refuse with the move recipe |

## Which operations run inside the namespace

One child per operation, `<cang> internal workspace-disk-op <prepare|grow> PATH
[bytes] [--format]`, through `namespace::wrap`
(`--user --mount --fork --kill-child --propagation private --map-users
--map-groups --setuid 0 --keep-caps`), answering with the single line
`workspace-disk <created|reused> <bytes>` on stdout:

| operation | where it runs |
|---|---|
| create the directory, create the image, `set_len`, `chmod`, `mkfs.btrfs` | namespace |
| the failed-`mkfs` cleanup | namespace |
| grow (`set_len`, driven by `disk resize` and by auto-grow) | namespace |
| `symlink_metadata`, `blkid`, size read-outs | plain CLI - valid at `0755`/`0644` |
| `nix gc` and `disk resize` validation | plain CLI |
| block devices | plain CLI - a device's owner is not in the mapping |

The caller stays the invoking user: the attach sockets (`/tmp/cang-<uid>`), the
state root, the per-task directories and the relay mount all keep their identity,
which is why the seam is per-operation rather than a re-exec of the launch.

## Modes

`UNIT_DIR_MODE = 0o755`, `IMAGE_FILE_MODE = 0o644`, the image set with
`fs::set_permissions` immediately after creation so `umask` cannot change what the
file behaves like. The protection is the directory's write bit; the mode only
decides what the caller can read (`notes/04`).

## Owner drift

The child classifies the directory's uid against `/proc/self/uid_map`:

| verdict | meaning | remedy |
|---|---|---|
| `Ours` | reads as `0` inside the namespace | none |
| `CallerOwned` | the identity range: the caller's own uid | the crate's refusal (their tree) |
| `Subordinate` | another id in the map | `cang unshare -- chown -R 1:1 PATH` |
| `Unmapped` | not in any range, or the overflow id `65534` | `sudo chown -R <subuid-start>:<subgid-start> PATH` |
| `NoNamespace` | the initial map: no inner id to compare | none - the crate rules |

Without a subordinate range at all, the first mutation fails with a message naming
`/etc/subuid` and the `usermod --add-subuids` fix.

## What is deliberately absent

- No delete path and no `cang workspace reclaim` (`03`, `05`): the reclaim is
  `cang unshare -- rm -rf PATH`.
- No adopt or export verb (`06`): the image is host-local, and the move recipe is
  `cang unshare -- cp -a`.
- No real `cang:cang` owner (ADR 0011): that needs root and cang running as that uid.
- No keeper file for the empty-directory window (`02`): it holds no image.
