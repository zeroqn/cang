# Build outputs and Nix DB diagnostics

## Rust toolchain and linker

One toolchain builds everything. `nix/lib/rust-toolchain.nix` derives it from the
`fenix` flake input - fenix's current stable release, independent of the
`nixpkgs` input's rustc (1.99.1 on 26.11) - and hands out three things:

- `rustPlatform` (`pkgs.makeRustPlatform` over the toolchain), which
  `nix/pkgs/cang-rust.nix` builds `.#cang`, `.#cang-ci-sccache` and `.#cang-dev`
  with, libkrun's Rust API included;
- `toolchain`, the rustc/cargo/rustfmt/clippy-driver set the dev shell puts on
  `PATH` and the guest image's rust layer installs;
- `rustSrc`, the guest image's `RUST_SRC_PATH`.

`nix develop` exports the toolchain first on `PATH` and then refuses to start
unless `rustc -vV`, `cargo -V`, `rustfmt -V` and `clippy-driver -V` all match it,
so the `nix develop --command cargo ...` invocations the workflows run cannot
compile with something else - a rustup shim, a `~/.cargo/bin`, another profile.
It also exports `RUSTC`-consistency: an exported `RUSTC` pointing anywhere else
fails the shell too.

The `fenix` input deliberately does not follow this flake's `nixpkgs`
(`inputs.nixpkgs.follows`). fenix's CI builds its toolchain derivations against
its own locked nixpkgs and publishes them to the `nix-community.cachix.org`
substituter the flake's `nixConfig` adds; following `nixpkgs` changes those
derivations, so all of them become cache misses (measured: the followed build's
toolchain paths 404 on the substituter while a fenix revision's own paths are
served). The extra nixpkgs costs an evaluation, not a build - the compiler is a
tool that runs under this flake's stdenv, and nothing cang compiles is built
against fenix's nixpkgs. A very recent fenix revision may not be published to the
cache yet; the fetch of the Rust release tarballs from `static.rust-lang.org`
happens either way, and nothing is ever compiled from source.

The guest image's own `/etc/nix/nix.conf` (`nix/image/nix-config.nix`) trusts
both of those caches too, with their own public keys, so a `nix build` inside a
cang task substitutes a fenix-derived derivation instead of building it. The
settings live in that file rather than in the image's `NIX_CONFIG` variable
because the guest runs a multi-user store: `cang-guest-init` starts `nix-daemon`
as root, that daemon reads `/etc/nix/nix.conf` as the system configuration, and
`NIX_CONFIG` keeps only the `experimental-features` line.

`cargoDeps` stays on nixpkgs' `rustPlatform.fetchCargoVendor` on purpose: the
vendor hash is a function of the lock file and the crate sources, so vendoring
with a fixed cargo means a toolchain bump (`nix flake update fenix`) does not
re-hash it. `.#cang-musl` likewise keeps `pkgsStatic`'s rust platform, which is
what carries a rustc and std for its musl target.

