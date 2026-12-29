# cang 舱

`cang` (舱, "cabin") is a Rust CLI that launches a direct-libkrun microVM task
environment from an OCI image. It mounts the current working directory at
`/workspace`, prepares persistent cache disks for `/nix` and rootless container
storage, and enters the guest through the `cang-guest-init` bootstrap binary.

Cang owns only the direct-libkrun microVM runtime: the host run path and host
image source use no host container-build or container-runtime tooling. Cang
resolves and pulls OCI images through its own shared image store and extracts
rootfs layers with cang's own OCI layer extractor; the guest environment still provides rootless
Podman tooling for development.

---

## Prerequisites

- Linux with KVM available to the user running `cang`.
- `btrfs`, `mkfs.btrfs`, and `blkid` on the host for btrfs-snapshot task-rootfs
  materialization, persistent raw-image creation, and reuse validation
  (`btrfs-progs` + `util-linux`; included in `nix develop` and the Nix
  `.#cang` helper dir). Image extraction, ownership rewrite, and btrfs
  subvolume create/snapshot/delete run in cang's own keep-id user namespace.
  Rootless btrfs-snapshot cleanup also requires the
  backing btrfs mount to allow user-owned subvolume removal; add
  `user_subvol_rm_allowed` to that mount's options when using this fast path.
  The same tools build the read-only `/nix` lower image
  (`mkfs.btrfs --rootdir --reflink --shrink`) that launches use by default:
  cached under `<state>/cang/microvm/images/btrfs-snapshots/nix-lower/` at
  ~12 GiB, built on the first launch of each image generation, ~512 MiB of free
  space required up front. Which `/nix` a launch gets follows its workspace and
  nothing else: **a `--workspace-disk` launch serves `/nix` from that read-only
  block lower, with the writable layer in the workspace tree**
  (`/workspace/.cang/nix/<digest-key>/`, one btrfs subvolume per image generation
  whose `upper`/`work` are plain children - seeded by the guest after it mounts
  the disk, cloned by snapshot on an image move), and the guest's overlay is then
  the *only* `/nix` mount; a launch without a workspace disk keeps the
  host-composed overlay over virtio-fs. There is no `/nix` flag to set, and
  `tools/nix-lower-cang-smoke` is the gate (see
  [images and storage](docs/images-and-storage.md)).
