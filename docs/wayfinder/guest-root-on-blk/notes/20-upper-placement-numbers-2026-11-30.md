# The numbers behind a `/nix` on the share upper versus a workspace one, 2026-11-30

One boot per arm, one sample each, `/proc/uptime` clock (validated in-guest against
a one-second sleep, after a `date +%s%N` run that produced sane nanoseconds), and
**incompressible** payloads (`/dev/urandom`) because the campaign filesystem
compresses and a 256 MB run of zeros measures the compressor, not the transport.

- **A** no workspace disk: upper `/cang-share/nix-upper/upper` (**fuse**), lower
  `/run/cang/nix-lower` (btrfs on `/dev/vdc`, ro).
- **B** `--workspace-disk`: upper
  `/workspace/.cang/nix/<generation>/upper` (**btrfs**), lower on `/dev/vdd`.

| measurement | A: upper on the share | B: upper on the workspace disk |
|---|---|---|
| copy-up of a **167.6 MB** lower file (`chmod u+w`, upper absent before, full size after) | **5.61 s** (~30 MB/s) | **15.71 s** (~10.7 MB/s) |
| write **512 MB** incompressible into `/nix/store`, `conv=fsync` | **5.21 s = 98.3 MB/s** | **10.67 s = 48.0 MB/s** |
| read 167 MB from the **block lower** (guest page cache dropped) | **0.10 s** | **8.73 s** |
| read the same 167 MB from the **upper** | **0.05 s** | **0.44 s** |
| `nix build` producing a **256 MiB** incompressible output | **39.14 s** | **12.23 s** |
| `nix develop` on a real `pkgs.mkShell` (nixpkgs from GitHub, `hello`) | **`Hello, world!`, rc 0** | **`Hello, world!`, rc 0** (98.86 s including the nixpkgs and shell closure fetch) |

## What this settles

- **The store's writes are not the share's problem.** A raw 512 MB write through
  `/nix/store` is **2x faster** with the upper on the share (98 vs 48 MB/s) and
  copy-up is **2.8x faster** (5.6 vs 15.7 s). The workspace-disk upper pays real
  COW writes into a raw image on the same disk as the lower; the share upper lands
  in the host's page cache and flushes at the host filesystem's speed.
- **`nix develop` works on both**, against a genuine `mkShell` rather than the
  hand-rolled derivation note 19 used - so the earlier `probe-tool: not found` was
  the fixture's missing `buildInputs`, as suspected.
- The 39 s versus 12 s build is **not** explained by write throughput, because the
  writes point the other way. It is a single sample per arm and the two boots did
  not start from the same host cache state (A's lower read was 0.10 s, B's 8.73 s
  for the same 167 MB). Treat the build ratio as **unexplained**, not as a loss for
  the share upper.

## What is still open

- **Replicates with a controlled host cache.** Every number here is one sample, and
  the read rows prove the two boots saw very different cache states. A real
  comparison needs N boots per arm with the host page cache dropped before each
  measurement, not a single pair.
- **Why the build differs.** The obvious candidates are nix's post-build hashing
  (which reads the output back through the upper) and the daemon's chroot, but
  nothing here separates them. That is a measurement to design, not a conclusion to
  draw.
- **Real workloads.** No `cargo build` in the guest, so the numbers above are the
  transport, not a compiler's behaviour on it.