`mimalloc` is a git dependency (`https://github.com/microsoft/mimalloc`, the
official bindings under that tree's `contrib/rust`, pinned by `tag`), and
`fetchCargoVendor` vendors it like any other crate - one directory per package,
`mimalloc-sys` among them. That layout loses the C sources the crate compiles:
`mimalloc-sys`'s build script looks for them beside itself, else at the checkout
root (`MIMALLOC_SRC_DIR`), and the vendored directory has neither, so
`nix/pkgs/cang-rust.nix` names the same release's tree as `MIMALLOC_SRC_DIR` for
both packages. A `tag` bump therefore moves four things together: the workspace
dependency, `cargoDeps.hash`, that `mimallocSrc` tag and hash, and the image's
prebuilt preload pin (`nix/pins.nix`) - the crate's own `mimalloc::version()`
assertion runs in the check phase, so a C tree that disagrees with the crate
fails the build rather than at runtime.

The Rust linker is `clang_wild_wrapper` (`nix/lib/clang-wild-wrapper.nix`):
`clang "$@" -fuse-ld=<wild>/bin/wild`, with `wild-unwrapped` from
nixpkgs-unstable. The image presets it as
`CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER` and the dev shell presets the same
variable for its own host triple, so identical links happen in a guest and on the
host. The flag follows the caller's arguments because it has to: rustc enables
its `lld` linker feature by default and appends `-fuse-ld=lld` itself, and
`clang` honours the last `-fuse-ld` it is given, so leading with `-fuse-ld` would
leave every Rust link on the toolchain's `rust-lld` without saying so. Driving
`wild` this way is also the faster choice: the `cang` debug binary links in
0.38 s with `wild` against 0.65 s with `rust-lld` (binutils `ld` needs 5.7 s),
and a cold `cargo build --workspace --all-targets` spends 20 s linking rather
than 25 s. It is `wild-unwrapped`, not `pkgs.wild`: the latter is the same binary
behind nixpkgs' bintools wrapper, whose flag expansion adds about a second to
every link - 233 s of link time over that same cold build instead of 20 s - which
is why the image and the dev shell both take the unwrapped package. `cargo-deny`
for the lint gate (and in the image) is also nixpkgs-unstable's, because the
advisory database and lock-file parsing move with the ecosystem.

The image sets that linker, `RUST_SRC_PATH` and `LIBCLANG_PATH` in its `Env`
(`nix/image/config.nix`), and `IMAGE_CANG_ENV_ALLOWLIST` in
`crates/cang/src/runtime/launch/config/model.rs` is what carries them into a
guest - cang forwards only an allowlist of image environment, so a variable that
is not on it exists for the image's own processes but not for a `cargo build`
inside a task. A guest build therefore links with `wild` and sees the pinned
toolchain's `rust-src`. The compiler cache is the exception: the image names
`kache` as its `RUSTC_WRAPPER` - upstream's pinned static-musl release assets
(`nix/pkgs/kache-prebuilt.nix`) - and puts its C/C++ shims on `PATH`
(`nix/image/config.nix`), and the guest bootstrap
(`crates/cang-guest-init/src/guest_init/components/kache.rs`) exports the
wrapper itself (resolved from `PATH`, so an image without kache keeps the plain
compiler) together with `KACHE_CACHE_DIR=~/.cargo/kache` and the daemon's
`/tmp/kache` runtime directory, because the allowlist is what a `cargo build`
inside a task actually sees.

### Cargo's output location

The dev shell exports `CARGO_TARGET_DIR=$HOME/disp/cang-build/target/<checkout>`
(one directory per checkout, named after the git root) unless the caller already
set it. It sits on the `~/disp` btrfs volume, not under `~/.cache`. Two copies of
the tree then never serialise on one cargo lock, and the checkout stays free of
the multi-GiB `target/` that `nix develop path:$PWD` and
`nix build path:$PWD#container` would otherwise copy into the store: the ordinary
git flake copy skips `target/` because it is in `.gitignore`, but a `path:` input
has no such filter. `cargo clean` in that directory is the lever when the build
output outgrows the disk.

## Build outputs

Source builds of the host package compile libkrun's Rust API from the fork
checkouts the flake pins as its `libkrun-src`, `libkrunfw-src` and
`rutabaga-gfx-src` inputs, kept in `flake.lock`; `nix/pkgs/workspace-src.nix`
grafts them into `deps/` of the workspace source, so a Nix build needs no
submodules - not from a local checkout, not in CI, and not for a `github:`
consumer. The `deps/libkrun`, `deps/libkrunfw` and `deps/rutabaga_gfx` submodules
stay for in-tree `cargo` builds (the workspace `[patch]` points libkrun's
`rutabaga_gfx` dependency at the third one), so a fresh checkout still wants
`git submodule update --init --recursive` before `cargo build`. A local fork edit
goes to the input instead of the checkout:
`nix build .#cang --override-input libkrun-src "git+file://$PWD/deps/libkrun"`
(or `rutabaga-gfx-src`, `libkrunfw-src`).

- `.#cang`: compile the workspace Rust host package with `$out/bin/cang` as a
  raw dynamic ELF. libkrun is *compiled in* from the `libkrun-src` input grafted
  into `deps/libkrun` (the `cang-libkrun` crate binds libkrun's Rust API), so
  this output builds libkrun too - it needs the bindgen hook, `pkg-config`,
  `virglrenderer`, `gbm` and the musl guest init blob
  (`nix/pkgs/libkrun-source.nix`). Runtime helpers
  are installed under `$out/libexec/cang-helpers`, the firmware
  (`libkrunfw.so*`) under `$out/lib/cang` with an `$ORIGIN/../lib/cang` rpath on
  the binary, and cang needs no wrapper script or duplicate payload.
- `.#cang-dev`: the same host package built against libkrunfw compiled from the
  `libkrunfw-src` input instead of the pinned release asset
  (`useLocalSource = true` in `nix/pkgs/libkrunfw.nix`), for local kernel
  configuration experiments; the kernel build is slow, so this target is only
  worth it for that. Point it at the checkout with
  `--override-input libkrunfw-src "git+file://$PWD/deps/libkrunfw"`.
- `.#cang-prebuilt`: install a pinned published neutral dynamic Linux `cang`
  asset as raw `$out/bin/cang`, patch ordinary ELF runtime dependencies with
  Nix, and provide the same package-relative helper and `$out/lib/cang`
  library layout as source-built `.#cang`. Its `relay-pump` helper is the
  release's second neutral asset (`cang-relay-pump-*`), fetched from the same
  pin instead of compiled from this tree. Assets published before cang linked
  libkrun still need `libkrun*.so` from the pinned `libkrun` package, which is
  why this packager keeps that wiring.
- `.#cang-render-server-env`: the host render-server environment
  (`CANG_MESA_LIBDIR`, `CANG_MESA_ICD`, `CANG_VULKAN_LOADER_LIBDIR`) a
  tree-built raw-ELF `.#cang` needs to find mesa and the Vulkan loader for
  `virgl_render_server`, as a sourceable `$out/render-server-env.sh`. The values
  are defined once in `nix/lib/render-server-env.nix`, which `.#cang-prebuilt`'s
  wrapper also bakes in; the file's assignments only fill unset variables, so a
  value the caller exported wins. `tools/chromium-cang-smoke` and
  `tools/virglrenderer-cang-smoke` source it, which is what lets their
  no-argument invocations run the default `.#cang`.
- `.#cang-musl`: static/musl `cang-guest-init` (and `cang-granted`) binaries
  for image/guest use. It intentionally does not build or expose `bin/cang`;
  the host `cang` binary is a dynamically linked ELF (libkrun itself is linked
  in statically, but libc and the GPU stack are not), and it opens
  `libkrunfw.so` from the package or dev shell runtime library path.
- `.#rmux-prebuilt`: install the pinned published Helvesec/rmux Linux release
  tarball for the current system. The cang image includes this package as
  `rmux` alongside Nixpkgs `tmux`.
- `.#rtk-prebuilt`: install the pinned published RTK release asset (currently
  pinned for `x86_64-linux`).
- `.#herdr-prebuilt`: install the pinned published `herdrdev/herdr` Linux
  release binary (static-PIE) for the current system. The cang image includes
  this package as `herdr` in the agent layer.
- `.#fresh-prebuilt`: install the pinned `sinelaw/fresh` static-musl Linux
  release tarball for the current system. The cang image includes this package
  as `fresh` in the agent layer.
- `.#waypipe-bin`: the guest image's `waypipe` - zeroqn/headless's published
  prebuilt release asset when one is pinned for the system, otherwise Nixpkgs'
  own build. The image ships it as the guest's `waypipe` (what `cang --waypipe`
  execs), and a host installs the same output as the matching client, so both
  ends of the transport come from one build. See `nix/lib/waypipe-cang.nix`.
- `.#zvec-grep` (`x86_64-linux`): the Rust `zg`, the rewrite in the pinned
  `zvec-ai/zvec-grep` revision's `rust/` workspace, which the agent layer ships
  as `zg`. Upstream publishes no Rust binary (its release assets and platform
  npm packages are the TypeScript build), so `nix/pkgs/zvec-grep.nix` compiles
  it against the pinned `zvecRustLib` C API release asset and Nixpkgs' ONNX
  Runtime and `nix/lib/zvec-grep-cang.nix` prefers cang's published prebuilt of
  that derivation when one is pinned for the system. Built with
  nixpkgs-unstable, which tracks the Rust and ONNX Runtime versions zg's
  workspace is released with (`rust-version = "1.98"`, ONNX Runtime 1.27 API);
  it is the only package that comes from unstable.
- `.#zvec-grep-release-build`: the source build of the same derivation, which
  `.github/workflows/build-zg.yml` builds, tars and publishes as the per-system
  release assets that `.#zvec-grep` then consumes as a prebuilt.
- `.#dolt-prebuilt`: install the pinned `dolthub/dolt` Linux release tarball
  binary for the current system. The cang image includes this package as
  `dolt` in the agent layer.
- `.#beads-prebuilt`: install the pinned `gastownhall/beads` Linux release
  tarball binary for the current system, patched with Nix to use the image's
  glibc and libstdc++. The cang image includes this package as `bd` in the
  agent layer.
- `.#monty-prebuilt` (`x86_64-linux`): install the pinned published
  `@pydantic/monty-linux-x64-musl` npm tarball's `monty` worker (the sandboxed
  Python interpreter the RLM extension spawns), a static-PIE musl binary that
  needs no interpreter or store library patching. The image includes this
  package as `monty` in the agent layer and exports `MONTY_BIN` pointing at it,
  so the extension uses the store worker instead of the platform package it may
  find in `node_modules`. Pin the version in lockstep with the `@pydantic/monty`
  JS client: client and worker reject each other over a protocol-version
  mismatch.