- **the guest's root is a read-only btrfs image on virtio-blk**, not a share:
  libkrun's init mounts it, composes overlayfs over a tmpfs upper of a quarter of
  `--mem` and pivots, so `/` costs no FUSE round trip per lookup (2-8x on a cold
  metadata walk) and a task's root writes are RAM. The image is keyed by the
  image digest, built once beside the task state, and shared by concurrent
  guests. `--no-block-root` (or `[root] block = false`) boots the older
  single-virtio-fs-export root; a root image that cannot be built fails the
  launch rather than falling back (see
  [usage](docs/usage.md#the-guest-root) and
  [images and storage](docs/images-and-storage.md)).
- `libkrun` at build time, not at runtime. `cang` links libkrun's Rust API
  (`crates/cang-libkrun`, compiled from the `libkrun-src` flake input grafted
  into `deps/libkrun` by cang's own toolchain), so libkrun is part of the binary
  and no `libkrun.so` is loaded:
  there is no `CANG_LIBKRUN_LIBRARY` override and no `$out/lib/cang` libkrun
  lookup. The firmware (`libkrunfw.so.5`) is still opened by soname - by libkrun
  itself - and the Nix `.#cang` binary carries an `$ORIGIN/../lib/cang` rpath
  where the package places it; source builds need that directory on
  `LD_LIBRARY_PATH` (the `nix develop` shell sets it).
- `pasta`/`passt` for host-alias networking in both default passt and opt-in
  `--tsi` mode; included in the Nix `.#cang` helper dir, `.#cang-prebuilt`,
  and `nix develop` environments.
- `relay-pump`, the host half of the workspace reverse share that a
  `--workspace-disk` launch and `cang workspace serve` mount through, in the same
  `.#cang` helper dir. It is a cang binary, so a release publishes it as its own
  neutral asset (`cang-relay-pump-<arch>-unknown-linux-gnu`) and
  `.#cang-prebuilt` fetches it next to the `cang` ELF instead of compiling it
  from this tree. The mount also needs the setuid `fusermount3` helper. On NixOS
  26.11 and later `programs.fuse` is opt-in, so enable
  `programs.fuse.enable = true` or import `cang.nixosModules.default`; a store
  package dependency cannot provide the setuid wrapper.
- Optional `cang --pulse=tcp:IP:PORT` audio requires a host Pulse-compatible
  TCP listener, typically provided by `pipewire-pulse`. Cang exports the
  endpoint to guest PulseAudio-compatible clients but does not configure or
  start the host service.
- `cang --gpu=drm` exposes a Venus Vulkan device to the guest through the
  libkrun virtio-GPU DRM node. A standalone `virgl_render_server` runner process
  is forked by the cang launcher with its own Landlock and seccomp sandbox and
  renders Vulkan on the host via RADV against `/dev/dri`; the guest command sees
  a Vulkan device backed by the host GPU. The render-server child reads
  `CANG_MESA_LIBDIR`, `CANG_MESA_ICD`, and `CANG_VULKAN_LOADER_LIBDIR` from
  the caller's environment; the `.#cang-prebuilt` wrapper sets them, so a bare
  `.#cang` `bin/cang` run must export them for `--gpu=drm`. This mode requires
  a libkrun build with `krun_set_gpu_options3` support. The same device carries
  vrend's VA-API video path: host-side `libva` initializes on the DRM node and
  the guest's `virtio_gpu` VA driver advertises the host's hardware profiles, so
  `vainfo` lists H.264/HEVC/VP9/AV1/JPEG and `ffmpeg -hwaccel vaapi` decodes with
  it. guest-init exports `LIBVA_DRIVERS_PATH` for that driver as part of the
  `--gpu=drm` Mesa environment. Encode works: `ffmpeg -c:v h264_vaapi -b:v …`
  and the same with `hevc_vaapi` produce streams a decoder reads, because cang
  carries the encode fix on both sides - its `virglrenderer` submits the client's
  packed headers to the host driver, and the image's mesa applies cang's patches
  to the guest VA driver (`docs/vaapi-video-investigation.md`). A host whose own
  VA-API driver is mesa (a virtio-gpu host, radeonsi, ...) should apply cang's
  overlay so the host half has the same RBSP-bound fix:
  `nixpkgs.overlays = [ cang.overlays.default ];`, or use
  `cang.packages.<system>.mesa-cang`. A host that cannot apply that
  overlay needs no cang rebuild either: export
  `CANG_VA_DRIVER_PATH=<mesa>/lib/dri` for a mesa it built with the same patches,
  and the VM worker's VA driver opens from there. `LIBVA_DRIVERS_PATH` cannot do
  this - the worker runs in glibc secure-execution mode, where libva's
  `secure_getenv` ignores it - so cang reads its own knob with plain `getenv` and
  rewrites libva's `<name>_drv_video.so` request. That override is used only when
  it resolves to a usable VA driver; an unset knob, a directory with no driver,
  an unloadable driver and a library that is not a VA driver all fall back to the
  system driver, after a one-line warning. The package-relative default is
  `<prefix>/lib/cang/dri`. cang deliberately does not bundle mesa (its VA driver
  closure is roughly 1 GiB), which is why the redirect exists. Two gaps remain: an
  encoder-attribute query is still 0 in the guest, so an encoder picks its
  settings from defaults; and a constant-QP (rather than bitrate-capped) encode of
  complex content can still stall on a host whose mesa lacks that overlay.
- `cang --gpu=drm --zero-copy-shm` asks the virtio-GPU device for the udmabuf
  zero-copy shared-memory fast path: a guest `wl_shm` client's pool is imported
  as a guest blob that carries a host-side handle, so the host compositor reads
  the client's pages instead of a copy. Requires `--gpu=drm`. The device probes
  `/dev/udmabuf` itself; when the host cannot serve it (no `/dev/udmabuf`, an
  unusable one, or a guest kernel without the feature) cang keeps the copy path
  and says why, rather than negotiating a feature it cannot honour. The probe
  runs inside cang's keep-id VM-worker user namespace, so the host device must be
  openable there: a `crw-rw---- root kvm` node is not (that namespace does not
  map the `kvm` group), and `/dev/udmabuf` needs mode `0666`, as `/dev/kvm`
  is. In the guest the same node is created root-only by devtmpfs, so guest-init
  opens it to the task user on `--gpu=drm`/`--wayland` runs, which is what the
  in-guest `wl-cross-domain-proxy` needs to import a `wl_shm` pool as a udmabuf.
  The reason is reported through libkrun's logger, which cang never silences
  below `warn`. On a run where the fast path is active, guest RAM is file-backed
  and shared with the host; the virtio-balloon discards those pages with
  `MADV_REMOVE`, so automatic inflation still reclaims them. A plain `--gpu=drm`
  run keeps anonymous guest RAM and reclaims it with `MADV_DONTNEED`. In both
  cases the GPU shared-memory window stays excluded from balloon ranges.
- The libkrun helper watches the host's own memory pressure (`full avg10` from
  `/proc/pressure/memory`, the swap-out rate from `/proc/vmstat`, and this
  guest's own swapped-out pages from `/proc/<worker>/smaps_rollup`) and, when a
  trigger fires *and* (for a host-pressure trigger) the host is short of its
  reserve, drops cang's own page cache of the attached images and then asks the
  guest over the exec control channel to release its clean page cache. An active
  swap-out or this guest's own swap-out or cgroup pressure releases without the
  reserve check, because `MemAvailable` can still count page cache while the
  host swaps anonymous guest RAM. The guest frees the pages and the
  balloon hands them back to the host kernel, so an idle task in a VM no longer
  holds hundreds of megabytes hostage while the host swaps. The amount is
  bounded by what the host is actually short of, one launch gives back at most
  half its guest RAM per ten-minute window, and the log line reports both what
  the guest freed and what the host gained. `CANG_MEMORY_RECLAIM=0` disables the
  watcher, `CANG_MEMORY_RECLAIM_IMAGES=0` leaves cang's own page cache alone, and
  `CANG_MEMORY_RECLAIM_PSI_FULL`, `CANG_MEMORY_RECLAIM_SWAP_OUT`,
  `CANG_MEMORY_RECLAIM_WORKER_SWAP` and `CANG_MEMORY_RECLAIM_RESERVE_MIB` move
  the thresholds and the reserve. Where the host delegates a cgroup v2 subtree
  (`CANG_WORKER_CGROUP`), the VM worker is also placed in its own cgroup with the
  host's swap kept away from guest RAM so the host cannot swap a guest page
  blindly. Details in [Images and storage](docs/images-and-storage.md).
- Automatic balloon inflation: new launches ask the guest to give eligible
  guest RAM back to the host when host pressure persists after the page-cache
  release above. Eligible RAM is private anonymous or VMM-created shared memfd
  RAM, excluding device shared-memory windows, so `--gpu=drm` and workspace-relay
  launches are supported. Inflation is on by default; `--balloon=off` opts
  out, and omission means `--balloon=auto`. Attach or exec commands cannot
  change the mode. The host writes its state and last reason to the host-only
  `<task-dir>/balloon.status` file and prints one notice
  before attaching. Cache reclaim always comes first, guest health checks stop
  or deflate inflation on distress, and two guests under the same host user
  share one 256 MiB budget through a locked record in `/run/user/<uid>`. The
  `CANG_MEMORY_RECLAIM=0` global opt-out disables both cache reclaim and
  automatic inflation; `CANG_MEMORY_RECLAIM_IMAGES=0` only skips host image
  cache reclaim. Unsupported RAM or device layouts, missing guest protection,
  and unavailable coordination fall back to cache reclaim. See
  [Usage](docs/usage.md#automatic-balloon-inflation); live benefit and
  diagnostic recovery require separate validation before claiming a swap
  reduction.
- The guest keeps two of its vCPUs out of the workload's reach, so a build
  cannot take every core: `cargo`, `rustc` and whatever a `cang exec` command
  starts run on `0..N-3` while the interactive session keeps every vCPU
  (measured `nproc` 24 of 26 vCPUs, and 4 426 `rustc` mask samples all inside the
  bound while the supervisor kept the full set; the reserved cores carry only the
  guest's own kernel threads - 2% to 18% busy depending on what the kernel
  schedules there - against 87.8% on the control), and the shell gets
  `CARGO_BUILD_JOBS=N-2` unless the guest sets it. A guest with two vCPUs
  reserves one and a one-vCPU guest reserves none. The bound made the reference
  build *faster* where it was measured
  (59.64 s to 57.40 s wall, -10.4% CPU time, -13.2% peak anonymous memory), because
  cargo's own job count follows the mask. `/run/cang/responsive.status` records
  what the guest applied; `CANG_GUEST_RESPONSIVE=0` disables these levers - it
  never disables the OOM protection below.
- The guest's scheduler is `scx_bpfland` from the sched_ext class, started by
  `cang-guest-init` before the workload exists: bpfland ranks runnable tasks by
  their deadline instead of the stock fair scheduler's virtual runtime. It is on
  by default; `--scx=off` keeps the fair scheduler. A guest whose firmware predates
  `CONFIG_SCHED_CLASS_EXT`, or whose image has no `scx_bpfland`, boots either way
  and records which happened in `/run/cang/scx.status` (`state=started pid=…`,
  `skipped reason=…`, `off`, or `failed reason=…`); the scheduler's own output is
  `/run/cang/scx.log`. A scheduler that dies is reverted to the fair class by the
  kernel, so the failure mode is a slower guest, not a wedged one. The kernel
  symbols this needs - `KALLSYMS_ALL`, `IKCONFIG_PROC`, `FUNCTION_TRACER` - are
  recorded in [security](docs/security.md).
- Bounded virtio-console TX backpressure is on by default: new launches append
  `virtio_console.console_backpressure=on` to the guest kernel command line.
  With matching firmware, a full TX ring makes TTY output return `-EAGAIN`
  and stay in the bounded HVC outbuf, while kernel-console output drops and
  counts bytes in the port debugfs `bytes_tx_dropped`/`tx_backpressure`
  fields instead of spinning the writing vCPU with interrupts disabled.
  `--console-backpressure=off` opts out and keeps the synchronous guest kernel
  behavior; no environment alias exists, and attach/exec reject the flag.
- Guest-init processes the session cannot outlive are kept out of the guest OOM
  killer's reach (`oom_score_adj` -1000): the managed-session supervisor, the zram
  swap worker, the `/nix` overlay and Podman prep workers, the Pulse bridge, and
  the early out-of-memory responder. The workload and everything it starts stay
  killable, so the kernel always has a victim; `cang exec` commands included. The
  guest also runs `earlyoom` (10% of free memory, swap ignored), which kills the largest consumer before reclaim can thrash -
  `/run/cang/earlyoom.log` names the victim.
- `cang --wayland` enables guest Wayland passthrough through
  `wl-cross-domain-proxy` and libkrun virtio-gpu DRM. The cang image includes
  the guest proxy binary and guest-init exports `XDG_RUNTIME_DIR=/run/user/<uid>`
  plus `WAYLAND_DISPLAY=wayland-0` before the task command starts. This mode
  requires a libkrun build with `krun_set_gpu_options3` support; `--wayland`
  automatically selects `--gpu=drm`.
- `cang [--workspace=WORKSPACE] --waypipe[=SOCKET] [-- COMMAND...]` launches a
  Waypipe-capable task. An optional absolute SSH-forwarded Unix `SOCKET`
  activates the initial target; valueless `--waypipe` starts the capability
  without a target. Later, `cang --waypipe exec TASK -- COMMAND...` reuses the
  running server, while `cang --waypipe=SOCKET exec TASK -- COMMAND...`
  replaces the target and restarts the server before running the command.
  Restarting drops existing GUI applications connected to that Waypipe display.
  Without `--gpu=drm`, Waypipe uses `--no-gpu`; OpenGL/EGL clients use Mesa
  llvmpipe and Vulkan clients use Mesa lavapipe on the guest CPU. With
  `--gpu=drm`, Waypipe keeps GPU support enabled and clients inherit the DRM
  Mesa environment: guest-init points `GBM_BACKENDS_PATH` at the image's Mesa
  runtime, so a client can allocate GBM buffers and Waypipe carries the frames
  as dma-bufs instead of shared memory. GPU video clients work on that path -
  `mpv --hwdec=vaapi --vo=gpu --gpu-api=opengl` reports hardware decoding and a
  `vaapi[yuv420p]` video output, and the image ships `ffmpeg` and `vainfo` for
  the same path: `ffmpeg -vaapi_device /dev/dri/renderD128 ... -c:v h264_vaapi`
  and `-hwaccel vaapi` encode and decode through the render node, and `vainfo`
  lists the driver's profiles. mpv's default Vulkan video output (and
  `--use-angle=vulkan` in a Wayland client) instead fails on venus dma-buf
  format-modifier imports, so use the GL path for presenting clients.
  Waypipe remains mutually exclusive with `--wayland` and requires the cang
  image's guest `waypipe` binary.
- Linux Landlock enabled in the host kernel for default `cang` task launches.
  Ordinary launches use host-side Landlock `relax` mode by default; use
  `--landlock=all` for stricter TCP bind handling,
  `--landlock=best-effort` on older/degraded kernels, or `--landlock=off` as an
  explicit debugging escape hatch.
- The packaged default seccomp policy at
  `$out/share/cang/seccomp/default.json` for ordinary `cang` task launches
  that omit `--seccomp`; source-built and prebuilt cang packages install this
  file.
- `strace` for explicit `cang --seccomp=audit:<trace>` policy-discovery runs.
  It is included in the Nix `.#cang` helper dir and `nix develop` environments.
  Audit mode uses ptrace on the cang VM worker only; normal child tracing
  should work with `kernel.yama.ptrace_scope=1`, but hosts that disable ptrace
  entirely must allow ptrace for the audit run.
- `/dev/net/tun` when a guest mode needs TUN-backed networking.

---

## Development

```bash
nix develop
cargo build
cargo test
```

The dev shell's Rust is fenix's current stable (1.99.1 today), not the nixpkgs
input's, and it is the same toolchain `nix build .#cang` and the cang guest use
(`nix/lib/rust-toolchain.nix`). The shell puts it first on `PATH` and refuses to
start when another `rustc`/`cargo`/`rustfmt`/`clippy-driver` still answers for it,
so a `cargo build` or `cargo test` run in `nix develop` cannot silently use a
different compiler. Rust links in the shell and in a guest go through the same
`clang` + `wild` wrapper (`clang_wild_wrapper`) for the host target.

`nix develop` opens `fish` + `starship` by default. Keep your current shell:

```bash
CANG_DISABLE_AUTO_FISH=1 nix develop
```

Inside the cang image, `nix` is invoked through a small compatibility wrapper
that clears the entrypoint's NSS wrapper preload before running the real Nix
binary. This prevents nested dev shells from mixing the container NSS preload
with a different glibc from the shell's realized dependencies.

The container defaults Nix-linked dynamic binaries to `mimalloc` through
`/etc/ld-nix.so.preload`, matching NixOS' allocator preload mechanism rather
than setting a global allocator `LD_PRELOAD`. Select the cang task allocator
with:

```bash
cang --alloc=mimalloc
cang --alloc=hardened
cang --alloc=glibc
```

`mimalloc` is the default. `hardened` selects GrapheneOS `hardened_malloc`.
`glibc` empties `/etc/ld-nix.so.preload`, so Nix-linked dynamic applications use
glibc's standard allocator without requiring a per-command `bwrap` wrapper. The
image records the mimalloc and hardened_malloc paths in
`/etc/nix-allocator-libs`; the host passes only the allocator mode selector.

cang's own binaries do not go through that preload: `cang` and
`cang-guest-init`/`cang-granted` link mimalloc as their Rust global allocator,
through the official `mimalloc` crate - Microsoft's own bindings, the
`contrib/rust` tree of `microsoft/mimalloc`, pinned by `tag = "v3.7.1"` in the
workspace manifest - so the launcher and the in-guest bootstrap use the same
allocator family as the tasks they start, and their allocations do not depend on
a host or image `LD_PRELOAD`. `--alloc` still selects only the preload for the
task's own processes.

The image's preload and the launcher's own allocations come from the same
source: `nix/lib/mimalloc-cang.nix` prefers the pinned `zeroqn/headless`
prebuilt asset (mimalloc 3.7.1) and falls back to a source build of at least
3.5.3, because mimalloc 3.3.2 faults when a preload is called before its own
initialisation. The venus render server - a C program whose allocation hot path
is in `libvirglrenderer.so`, which `--gpu=drm` loads - cannot link a Rust
allocator, so the launcher `LD_PRELOAD`s that same shared object into it at
`execv`. Both sides of the VM boundary thus run one mimalloc version - 3.7.1
for the Rust binaries (the crate's `tag`) and for the preloads (the pinned
asset).

`rustc` and `rust-analyzer` are started through wrappers that mask
`/etc/ld-nix.so.preload` for those processes **only when the preload is not
mimalloc**: the mask exists to keep the Rust tools off `hardened_malloc`, and
rustc 1.100.0 was measured compiling, linking and testing under the default
mimalloc in a cang guest, so the default path execs the toolchain binary
directly. Every other preload, including an unrecognised one, still gets the
mask. The plain path matters beyond the allocator: the mask is a bubblewrap
namespace, and a plain container cannot create one, so gating it is what lets
the image compile inside `podman run`. `--alloc=hardened` keeps the mask it
needs, and `--alloc=glibc` needs none.

Foreign/FHS glibc binaries usually read `/etc/ld.so.preload` instead of
`/etc/ld-nix.so.preload`, while static or musl binaries generally ignore both
files. For a specific foreign/FHS command, opt in to GrapheneOS
`hardened_malloc` with:

```bash
hardening-run some-foreign-binary --flag
```

`hardening-run` sets `LD_PRELOAD` only for the wrapped command. The in-image
`cang-guest-init` binary is the static musl bootstrap path that materializes
the selected preload file; dynamic `--guest-init` overrides are not guaranteed
to run under GrapheneOS `hardened_malloc` until after they have started and
rewritten `/etc/ld-nix.so.preload`. The usual opt-out remains:

```bash
env -u LD_PRELOAD some-foreign-binary --flag
```

---

## Build

```bash
nix build .#cang
nix build .#cang-dev
nix build .#cang-prebuilt
nix build .#cang-musl
nix build .#bun
nix build .#pi
nix build .#rpi
nix build .#rmux-prebuilt
nix build .#rtk-prebuilt
nix build .#herdr-prebuilt
nix build .#dolt-prebuilt
nix build .#beads-prebuilt
nix build .#fresh-prebuilt
nix build .#monty-prebuilt
nix build .#libkrunfw
nix build .#container-lib-policy-seccomp-json
nix build .#container
```

CI publishes cang release artifacts on every push to `main` and on every git
tag (`v*`):

- **Rolling** (branch push to `main`): `cang-<arch>-unknown-linux-gnu` is
  uploaded to the `alpha` prerelease and to a `sha-<12chars>` immutable
  prerelease.
- **Versioned** (tag push, e.g. `v0.1.0`):
  `cang-<version>-<arch>-unknown-linux-gnu` is uploaded to a full
  (non-prerelease) release named after the tag, and to the matching
  `sha-<12chars>` immutable prerelease. A tag push is refused unless
  `nix/pins.nix` names the permanent `v<version>-cang.<n>` libkrun/libkrunfw
  fork releases rather than a rolling `cang-<sha>` one; see
  [libkrun/libkrunfw fork release schemes](docs/maintenance.md#libkrunlibkrunfw-fork-release-schemes).
- **Images** (`ghcr.io/<owner>/cang:<tag>`) are published by the image workflow
  on every push to `main` (`latest`, `sha-<12chars>`), every push to `dev`
  (`dev`, `sha-<12chars>`), and every tag push (the tag name itself, plus
  `sha-<12chars>`).

See [Build outputs and Nix store/DB diagnostics](docs/build.md) for what each
flake output produces and how the image Nix DB metadata checks work.

---

## Quick start

Show the CLI help:

```bash
nix develop --command cargo run -p cang -- --help
```

Build the cang binary, then build the guest image and import it into cang's
shared image store before running a task. `nix build .#container` produces a
Docker image archive (`cang.tar.gz`); `cang images import` loads it directly
without host container tooling:

```bash
nix build .#cang
nix build .#container -o container
./result/bin/cang images import ./container --name localhost/cang:latest
./result/bin/cang -- bash -lc 'echo ok'
```

Image selection behavior:

- default: `localhost/cang:latest`
- fallback: `ghcr.io/zeroqn/cang:latest`

Force GHCR latest:

```bash
./result/bin/cang --pull-latest
```

Refresh a tagged image's btrfs cache from its registry (tags are pulled again
even when cached; digest selectors stay pinned to their digest):

```bash
./result/bin/cang images sync ghcr.io/zeroqn/cang:latest
```

Sync progress is printed on stderr; stdout carries only the final `synced` TSV line.

Override the image explicitly:

```bash
CANG_IMAGE=<image-ref> ./result/bin/cang
# or
./result/bin/cang --image <image-ref>
```

Enter the final task shell as root when root-only operations are needed:

```bash
./result/bin/cang --root -- bash -lc 'id'
```

By default, cang drops the interactive shell to the host/dev identity. `--root`
is an explicit opt-in that keeps only the final task shell/command as root
inside the guest; it does not install or require `sudo`.

Collect cang component timings:

```bash
./result/bin/cang --profile --debug -- bash -lc 'echo ok'
```

`--profile` enables timing collection. Timings are printed only when `--debug`
is also set, and reports are written to stderr so stdout remains reserved for
command output.

---

## Usage

`cang` builds a typed launch plan, resolves and pulls OCI images through its
own shared image store for the default btrfs path, materializes a per-task
btrfs snapshot rootfs,
prepares cang-owned persistent raw btrfs disks for `/nix` and rootless
container storage, starts a same-binary helper through a strict keep-id
`unshare` wrapper around `<cang-exe> internal libkrun-network-enter
<launch.conf>` to set up the per-session pasta namespace and call libkrun, and
enters the guest through `cang-guest-init enter`. Interactive runs are managed
by a guest-side PTY session manager, so the host terminal is an attach client
rather than the lifetime owner of the guest shell or terminal command. The
helper owns final cleanup for managed sessions; `cang kill` remains the
recovery path for detached tasks, and `--preserve-debug` keeps task state for
manual inspection. Managed attach sockets are runtime-only host sockets under
`/tmp/cang-<uid>/`; the active-task record stores the exact socket path for
`cang attach`, and helper cleanup removes only the current task's socket. The
explicit `fuse-overlay` backend is still a future slice.

Run/help:

```bash
./result/bin/cang --help
./result/bin/cang --rootfs-backend btrfs-snapshot
./result/bin/cang --rootfs-backend fuse-overlay
./result/bin/cang --pull-latest
./result/bin/cang --image ghcr.io/example/cang:dev
./result/bin/cang --daemon
./result/bin/cang --landlock=all -- bash -lc 'echo ok'
./result/bin/cang --landlock=best-effort -- bash -lc 'echo ok'
./result/bin/cang --landlock=off -- bash -lc 'echo ok'
./result/bin/cang --seccomp=off -- bash -lc 'echo ok'
./result/bin/cang --seccomp=audit:cang-seccomp.trace.jsonl -- bash -lc 'echo ok'
./result/bin/cang seccomp synthesize --input cang-seccomp.trace.jsonl --output cang-seccomp.policy.json
./result/bin/cang --seccomp=audit:cang-seccomp.policy.json:cang-seccomp.denied.jsonl -- bash -lc 'echo ok'
./result/bin/cang --seccomp=audit-default:cang-seccomp.denied.jsonl -- bash -lc 'echo ok'
./result/bin/cang seccomp extend --policy cang-seccomp.policy.json --trace cang-seccomp.denied.jsonl --output cang-seccomp.updated.json
./result/bin/cang seccomp extend --default-policy --trace cang-seccomp.denied.jsonl --output cang-seccomp.updated.json
./result/bin/cang --seccomp=enforce:cang-seccomp.updated.json -- bash -lc 'echo ok'
./result/bin/cang --new-perms=io-uring -- bash -lc 'echo ok'
./result/bin/cang --tsi -- bash -lc 'echo ok'
./result/bin/cang --tsi --pulse=tcp:127.0.0.1:4713 -- bash -lc 'printf "%s\n" "$PULSE_SERVER"'
./result/bin/cang --pulse=tcp:192.0.2.10:4713 -- paplay sample.wav
./result/bin/cang --profile -- bash -lc 'echo ok'
./result/bin/cang --guest-init ./result-musl/bin/cang-guest-init -- bash -lc 'echo ok'
./result/bin/cang -- bash -lc 'echo ok'
./result/bin/cang --workspace=/home/dev/foo --waypipe
./result/bin/cang --workspace=/home/dev/foo --waypipe=/tmp/cang-waypipe.sock -- gui-application
./result/bin/cang doctor
./result/bin/cang doctor <task-id-or-handle-selector>
./result/bin/cang ps
./result/bin/cang exec <task-id-or-handle-selector> -- bash -lc 'echo ok'
./result/bin/cang --waypipe exec <task-id-or-handle-selector> -- gui-application
./result/bin/cang --waypipe=/tmp/other-waypipe.sock exec <task-id-or-handle-selector> -- gui-application
./result/bin/cang attach <task-id-or-handle-selector>
./result/bin/cang attach --force <task-id-or-handle-selector>
./result/bin/cang a <task-id-or-handle-selector>
./result/bin/cang kill <task-id-or-handle-selector>
./result/bin/cang tasks prune orphan --dry-run
./result/bin/cang disk resize --containers 128G
./result/bin/cang disk reset --containers --force
./result/bin/cang disk resize --build 100G
./result/bin/cang disk trim --workspace-disk /tmp/ws --dry-run
./result/bin/cang disk trim --workspace-disk /tmp/ws
./result/bin/cang workspace serve /tmp/ws
./result/bin/cang workspace status /tmp/ws
./result/bin/cang workspace stop /tmp/ws
```

`cang exec`, the session lifecycle, and the rest of the day-to-day reference
live in the topic docs:

- [Usage reference](docs/usage.md) — `cang exec`, detach/attach sessions,
  task control (`ps`/`kill`), volumes, the root shell handoff, raw-disk
  maintenance (`cang disk resize --workspace-disk|--containers`,
  `cang nix gc`, `cang disk trim --workspace-disk PATH [--dry-run]`), and
  guest-init overrides.
- [Graphics and audio](docs/graphics-audio.md) — Pulse TCP audio, remote
  Waypipe, GPU, and Wayland passthrough.
- [Security](docs/security.md) — host Landlock, host seccomp policies, guest
  permissions, and the packaged nested-container seccomp policy.
- [Networking](docs/networking.md) — passt/TSI network modes, host aliases,
  published ports, and nested virtualization.
- [Images and storage](docs/images-and-storage.md) — image selection and
  cache management, task-rootfs backends, the `/nix` host overlay and the
  opt-in read-only block lower it can use instead, the
  container-store disk, guest memory, host memory reclamation through the
  virtio-balloon, zram swap, and launch config keys.
- [Diagnostics](docs/diagnostics.md) — log levels, fd-pressure reports,
  profiling, terminal tracing, the PTY benchmark, guest freeze triage
  (`cang doctor <task-id-or-handle-selector>`, or `--freeze-record` to keep a
  synced per-second log on disk when the whole target machine freezes), and
  troubleshooting.
- [Internals](docs/internals.md) — libkrun and host-tool lookup, the prepared
  root, and the guest entry contract.

---

By default (`--swap-disk auto`), cang attaches an ephemeral preallocated guest
swap disk sized at half of guest RAM, capped at 16 GiB (for example 1G for
`--mem 2`, 6G for 12 GiB guest RAM) and bounded by one quarter of free space on
the task state filesystem. If space is tight, the state filesystem is
tmpfs/ramfs, or allocation fails, cang warns and launches with zram swap only.
Pass `--swap-disk SIZE` (for example `--swap-disk 2G`) to force an exact size and
fail closed if it cannot be allocated, or `--swap-disk off` to disable disk swap.
Use a matching guest image.

When the swap disk activates, the guest finds it by serial `cang-swap`, gives it
priority 10 below zram (priority 100), and shrinks zram's logical capacity to its
25% physical budget. With the `ram/2` default ratio, total nominal swap is 0.75x guest
RAM (0.25x zram + 0.5x disk). While a swap disk is attached, explicit launch
commands (`cang -- COMMAND`) and `cang exec` share a guest cgroup with
`memory.high` at 56.25% of configured guest RAM. The default interactive shell
and jobs you type there stay outside this group. Use `cang exec TASK -- COMMAND`
for heavy jobs. Disk swap can still stall a busy guest and does not prevent
freezes. Check `/proc/swaps` inside the guest.
See [guest memory and swap](docs/images-and-storage.md#guest-memory-and-zram-swap).

## Persistent host mounts

Each run ensures these host-backed paths and grafts them into the prepared root:

- current workspace -> `/workspace`
- `~/.pi` -> `/home/dev/.pi`
- `~/.zvec-grep` -> `/home/dev/.zvec-grep`
- `~/.local/share/cortexkit` -> `/home/dev/.local/share/cortexkit`
- `<state-root>/cargo` -> `/home/dev/.cargo`
- each `-v, --volume SOURCE:TARGET[:ro|:rw]` -> the requested absolute `TARGET`

This keeps tool config/state and compiler-cache state outside the repo while
matching the task-volume contract.

### A workspace on its own disk

`--workspace-disk PATH` takes `/workspace` off the share: the tree becomes a
btrfs filesystem in a directory cang creates and owns (`PATH/workspace.raw`,
made on first use at `--workspace-size`, default `64G`) or on a block device,
which the guest mounts itself and runs the command in: the shell's working
directory is the mounted btrfs root, so `.` is the tree rather than the empty
rootfs directory the mount covers. A bare positional argument is that same
setting, so `cang ./work` is `cang --workspace-disk ./work`. Sources,
cargo's own `./target`, the cargo home, magic-context's store and the writable
`/nix` upper all live inside it, and the retired build disk (`cang-build.raw`)
is neither created nor attached. The store is a tree path of its own:
`cargo/magic-context/` is bound over `~/.local/share/cortexkit/magic-context`,
seeded once from the share's copy (the database through `sqlite3 .backup`,
everything else copied as it is), because the agent rewrites that SQLite database
and its `-wal` constantly and the tree's btrfs takes those writes without a FUSE
round trip. The image grows itself before a `cang workspace serve` mounts it; a
one-shot launch leaves that to `cang disk resize --workspace-disk PATH SIZE`,
and `cang disk trim --workspace-disk PATH [--dry-run]` forces the guest to
discard its free blocks to the host (`docs/usage.md`). A `-v` target at or under
`/workspace` is refused on these launches: the disk mount lands after the host
grafts and would cover the volume.

The directory is cang's, not yours: it and the image inside it belong to your
first subordinate uid/gid, mode `0755` and `0644`, so a `rm -rf` of the tree above
it stops at that directory and leaves the image alone. `cang unshare -- rm -rf
PATH` is how a workspace disk is reclaimed (or hand it over with
`cang unshare -- chown -R 0:0 PATH`; `cang unshare -- cang disk resize
--workspace-disk ./work 100G` grows it) - cang never deletes a workspace disk,
and there is no `cang workspace reclaim` (`docs/usage.md` states the refusals,
`docs/security.md` the limit).

Writing a 342 MB / 2136-entry source tree into the same `/workspace` took
**0.50 s** on the disk against **14.3 s** over the share (warm, same archive,
measured 2026-11-20). The host's view of that tree is the reverse share, and an
interactive `--workspace-disk` launch mounts it on the launch directory **by
default** for the life of that launch (`--no-workspace-relay` opts out;
`--workspace-relay` forces it for a launch that runs a trailing command, which
does not get the mount by default). The disk's directory may sit in that very
directory - `cd work && cang bar` mounts the tree over `work`'s own `bar`, which
is hidden for the launch and back afterwards, because the VM has the image open
before the mount can appear. `cang workspace serve PATH` keeps that view
up between launches from a long-lived workspace server VM that holds the image
exclusively, and `cang exec` is how commands run inside it (a second guest that
names the same image is refused by name). A relay or pump failure only drops
that host view; it never stops the workspace server's guest VM. While
the view is down its requests fail `EIO` rather than hanging. Relay view recovery is on by default (disable it with
`CANG_WORKSPACE_RELAY_RECOVER=0`):
a dead guest relay or a dead (`SIGKILL`ed) pump process is restarted and
a dropped vhost-user console connection (frontend socket close /
`serve loop ended`) is redialed and reactivated by the guest frontend,
with the host view remounted on a fresh FUSE connection per epoch.
Old open host descriptors from before the remount must be re-opened by
path. Pump respawns are capped at 5 per 60 s. A dead guest VM or an exhausted
restart budget still just drops the view and leaves the VM up.
`docs/usage.md` states what the view promises; the pump's own progress lines are
debug-only diagnostics
(`--log-level debug` or `CANG_RELAY_PUMP_DEBUG=1`, `docs/diagnostics.md`).

### Host write visibility from inside the guest

The guest reaches these host paths through one virtio-fs share, and cang asks the
share for every request-removing trick the protocol has, because a FUSE round trip
costs about the same per request whatever the opcode carries and a build issues
millions of them:

- **zero-message opens** - the guest kernel stops sending `FUSE_OPEN`/
  `FUSE_OPENDIR` and completes the matching releases itself (~2.6x on a full
  rustc build, and it is what keeps the page cache across opens -
  `docs/wayfinder/workspace-virtiofs-performance/notes/23-zero-message-open-results.md`);
- **no close-time flush** - the share answers `FUSE_FLUSH` with `-ENOSYS`, the
  guest takes that as "this server has no close-time work" and stops sending it
  (21% of a build's requests, and a share whose flush body is a `dup()`+`close()`
  has nothing to report through it);
- **cacheable negative lookups** - a lookup of a name that does not exist is
  answered with the protocol's negative entry instead of `-ENOENT`, so the guest
  can cache the answer for **30 s** (91.5% of a build's lookups are such misses;
  caching them removes 72% of the lookups, and `-ENOENT` can never be cached;
  at 30 s, a compile-test iteration on a 2401-crate tree drops from 11.8 s to
  7.9 s, `docs/wayfinder/workspace-virtiofs-performance/notes/45-compile-iteration-lookup-diagnosis.md`).
- **cached symlink targets** - the share advertises `FUSE_CACHE_SYMLINKS`, so the
  guest keeps a symlink's target instead of issuing a `READLINK` on every
  resolution; repeated resolutions were 35-57% of the requests of the spawn-heavy
  workloads measured here (process starts, `/nix` tool reads, workspace reads,
  compiler-cache writes, journal appends) and 98-99% of them go away, cutting
  those request streams by roughly a third to two thirds
  (`docs/wayfinder/workspace-virtiofs-performance/notes/40-cache-symlinks-shipped.md`).

What that costs is bounded visibility, and the bounds are:

- Edits the host makes by **replacing** a file (every editor's atomic save, `git
  checkout`, `sed -i`, `mv`) are a new inode and are visible on the guest's next
  open, immediately.
- **Files the guest itself creates** are visible at once, and the host sees them
  as soon as the guest's writes land.
- A file the **host adds** to a directory can stay invisible to the guest for up
  to 30 s - the negative-entry lifetime, because "this name is not there" is
  cached for that long. This is the widest window cang ships; lower it for a
  workspace a host process populates while the guest reads it
  (`--virtiofs=negative-entry:250`, or `0` to disable).
- Only a **host-side in-place rewrite** of a file the guest has already read
  (e.g. `echo >> file` from the host) can lag by up to 5 s, the `attr_timeout`
  the guest uses to revalidate attributes.
- A symlink the **host retargets** can stay stale in the guest for up to 5 s, the
  same entry validity that governs attributes; a target that never changes - every
  `/nix/store` entry - is unaffected.

Measured together on a cold 2401-crate `cargo build`: 171.4 s before, 116.3 s
with all three (the host itself builds the same tree in 115 s), i.e. the share
costs ~1% where it used to cost 49%. Each lever can be turned off for a launch
that needs the strict semantics - `--virtiofs=zero-message-open:off`,
`--virtiofs=no-flush:off`, `--virtiofs=negative-entry:off` (or a millisecond value),
`--virtiofs=cache-symlinks:off` - and the
matching `CANG_VIRTIOFS_*` environment variables do the same thing, which is what makes
a one-binary A/B possible. `CANG_VIRTIOFS_STATS=1` makes the share log the opcode mix
it served when the VM stops, for measuring a workload without a guest-side tracer.

---

## Service registry

A service running outside a guest can register itself with a host-side registry
and name the guest that may see it; an app inside that guest discovers it with one
HTTP request and dials it directly. No sidecar runs in the guest.

```bash
cang registry serve        # foreground daemon, loopback only, port 47311 by default
cang registry status       # pid, bind, and the address guests use
cang registry stop
cang -- bash               # --registry auto (the default) hands over an address if one is running
```

`cang --registry on -- ...` refuses to boot when no registry answers;
`--registry off` never hands one over. The daemon's lease table is in memory, so a
registration lives only while something renews it (30s TTL, renewed by
re-registering) and a restart is a clean slate.

Details, the wire contract, and the guide the daemon serves at `GET /v1/guide`
(and at the bare address, `GET /`, so a client that only knows the address lands
on the contract):
[docs/service-discovery.md](docs/service-discovery.md).

## State root and config

Default state root:

```text
$XDG_STATE_HOME/cang/<repo-slug>
```

Fallback when `XDG_STATE_HOME` is unset:

```text
$HOME/.local/state/cang/<repo-slug>
```

Override base location in:

```text
$XDG_CONFIG_HOME/cang/cang.toml
```

or:

```text
$HOME/.config/cang/cang.toml
```

Example:

```toml
[state]
location = "/home/dev/xxx/"
```

This makes the base `/home/dev/xxx/cang`.

The guest's compiler cache is [kache](https://github.com/kunobi-ninja/kache) -
upstream's own static-musl release assets, pinned in `nix/pins.nix`, because
nixpkgs' package is a source build whose version trails a channel - and it
stores into the cargo home above:

```text
KACHE_CACHE_DIR=/home/dev/.cargo/kache   # the store, in the cargo home cang mounts
KACHE_RUNTIME_DIR=/tmp/kache             # the daemon's socket, locks and state
KACHE_MAX_SIZE=60GiB                     # kache's default is 5% of the disk, floored at 5 GiB
```

`RUSTC_WRAPPER` names kache, so every `cargo build` in a task goes through it,
and kache's `cc`/`gcc`/`clang` shims sit ahead of the real compilers on `PATH`
so native compiles reach the same cache. `~/.cargo` is the directory cang
already mounts, so the store needs no mount of its own; a `--workspace-disk`
launch binds it to the tree's own `cargo/`, where the store then lives on btrfs
and a restore can clone blocks instead of copying them. Nothing starts a cache
daemon at boot: kache's client starts it on the first cache-enabled compile, so
a guest that never builds never runs one.

---

## Container environment summary

The container provides:

- interactive `fish` + `starship`
- bubblewrap (`bwrap`), Pi (`pi`: stock upstream pi, compiled ahead of time
  with Bun's `--aot` and taken from the pinned zeroqn/pi release) and its
  terminal client `rpi` (that repository's prebuilt Rust TUI, from its own
  `tui-v…` release stream and wrapped to start the pinned AOT `pi` in
  `--mode rpc`)
- `zg` (zvec-grep's Rust build) with llama.cpp's Vulkan backend and the two
  embedding models it needs already installed, so a first `zg --index` works
  offline: `local/potion-code-16m-v2` on a CPU guest, `local/qwen3-embedding-0.6b`
  on a `--gpu=drm` guest whose `vulkaninfo` probe finds a hardware Vulkan device —
  see [docs/graphics-audio.md](docs/graphics-audio.md)
- the `sqlite3` CLI in the agent layer, so agent tooling can repair a corrupted
  local database (for example Magic Context's)
- the pinned monty worker (`monty`, `MONTY_BIN`) that backs the RLM extension's
  sandboxed Python kernel
- cargo-deny and Symposium (`cargo-agents`, invoked as `cargo agents`)
- Python 3 (`PyYAML`, Tree-sitter, Tree-sitter Rust parser), Node.js
- `bun` 1.4.6 (the upstream canary `1.4.6-canary.1+f5e8f6286`), the release
  whose embedded root store rejects the compromised eMudhra/emSign intermediates
  (`CVE-2026-111943`); it is the archive the `pi` above was compiled with, so
  the two are the paired assets of one pinned release (`nix/pins.nix`,
  `nix/pkgs/bun-aot.nix`; a bun binary carries that root store inside it, and
  so does the host it compiled)
- Rust toolchain (`cargo`, `rustc`, `clippy`, `rustfmt` from fenix's current
  stable - the same one the repository's dev shell and `nix build` use -
  plus `rust-analyzer`, `kache` and `wild`)
- `gcc`, `musl`, `clang`
- `mimalloc` enabled by default for Nix-linked dynamic binaries through `/etc/ld-nix.so.preload`; cang selects the task allocator with `--alloc=mimalloc`, `--alloc=hardened`, or `--alloc=glibc`, and `hardening-run` remains the per-command foreign/FHS `LD_PRELOAD` opt-in. `cang` and `cang-guest-init` link mimalloc themselves (the official `mimalloc` crate from `microsoft/mimalloc`) rather than relying on that preload
- RTK (`rtk`)
- the pinned `fresh` terminal text editor (`fresh`), a static-musl prebuilt
- libkrun 2.0.0 (`libkrun.so.2`) plus pinned `libkrunfw.so` for nested KVM support inside the container
- `nix` wrapper that clears the container NSS wrapper preload before invoking
  the real Nix binary, avoiding glibc-version mismatches in nested dev shells
- `cang-nix-store-db-check` for non-mutating live `/nix/store` vs Nix DB
  validity diagnostics, including cautious libkrun upperdir store-layer
  evidence when `/run/cang/nix-disk/upper` is visible
- `cang-nix-store-repair` for reconciling the merged `/nix/store` with its own
  Nix DB: guest-init runs it during `/nix` prep, before `nix-daemon` starts, and
  it restores every registered-but-absent store object from the substituters
  (keeping the workspace `/nix` overlay cache intact) before it will deregister
  a row no cache can satisfy. When the host seeds a new image generation it also
  merges the previous generation's Nix DB into the live one and purges only the
  rows whose object went with the old image, which keeps every cached object
  valid and needs no network; on a btrfs state root a generation is seeded by a
  `btrfs` subvolume snapshot, otherwise by a hardlink clone
- `rustc` and `rust-analyzer` wrappers that mask `/etc/ld-nix.so.preload` so
  both tools stay off `hardened_malloc`, on every preload except the default
  mimalloc (which rustc was measured working under)
- a `pi` wrapper that prepends a cang-owned runtime directory holding
  `libstdc++.so.6` and the ONNX Runtime ABI shim under both of its names
  (`libonnxruntime.so.1`, `libonnxrtabi24.so.1`), for prebuilt extension addons
  that open a C++ runtime at load time (`sharp` and `onnxruntime-node` in Magic
  Context) and that Pi's bundled Bun runtime cannot supply on its own; the C++
  runtime is the newest one the image needs, because `LD_LIBRARY_PATH` outranks
  every binary's own run path, and the shim is what answers both
  `OrtGetApiBase@VERS_1.24.3` (the vendored binding) and `@VERS_1.27.1` (`zg`),
  which no single nixpkgs ONNX Runtime does (see
  [ADR 0009](docs/adr/0009-pi-extension-cxx-runtime-delivery.md))
- `ONNXRUNTIME_LIB_PATH`, pointing at the ONNX Runtime the shim above loads
- `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER` preset to the bundled
  `clang_wild_wrapper` helper, which drives the `wild` linker, for the
  `x86_64-unknown-linux-gnu` target
- `LIBCLANG_PATH` preset to the bundled Nix `libclang` library directory
- `RUSTC_WRAPPER` preset to the bundled `kache`, and its `cc`/`gcc`/`clang`
  shims ahead of the real compilers on `PATH` so native compiles reach the same
  cache (kache has no `CMAKE_*_LAUNCHER` mode)
- `KACHE_CACHE_DIR=/home/dev/.cargo/kache`, inside the mounted cargo home,
  with `KACHE_RUNTIME_DIR=/tmp/kache` and a 60 GiB budget
- `/usr/bin/env` compatibility for common env-based shebangs such as
  `#!/usr/bin/env bash`
- narrow hardcoded-interpreter compatibility for `/bin/sh`, `/bin/bash`,
  `/bin/python`, and `/bin/python3`; `/bin/python` resolves to Python 3
  (not broad FHS compatibility)
- common tools (`curl`, `jq`, `lsof`, `openssl`, `tmux`, `rmux`, etc.); `tmux` comes
  from Nixpkgs in the cang image, and the pinned `rmux`
  release remains available separately as `rmux`. `/etc/rmux.conf` is the
  image-level rmux config path. In the cang image, the default config disables
  mouse mode for native terminal selection, binds `T` to toggle mouse mode,
  keeps large history and one-based window/pane indexes, uses vi keys, and
  creates splits and new windows in the current pane directory.

`clang_wild_wrapper` keeps the default linker policy in the image and avoids
setting `RUSTFLAGS`, so existing Cargo config can still layer on top normally.
It ends every link with `-fuse-ld=<wild>`, after whatever the caller passed:
rustc enables its `lld` linker feature by default and appends `-fuse-ld=lld`
itself, `clang` honours the last `-fuse-ld` it sees, and that ordering is what
puts `wild` in charge of a `cargo build` in a guest and in `nix develop`. The
linker is `wild-unwrapped` from nixpkgs-unstable - the same 0.11.0 binary as
`pkgs.wild` without nixpkgs' bintools wrapper, whose flag expansion costs about a
second per link - pinned by path inside the wrapper rather than resolved as
`ld.wild` through `PATH`. It is the faster of the two for Rust links: the `cang`
debug binary links in 0.38 s with `wild` against 0.65 s with `rust-lld`, and a
cold `cargo build --workspace --all-targets` spends 20 s linking rather than
25 s. The repository's dev shell presets the same wrapper through
`CARGO_TARGET_<TRIPLE>_LINKER`, so a link in a guest and a link in `nix develop`
are the same command.

Task launches use cang's keep-id helper namespace to provide the `/workspace`
ownership contract for the guest dev user. The `--root` flag keeps the final
shell as root, but does not otherwise change the persistent host mount layout.

---

## Publishing

### Container image (GitHub Actions)

On push to `main`, push to `dev`, and tag pushes, CI publishes the cang image:

- `ghcr.io/<repo-owner>/cang:latest` (main only)
- `ghcr.io/<repo-owner>/cang:dev` (dev only)
- `ghcr.io/<repo-owner>/cang:<git-tag>` (tag only)
- `ghcr.io/<repo-owner>/cang:sha-<12-char-commit>`

The image is built from `.#container` and verifies `cang-guest-init`.

### Prebuilt binaries (GitHub Releases)

Main-branch CI also publishes prerelease binary assets:

- rolling `alpha`
- commit-specific `sha-<12-char-commit>`

Older `sha-*` prereleases are pruned (retains newest 20).

The `cang-<arch>-unknown-linux-gnu` asset is a neutral dynamic Linux ELF
packaging input and intentionally non-standalone: it must not contain
release-builder `/nix/store/<hash>-...` references, and Nix packaging patches
its ordinary ELF runtime dependencies before wiring the libkrun/runtime-tool
environment.
For ordinary source-built cang usage, prefer `nix build .#cang`, which compiles
libkrun's Rust API from the fork revisions the flake pins as its `libkrun-src`
and `libkrunfw-src` inputs (grafted into `deps/` by
`nix/pkgs/workspace-src.nix`), so the build needs no submodules - locally, in
CI, or through `github:`. libkrun's GPU dependency `rutabaga_gfx` is the third
such fork: cang's workspace manifest patches it to the checkout at
`deps/rutabaga_gfx` (the fork carries `VIRGL_RENDERER_USE_VIDEO`, the flag
`--gpu=drm` needs for VA-API video), and `rutabaga-gfx-src` is the flake input
that supplies that tree. Use `nix build .#cang-prebuilt` only for the explicit
pinned release-asset packaging path with the same wrapper-free helper layout, or
the published `ghcr.io/<repo-owner>/cang` image. `nix build .#cang-dev` is the
same host package built against a locally compiled libkrunfw kernel; point
either target at fork work in the checkout with
`--override-input libkrun-src "git+file://$PWD/deps/libkrun"` (or
`libkrunfw-src`, or `rutabaga-gfx-src`). The fork keeps one kernel line per
branch: `cang` is the newest kernel (linux-7.3.5 + linux-hardened), which
`libkrunfw-src`, `deps/libkrunfw` and therefore `nix build .#cang-dev` follow,
and `cang-lts` is the LTS kernel (linux-6.12.115 + linux-hardened), which the
other architectures run. Each line publishes its own permanent release
(`v5.6.2-cang.<n>` and `v<version>-cang-lts.<n>`). `nix/pins.nix` pins the newest
line for x86_64, which is what a launch on this platform runs, and the LTS line
for the other architectures - see [the `/nix` block
lower](docs/images-and-storage.md#the-nix-block-lower) and
`docs/maintenance.md`. In-tree `cargo` builds still read the `deps/libkrun`,
`deps/libkrunfw` and `deps/rutabaga_gfx` submodules, so clone with
`git submodule update --init --recursive` for those.

---

## Maintenance helpers

The pinned-asset refresh scripts for `nix/pins.nix` (cang, RTK, rmux, dolt,
beads, fresh, monty, virglrenderer, libkrun, libkrunfw, Pi, herdr, and zvec-grep)
are documented in [docs/maintenance.md](docs/maintenance.md).

---

## Use from another flake (prebuilt binary)

```nix
{
  inputs.cang.url = "github:zeroqn/cang";

  outputs = { self, nixpkgs, cang, ... }: {
    nixosConfigurations.my-host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        cang.nixosModules.default
        ({ pkgs, ... }: {
          environment.systemPackages = [
            cang.packages.${pkgs.system}.cang-prebuilt
          ];
        })
      ];
    };
  };
}
```

`cang.nixosModules.default` enables `programs.fuse`, which installs the setuid
`/run/wrappers/bin/fusermount3` helper that NixOS 26.11 no longer enables by
default. A package dependency cannot replace it: Nix store binaries cannot be
setuid.

For a source-build fallback, use:

```nix
cang.packages.${pkgs.system}.cang
```

Downstream flakes that install `.#cang` or `.#cang-prebuilt` receive the
cang host-side default policy at:

```text
$out/share/cang/seccomp/default.json
```

Downstream flakes can also depend on the separate packaged guest/container
seccomp policy via:

```nix
cang.packages.${pkgs.system}.container-lib-policy-seccomp-json
```

The `zg` workspace search CLI the image ships is a package output too, for hosts
that want the same Rust build the agent layer gets. That build carries llama.cpp's
Vulkan backend, so its GGUF embedding models can index on a GPU (`--device
vulkan`/`auto`; the CPU stays the default device):

```nix
cang.packages.${pkgs.system}.zvec-grep
```

The embedding models the guest pre-installs for `zg` — a CPU Model2Vec default and
the GGUF model a `--gpu=drm` guest uses — are `cang.packages.${pkgs.system}.zg-models`.

The guest image's `waypipe` is the same way: the output is the build the image
ships, so a host can install it as the matching client for `cang --waypipe`:

```nix
cang.packages.${pkgs.system}.waypipe-bin
```

The image's `pi` and its terminal client `rpi` are package outputs too, so a
host can install the same pair the guest runs instead of its own pi. `pi` is the
pinned zeroqn/pi AOT release asset with cang's wrapper around it (the
`PI_PACKAGE_DIR` and native addon runtime delivery of
[ADR 0009](docs/adr/0009-pi-extension-cxx-runtime-delivery.md)), and `rpi` is the
released Rust client, wrapped so it starts that exact host in `--mode rpc`:

```nix
cang.packages.${pkgs.system}.pi
cang.packages.${pkgs.system}.rpi
```

`pi` is the same derivation `pi-coding-agent` names, so a downstream that already
installs `pi-coding-agent` keeps it; install `pi` to have the AOT host as `pi` on
`PATH`. `rpi`'s `PI_TUI_HOST` default is a *default*: exporting the variable
points it at another host.

The image's `bun` is a package output too. It is the upstream canary that
compiled the image's `pi` (`1.4.6-canary.1+f5e8f6286`), which is both the only
Bun line with `bun build --compile --aot` and newer than every release whose
embedded root store trusts the compromised eMudhra/emSign intermediates
(`CVE-2026-111943`), so a host can take the same binary the image ships instead
of waiting for its nixpkgs ([NixOS/nixpkgs#577354](https://github.com/NixOS/nixpkgs/pull/577354)):

```nix
cang.packages.${pkgs.system}.bun
```