- `.#libkrunfw`: install the pinned `zeroqn/libkrunfw` release asset for the
  current system.
- libkrun itself has no package output any more. `.#cang` compiles libkrun's
  Rust API from the `libkrun-src` input (see the source-build note above), so
  there is nothing to pin or install: that input's revision is the version, it
  lives in `flake.lock`, and it moves together with the `deps/libkrun` submodule
  pointer - see
  [the maintenance procedure](maintenance.md#updating-the-libkrun-fork).
- `.#virglrenderer`: cang's virglrenderer. It is the prebuilt release asset
  `.github/workflows/build-virglrenderer.yml` publishes when one is pinned for
  the system **and** built from the pinned revision
  (`nix/lib/virglrenderer-cang.nix`'s `prebuiltIsCurrent`), otherwise the nixpkgs
  `virglrenderer` at the upstream revision
  pinned in `nix/pins.nix` (`virglrendererSource`) with this repo's host-side
  patches (`virglrenderer-enum-26.patch`,
  `virglrenderer-gbm-layout-linear-modifier.patch`,
  `virglrenderer-encode-raw-headers.patch`,
  `virglrenderer-encode-upload-fence.patch`,
  `virglrenderer-linear-surface.patch` and the two halves of the B-frame fix,
  `virglrenderer-encode-caps.patch` and
  `virglrenderer-encode-reference-frames.patch`, plus the rate-control pair
  `virglrenderer-encode-rate-control.patch` and
  `virglrenderer-encode-rate-control-config.patch`; the source build lives in
  `nix/lib/virglrenderer-patched.nix`, the selector in
  `nix/lib/virglrenderer-cang.nix`). Host-side only: cang links
  `libvirglrenderer.so.1` and the `virgl_render_server` helper is symlinked from
  this package, so the cang packages already ship it; downstream flakes that
  build their own host vrend/libkrun stack should consume this output instead of
  nixpkgs' `virglrenderer` (`overlays.default` makes that substitution). The
  encode patch is the host half of the guest VA-API encode fix - it submits the
  guest client's packed parameter sets to the host's VA driver - and needs the
  image-local guest driver described below.
- `.#virglrenderer-release-build`: the source build of the same patches, which
  `.github/workflows/build-virglrenderer.yml` builds, tars and publishes as the
  per-system release assets that `.#virglrenderer` then consumes as a prebuilt.
- The guest's VA-API driver is not a flake output: it is image-local. The
  image's mesa is a prebuilt binary drop that cannot be patched, so
  `nix/lib/systems.nix` builds `mesaVaApi` (nixpkgs' mesa with only the `virgl`
  gallium driver, plus `mesa-virgl-encode-raw-headers.patch`,
  `mesa-virgl-encode-caps.patch` and `mesa-virgl-rbsp-bounds.patch`), `nix/image/layers.nix`
  exposes it as the `cang-va-runtime` driver directory and the image links that at
  `/usr/lib/cang-va-runtime`, which guest-init puts first in
  `LIBVA_DRIVERS_PATH`. It is the guest half of the host `virglrenderer`
  encode patch above, and needs that patch on the host side; the image's GL and
  Vulkan keep using the pinned prebuilt mesa.
- `.#container-lib-policy-seccomp-json`: install the pinned
  `containers/container-libs` `common/pkg/seccomp/seccomp.json` policy at
  `share/containers/seccomp.json` for downstream flakes or image reuse.
- `.#container`: cang guest image archive (`cang.tar.gz`, a Docker archive)
  named `localhost/cang:latest`; includes rootless Podman tooling such as
  Podman, crun, netavark, aardvark-dns, passt, and docker-compose, and Nix
  formatting tooling such as `nixfmt`. Host image loading uses
  `cang images import <archive>`; the devShell and flake outputs expose no host
  Podman or image-build package, so downstream flakes take Podman from nixpkgs
  directly when needed.

### Image layer layout

`nix/image/layers.nix` builds the image from `dockerTools.buildLayeredImage`'s
layering pipeline: `split_paths` moves a named root and its exclusive closure
into its own layer, and `limit_layers` keeps the first `budget - 1` groups while
merging every group after them into one layer that `reverse` then puts at the
bottom of the image. The budget (`cangImageMaxLayers - 1`) therefore has to stay
above the number of groups the pipeline emits; below it, the toolchain layers
collapse into the bottom layer, which is how a single 3.8 GiB layer holding the
base rest, the C/C++ toolchain and the Rust toolchain came about, and every input
change re-shipped it whole. A repository test fails if the budget no longer
exceeds twice the number of `split_paths` stages.

Two kinds of content are deliberately not in that shared bottom layer:

- the guest-init binary (`cangInitLayerPaths`), and
- the five compat wrappers that name it (`compatLayerPaths`: `nix`, `podman`,
  `docker`, `docker-compose`, `cang-as-dev`), whose store path changes with every
  cang version bump because they embed `${cangMuslPackage}`. `split_paths` gives
  a group its exclusive closure too, so that layer also carries the `nix`,
  `podman`, `docker` and `docker-compose` packages - about 98 MiB, moved there
  from the bottom layer it would otherwise be pinned by, and re-shipped on a
  bump along with the 3.4 MiB guest-init layer and the config layer. Measured
  0.21.0 -> 0.21.1: 13 of 16 layer tars byte-identical, 112.9 MiB re-shipped
  instead of the 3.9 GiB the merged bottom layer used to cost.

Anything else version-coupled belongs in `compatLayerPaths`, not in the base rest.

Keep a GC root for the image archive until you import it: an unrooted
`nix build .#container` output is not protected, so `nix-collect-garbage` can
delete `cang.tar.gz` before `cang images import` reads it. Build with
`nix build .#container -o <path outside the store>` and keep that symlink until
the import succeeds. Once imported, the image lives in cang's shared image store
and digest-keyed btrfs snapshot cache under its state root, so collecting the
flake output no longer affects it. If the guest reports a dangling
`/usr/lib/cang-va-runtime`, the image is stale or was built without that layer:
rebuild and re-import it. A dangling `/usr/lib/cang-va-runtime` makes the
guest's VA driver lose cang's encode patch and every `h264_vaapi` encode stalls
at `frame= 0` (see
`docs/wayfinder/guest-vaapi-video/notes/encode-measurement-hazards.md`).

## Host VA-API driver override (opt-in)

The image's guest VA driver is the guest half of cang's encode fix; the host half
is a mesa patch (the RBSP bound) in *the host's own* VA-API driver. A host that
applies `cang.overlays.default` (or installs
`packages.<system>.mesa-cang`, a prebuilt or source mesa carrying the same
patches) has a patched *system* mesa, needs no redirect, and the VM worker loads
it normally.

A host that cannot apply the overlay - a non-NixOS host, or one whose mesa is not
the nixpkgs one - points the worker at a driver it built itself rather than
rebuilding cang:

```sh
CANG_VA_DRIVER_PATH=<mesa>/lib/dri ./result/bin/cang --gpu=drm -- ...
```

`CANG_VA_DRIVER_PATH` is a `:`-separated directory list, like
`LIBVA_DRIVERS_PATH`, and is the only variable that works: the VM worker is
exec'd through `unshare --keep-id`, which puts glibc in secure-execution mode,
where libva's `secure_getenv("LIBVA_DRIVERS_PATH")` ignores it. cang's interposer
reads its own knob with plain `getenv`, and rewrites only libva's
`<name>_drv_video.so` `dlopen`; every other library still opens normally. The
worker inherits the variable through the whole launch path (`cang` helper, the
`unshare --keep-id` exec, the VM worker and the sandboxed child it forks). When
the knob is unset the package-relative default `<prefix>/lib/cang/dri` is used.

cang deliberately does not bundle mesa - its VA driver closure is roughly 1 GiB -
and does not install a driver into `<prefix>/lib/cang/dri`, so the default only
applies to a package that ships its own. The redirect is defensive as well: a
candidate is used only when it loads and exports the `__vaDriverInit_*` entry
point libva looks for. An unset knob, a configured directory with no
`<name>_drv_video.so`, an unloadable file, and a valid library that is not a VA
driver all fall through to the caller's original path, so the worker keeps using
the system driver and the encode still runs. A rejected override is reported once
on stderr. See
`docs/wayfinder/guest-vaapi-video/tickets/08-cqp-encode-hangs.md` for the measured
arm matrix.

## Nix store / DB diagnostics

`nix build .#container` depends on a static image metadata linter before running
the layered image build command. To run only that linter:

```bash
nix build .#checks.$(nix eval --raw --impure --expr builtins.currentSystem).container-nix-db-metadata
```

The check compares store paths referenced by the image Docker config/env against
the `pkgs.closureInfo { rootPaths = layers.imageContents; }` store-path list.
That is the same closure Docker Tools loads into the image Nix DB when
`includeNixDB = true`. It fails fast when image metadata can pull a store path
into `/nix/store` without that path being covered by generated image Nix DB
metadata. This check does not inspect or mutate the host Nix DB.

Inside a cang container, run the packaged live DB scanner manually:

```bash
cang-nix-store-db-check
```

The runtime checker compares present `/nix/store/<hash>-name` entries with
`nix path-info --all`, ignores the internal `/nix/store/.links` link farm and
transient `*.lock` files, and prints `nix-store --verify-path` evidence for
present-but-invalid paths. When the libkrun Nix disk upperdir is visible at
`/run/cang/nix-disk/upper`, failures also compare each invalid store object
with `/run/cang/nix-disk/upper/store/<name>` and report whether that store-layer
object is present in the upperdir or not found there. This is store-layer
evidence only, not root-cause proof: absence from the upperdir is not proof that
lower image metadata is correct or that the lower image is at fault. It is
diagnostic only and never repairs or mutates the Nix DB.

## `/nix` store generations and reconciliation

A workspace `/nix` is an overlay whose `upper` survives image generations while
its `lowerdir` is one image. Two mechanisms keep that pair coherent; the first
prevents the drift, the second heals it if something else creates it.

### Seeding a new generation (host)

When `cang` acquires the workspace overlay lease and the image digest or
`lowerdir` differs from the recorded generation, it replaces the generation
directory wholesale:

1. **`btrfs subvolume snapshot <generation> <generation>.new`** — constant time,
   extents shared, ownership preserved by the filesystem. Measured on a
   devshell-scale workspace upper (2501 store paths, 150 688 inodes, 3.0 GB):
   **~25 ms and 0 bytes** per image move, against 10 s for the per-file clone it
   replaced and 23 s for a byte copy. A plain-directory generation (an older
   workspace, or a state root that is not btrfs) is cloned once with the
   per-file strategy below and becomes a subvolume afterwards.
2. **Both DBs are staged at the generation's root**, the one directory the host
   owns: the previous generation's at `upper/.cang-previous-db` for the guest to
   merge, and the new image's at `upper/.cang-image-db` for the guest to install.
   The host cannot write inside `upper/var/nix` — after a guest has run nix those
   directories belong to the guest's uid, and a snapshot preserves that.
3. The previous generation is retired (`btrfs subvolume delete`, ~20 ms) and the
   overlay `work`/`merged` directories are recreated empty.

Each generation is therefore **one directory holding `upper`, `work` and
`merged`** (and, on btrfs, one subvolume). That layout is what makes the
snapshot possible: overlayfs requires `upperdir` and `workdir` on the same
filesystem, so keeping them inside one subvolume satisfies it by construction —
a subvolume *at the upper itself* does not, and made every copy-up fail with
`EXDEV`. The lease and its state live beside the directory
(`nix-overlay.lease.{lock,state}`), never inside it, because the directory is
replaced on every image move.

The clone fallback, used when the state root is not btrfs, prefers the cheapest
mechanism per file: a hardlink where the kernel allows it, else a reflink
(`ioctl(FICLONE)` for an anonymous file, shared extents), else a copy. The
reflink tier is what carries a store: `fs.protected_hardlinks` (the kernel
default) refuses to hardlink a file the caller does not own, and after a guest
has run every store object belongs to its uid.

`--profile` reports which happened as `nix_overlay_seed: fresh | reused | seeded`.

### A layer-spanning share needs verified inode identity

The overlay's two layers can have independent inode spaces — the image's `nix`
tree and the workspace upper are both btrfs subvolumes, and both number their
inodes from 257 — while the overlay reports one synthesized `st_dev`. The
virtio-fs server keys its inode cache on `(st_ino, st_dev, mnt_id)`, so it
verifies a hit against the object the caller is looking at (kind, size,
timestamps, link count) and, when two objects share a key, registers the
colliding one by nodeid only instead of evicting the incumbent. Without that,
a guest's write to a freshly created file lands on an unrelated directory
(`EISDIR`) or a store path keeps another object's bytes. Covered live by
`tools/nix-generation-smoke`.

### The guest finishes the generation switch

The two staged DBs are the guest's half of the job, done in `nix prep` before
`nix-daemon` starts:

1. `install_staged_image_db()` — the image's DB becomes the live one (it is what
   matches the `lowerdir` just mounted), and the dead daemon's
   `var/nix/daemon-socket` and `var/nix/temproots` are dropped with it.
2. `cang-nix-store-repair --import-db /nix/.cang-previous-db/db.sqlite
   --purge-only` — the previous generation's rows are merged in as a union (so
   every store object the snapshot carried stays addressable by Nix) and rows
   whose object went with the old image are deregistered, entirely offline
   because fetching what the old image supplied is the download the snapshot
   exists to avoid. The parked copy is removed once the merge succeeds.

Both steps are idempotent and best effort: a store problem never keeps the VM
from booting.

### The daemon's socket lives on the guest's tmpfs

`nix-daemon` binds `/run/cang/nix-daemon/socket`, and `cang-guest-init` exports
that path as the session's `NIX_REMOTE`, not
`/nix/var/nix/daemon-socket/socket`. `/nix` is a stacked filesystem in every
launch — virtio-fs over the host's composed overlay by default, a kernel overlay
over the block lower for a `--workspace-disk` launch — and a unix socket bound on
one can lose its path binding: the path then resolves to an inode that is not the
one the daemon bound, so every client fails with `ECONNREFUSED` while the daemon
is still alive and still listening, and it never recovers in that boot. `/run/cang`
has no layer under it.

The default path still has to work, because `--store daemon` (and anything built
on `nix-daemon`'s own default) means `/nix/var/nix/daemon-socket/socket`. Prep
replaces whatever a previous boot left there with a symlink to the tmpfs socket:
a symlink is not a socket, so it has no binding to lose, and both spellings reach
the same daemon.

What "prep is ready" asserts changed with it. It used to be a socket *inode*,
which a daemon whose binding is gone still satisfies. Prep now asks the daemon
over its own protocol — `nix store info --store "$NIX_REMOTE" --json`, each
attempt bounded by `timeout 5` so a daemon that accepts and then never answers
cannot hold prep — up to ten attempts half a second apart, and on the first answer
that never comes it drops the socket node, restarts the daemon once, and checks
again. A daemon that still
does not answer is logged in `/run/cang/nix-prep.log` (`cang-guest-init:
warning: nix-daemon does not answer on ...`) and the session continues: a broken
daemon must not take down a session that never uses nix.

### Reconciling a drifting store

If the merged DB still names a path the merged store lacks — a store emptied by
something other than an image move — guest-init runs the reconciler before it
starts the daemon, by calling:

```bash
cang-nix-store-repair
```

For every registered-but-absent path it first fetches the object into a scratch
store and copies it into `/nix/store`, then verifies it with
`nix-store --verify-path`. The DB row already carries the right `narHash`, so
this restores consistency without disturbing the workspace upper cache, without
refetching the image closure, and without losing `Refs` edges. Only a path no
substituter can supply is deregistered (`Refs`, `DerivationOutputs` and
`ValidPaths` rows in one transaction) so Nix substitutes or rebuilds it on next
use instead of trusting a stale row. Present-but-unregistered paths are reported
and left alone: they are inert, and Nix reclaims them when it substitutes over
them.

```bash
cang-nix-store-repair --dry-run          # report drift, repair nothing
cang-nix-store-repair --scratch /var/tmp/repair --keep-scratch
cang-nix-store-repair --import-db /nix/.cang-previous-db/db.sqlite --purge-only
```

The validity and presence sets are read from the Nix DB and a directory scan
(11 ms and 18 ms on a 1.8k-path guest store), not from `nix path-info --all`,
which costs seconds on the same store — so a healthy boot pays almost nothing
for the check.

Exit status is `0` when nothing is left to repair, `1` when paths remain absent,
and `69` when the store or the tools are unavailable. The reconciler never
deletes store objects and never runs a GC.
