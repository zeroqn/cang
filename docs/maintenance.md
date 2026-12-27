# Maintenance helpers

Pinned-asset refresh scripts for `nix/pins.nix`, run from the dev shell
(`nix develop`).

Refresh pinned cang prebuilt release metadata in `nix/pins.nix` from a neutral
raw-ELF release. The updater rejects wrapper-script assets, legacy
flake-locked names, and payloads containing concrete
`/nix/store/<hash>-...` references.

A cang release publishes two such assets - `cang-<arch>-unknown-linux-gnu` and
`cang-relay-pump-<arch>-unknown-linux-gnu`, the workspace reverse share's host
half - and the updater pins them together: it validates both payloads first and
writes both or neither, so `.#cang-prebuilt` can never be pinned to a cang ELF
whose matching pump was not published.

`sha-*` releases are rolling dev artifacts: the release workflow keeps the 20
newest and never deletes versioned releases, so re-run this updater before a
pinned `sha-*` release ages out. A permanent `v<version>` release is never
pruned and names its asset after the tag, so pin a released artifact with
`--tag`; the updater derives the `cang-<tag>-<arch>-unknown-linux-gnu` name
from the tag:

```bash
nix develop --command ./scripts/update-cang-prebuilt.sh
nix develop --command ./scripts/update-cang-prebuilt.sh --tag v0.9.0
```

This updater only re-pins an artifact that is *already published* (it downloads
from GitHub Releases). Cutting a new cang release records the pin before the asset
exists, so follow the [cang release scheme](#cang-release-scheme) below instead.

Refresh pinned RTK prebuilt release metadata in `nix/pins.nix`:

```bash
nix develop --command ./scripts/update-rtk-prebuilt.sh
```

Refresh pinned Helvesec/rmux prebuilt release metadata in `nix/pins.nix`:

```bash
nix develop --command ./scripts/update-rmux-prebuilt.sh
```

Refresh pinned `dolthub/dolt` prebuilt release metadata (tag and per-system
asset hashes) in `nix/pins.nix`:

```bash
nix develop --command ./scripts/update-dolt-prebuilt.sh
```

Refresh pinned `gastownhall/beads` prebuilt release metadata (tag and
per-system asset hashes; release asset names embed the tag without its leading
`v`) in `nix/pins.nix`:

```bash
nix develop --command ./scripts/update-beads-prebuilt.sh
```

Refresh pinned `@pydantic/monty-linux-x64-musl` worker metadata (version, tarball
asset name, and SRI hash) in `nix/pins.nix` from the npm registry:

```bash
nix develop --command ./scripts/update-monty-prebuilt.sh
```

`nix/pins.nix` also pins cang's `virglrenderer` source revision, and
`.github/workflows/build-virglrenderer.yml` builds that revision with this repo's
patch set and fills the per-system prebuilt asset (name and SRI hash). The pin is
normally written by that workflow; refresh it by hand to re-pin an already
published asset:

```bash
nix develop --command ./scripts/update-virglrenderer-prebuilt.sh
```

### Updating the Rust toolchain

The toolchain is the `fenix` flake input, not a nixpkgs pin, so it is bumped with
a lock update rather than an edit:

```bash
nix flake update fenix
nix develop --command rustc -V          # the dev shell's toolchain
nix develop --command cargo fmt --check
nix develop --command cargo clippy --all-targets --all-features -- -D warnings
nix develop --command cargo test
nix develop --command cargo deny check
```

A toolchain bump can surface new lints (`-D warnings` turns them into failures),
new `rustfmt` formatting, and differing `cargo deny`/advisory findings - run all
four gates above in the same commit as the lock change. Do not change
`cargoDeps`: the vendor hash is a function of the lock file, and vendoring stays
on nixpkgs' `rustPlatform` (`docs/build.md`, "Rust toolchain and linker"). A very
recent fenix revision may not be pushed to the `nix-community.cachix.org`
substituter yet, so the first build after a bump can build fenix's wrapper
derivations locally; the Rust release tarballs are fetched either way.

The guest image's rust layer takes the same toolchain from the same input, so a
bump moves the dev shell, `nix build .#cang` and the guest together; nothing else
needs editing. `wild`, `cargo-deny`, `rust-analyzer` and `sccache` are separate
nixpkgs(-unstable) packages and do not move with it.

### pi and bun: one AOT release

The image's `pi` is stock upstream pi compiled ahead of time (`bun build
--compile --aot`), and the image's `bun` is the canary that compiled it. Both
are per-system assets of one `pi-v<version>` release of
`zeroqn/pi`, described by that repository's `tui/flake.nix` and its
`tui/nix/manifest.nix`, so cang takes them as one pinned pair
(`piAotRelease` in `nix/pins.nix`) rather than building pi from source. The pin
lists exactly the systems that manifest lists - x86_64-linux alone for
`pi-v1.12.0-r1`, which publishes no aarch64 asset - and a system without an entry
makes `pi`/`bun` refuse to build instead of pairing artifacts the release does
not ship:

- `nix/pkgs/pi-aot.nix` installs the released executable and the assets beside
  it, and wraps it with `PI_PACKAGE_DIR` (pi's own escape hatch for where its
  package directory is), the native addon runtime directory (`LD_LIBRARY_PATH`)
  and the ONNX Runtime ABI shim (`ONNXRUNTIME_LIB_PATH`). See
  [ADR 0009](adr/0009-pi-extension-cxx-runtime-delivery.md).
- `nix/pkgs/bun-aot.nix` installs the canary archive. It is the only Bun line
  with the AOT compiler, and it is newer than every release whose embedded root
  store trusts the compromised eMudhra/emSign intermediates
  ([CVE-2026-111943](https://github.com/oven-sh/bun/pull/46159),
  [NixOS/nixpkgs#577354](https://github.com/NixOS/nixpkgs/pull/577354)) - a bun
  binary carries that store inside it, and so does every binary compiled with it.

Both packages are built with the flake's nixpkgs-unstable set, because the shim
pi exposes is linked against that glibc.

The terminal client is the same repository's other release stream, and it is a
second pin rather than a second field of this one: `tui-v<version>` publishes the
client (`pi-tui-<version>-<system>.tar.gz`, `rpi`) on its own schedule, so a
client release never waits for a pi one and a pi release never carries a
half-finished client. `piTuiRelease` in `nix/pins.nix` pins that asset, and
`nix/pkgs/pi-tui.nix` installs the released `rpi` wrapped with
`PI_TUI_HOST=<pi>/bin/pi --mode rpc` - the client has no host flag and otherwise
falls back to whatever `pi` its `PATH` finds, and `--mode rpc` is part of that
line because the client adds no mode of its own. The wrapper is the pairing: the
two pins move independently, but a guest's `rpi` always starts the host the pin
describes. `checks.<system>.pi-tui-contracts` (generated for the systems the
client pin lists) asserts the version and that the variable reaches the client's
process.

To move to a new release, run the updater described under "Refresh the pinned
zeroqn/pi AOT host" above. It reads the per-system `pi-aot`/`bun-aot` entries of
that release's `tui/nix/manifest.nix` (the file its flake publishes, which is
also what decides that two x86_64 canaries the same release carries), records
each hash after checking the download against both the manifest's hash and the
digest GitHub reports for the asset, and then builds `.#bun` from the new pin to
read the executable's own `--version` and `--revision` into
`bunVersion`/`bunRevision` - the archive's canary-date label says nothing about
either. `checks.<system>.bun-aot-version` (generated for the systems the pin
lists) and the image's `bunContracts` fail when the image's bun is not exactly
that pair.

### The virglrenderer decode parameter buffers

cang's `virglrenderer-decode-slice-params.patch` clears the decode's VA parameter
buffers (`VAPictureParameterBufferH264`, `VAIQMatrixBufferH264`,
`VASliceParameterBufferH264`) before vrend fills them, and fills in the members
the H.264 syntax it is handed cannot answer: the picture's macroblock geometry and
the slice's type, the latter read from the first coded slice NAL.

Upstream vrend fills only the members the picture descriptor carries, so the rest
of each buffer holds whatever the stack held. radeonsi reads the slice type from
that buffer and refuses a picture whose `slice_type % 5` is not 2 (I) while it
holds no reference frame of its own, so a `P` value left on the stack costs the
opening pictures of every decode and the surface comes back cleared - which
presents as a guest VA-API decode that depends on unrelated timing (an unpatched
vrend with upstream libkrun's vsock rxq drain decodes to grey, without it to the
source).

The pinned prebuilt asset carries this patch: a patch-set change moves the asset
name (`nix/pins.nix`'s `virglrendererPrebuiltRelease`, whose version ends in the
patch set's hash), and `.github/workflows/build-virglrenderer.yml` rebuilds the
asset and commits the moved pin on the same push. `nix/lib/virglrenderer-cang.nix`
therefore ships the prebuilt, and falls back to the source build only for a
system the release has no asset for.


libkrun itself is no longer pinned as an asset: cang links libkrun's Rust API
compiled from source (see the next section), so `nix/pkgs/libkrun.nix`,
`scripts/update-libkrun.sh`, the `libkrunRelease` pin and the
`libkrun-loadable` check were removed. The fork's C-ABI release assets keep
being published for third parties; cang does not consume them.

### Updating the libkrun fork

Two references name a libkrun revision, and they have to move together:

- the `deps/libkrun` **submodule pointer**, which is what in-tree `cargo` builds
  (the devshell and CI's `cargo` steps) compile, and
- the `libkrun-src` **flake input**, which is what every Nix build compiles:
  `nix/pkgs/workspace-src.nix` grafts it into `deps/libkrun` of the workspace
  source, because a flake's own source cannot carry submodule contents.

A libkrun update is therefore:

1. Move the pointer (`git -C deps/libkrun fetch` + `checkout`, or a fork branch
   update), then `git add deps/libkrun` here - flake builds only see tracked
   files. **Publish the fork commit before cang's CI builds it**: both references
   resolve a SHA on `zeroqn/libkrun`, so a commit checked out locally but never
   pushed fails CI's `git submodule update` ("Fetched in submodule path
   'deps/libkrun', but it did not contain <sha>") and every Nix build that
   fetches `libkrun-src`, while the local tree builds fine. Push the fork's
   `cang` branch (and its `v<BASE>-cang.<n>` tag when that revision is a release
   tip) first, in that order.
2. Point the input at the same revision: `nix flake update libkrun-src`, then
   compare `flake.lock`'s `libkrun-src` rev with
   `git submodule status deps/libkrun`. A mismatch means Nix builds and in-tree
   `cargo` builds compile different libkrun revisions.
3. Refresh `Cargo.lock` for the new graph (`nix develop --command cargo build`)
   and commit it.
4. Refresh both vendor hashes, taking the value from the build's hash-mismatch
   error: `cargoDeps` in `nix/pkgs/cang-rust.nix` (cang's whole graph) and
   `krunInitCargoDeps` in `nix/pkgs/libkrun-source.nix` (the musl guest-init
   blob, which is not a workspace member and vendors from its own
   `init/init-binary/Cargo.lock`). `nix build .#cang` reports whichever
   mismatches first.
5. Re-verify with a live boot and **all five** smokes, not just a green build:
   `tools/chromium-cang-smoke` (GPU and `--waypipe` modes),
   `tools/virglrenderer-cang-smoke` (the Chromium smoke plus its VA-API
   encode/decode arms and host-side attribution),
   `tools/zg-vulkan-cang-smoke` (`zg` indexing a workspace with its
   qwen3-embedding-0.6b GGUF on the guest's venus device, scored on device,
   fallback, retrieval and throughput: a venus memory-window regression falls
   back to the CPU silently and only this smoke sees it),
   `tools/nix-lower-cang-smoke` (the two `/nix` modes: the block pair a
   `--workspace-disk` launch derives - engagement, the cold-read page loss and the
   speed it exists for - and the host-composed overlay a launch with no workspace
   disk keeps) and
   `tools/nix-generation-smoke` (a workspace `/nix` moving between two images:
   the generation is a btrfs subvolume, the move seeds it by snapshot, and the
   guest's DB merge keeps every store path valid). Chromium/venus being green
   does not cover the vrend VA-API path: the first re-base release after PR 889
   shipped with Chromium passing and the guest's hardware decode blank - see
   `wayfinder/libkrun-main-rebase/tickets/15-pr-889-breaks-vaapi-decode.md`.
   A virtio-fs change must ship with the generation smoke green: the fork's
   inode cache is what a layer-spanning `/nix` share exercises.

### Updating the rutabaga_gfx fork

libkrun's GPU device is what asks rutabaga for the virglrenderer flags, so cang's
`VIRGL_RENDERER_USE_VIDEO` request (`--gpu=drm`'s VA-API video) only reaches
virglrenderer if rutabaga exposes the bit. Upstream `magma-gpu/rutabaga_gfx`
stops at `VIRGLRENDERER_DRM`, so the dependency is the `zeroqn/rutabaga_gfx` fork
branch `cang`: upstream `main` plus `VIRGL_RENDERER_USE_VIDEO`,
`VirglRendererFlags::use_video` and `RutabagaBuilder::set_use_video`.

The fork tags each shipped tip permanently as `v<upstream version>-cang.<n>`
(currently `v0.1.85-cang.1`). The input follows the branch, so `flake.lock` pins
a revision; the tag is what says which upstream base that revision sits on,
because the branch is re-based onto every upstream `main` move. A lock node
cannot carry a revision and a tag at once (`nix` rejects "contains both a commit
hash and a branch/tag name", and a tag-only node is "unlocked ... checked by NAR
hash"), so the tag is recorded here and in `flake.nix`'s comment: keep the
lock's `locked.rev` equal to the commit the tag names.

cang compiles it the way it compiles libkrun - from a checkout in `deps/`, not
from the revision libkrun's own manifest names:

- `deps/rutabaga_gfx` is a **submodule** of the fork (branch `cang`). It is what
  an in-tree `cargo` build compiles, through the
  `[patch."https://github.com/zeroqn/rutabaga_gfx"]` block in the workspace
  manifest, and what cang's `Cargo.lock` records (the patched packages carry no
  source).
- `rutabaga-gfx-src` is the **flake input** a Nix build compiles: the revision
  arrives in `flake.lock`, and `nix/pkgs/workspace-src.nix` grafts it into
  `deps/rutabaga_gfx` for the same reason libkrun is an input (a flake's own
  source cannot carry submodule contents). Its `url` follows the `cang` branch,
  like the other two fork inputs, and its `locked.rev` is the commit the
  permanent tag names.

Three references name a rutabaga revision and move together: the
`deps/rutabaga_gfx` **submodule pointer**, the `rutabaga-gfx-src` **input**, and
the rev in `deps/libkrun/src/devices/Cargo.toml` (twice: `[dependencies]` and
`[target.'cfg(target_os = "linux")'.dependencies]`). That last one is libkrun's
own default, used by the fork's own builds and rolling releases, so it must stay
at a commit that has the flag even though cang's build patches over it. A new
upstream base adds a fourth: the permanent tag naming that tip.

A rutabaga update is therefore: rebase the fork's `cang` branch onto the new
upstream `main` and push it, cut and push the permanent tag for that tip
(`git -C deps/rutabaga_gfx tag -a v<upstream version>-cang.<n> <sha>`, its
message naming the upstream base and the fork patch), fetch the submodule and
check out the same commit (`git -C deps/rutabaga_gfx fetch && git -C
deps/rutabaga_gfx checkout <sha>`), `git add deps/rutabaga_gfx`, move libkrun's
rev to that commit as a libkrun fork commit and follow "Updating the libkrun
fork" above, then `nix flake update rutabaga-gfx-src` (it re-pins the lock to
the branch head - check that revision is the tag's commit), refresh `Cargo.lock`
and the `cargoDeps` vendor hash. `krunInitCargoDeps` does not move: the musl init blob's lock has no
rutabaga. A *local* rutabaga patch needs no fork commit, no tag and no hash
refresh - the in-tree `cargo` build already reads the submodule, and
`--override-input rutabaga-gfx-src "git+file://$PWD/deps/rutabaga_gfx"` covers a
Nix build.

### Re-basing the libkrunfw guest kernel

`deps/libkrunfw` bundles a kernel whose base is two variables in the `Makefile`
(`KERNEL_VERSION` + `KERNEL_REMOTE`, and `KERNEL_HARDENED_VERSION`), mirrored by
`kernelVersion`/`kernelHardenedVersion` and two hashes in
`nix/pkgs/libkrunfw.nix`. Moving the base is a patch-series re-base, not a
version bump:

1. Apply the current series to a pristine checkout of the **old** kernel as a
   commit series (`git am patches/0*.patch`), import the **new** kernel's
   pristine tree as an unrelated root commit, and replay with
   `git rebase --onto <new> <old> series`. Git then resolves the mechanical drift
   itself and stops only on real conflicts; commits whose content is already
   upstream come out empty - in the 6.12.109 → 7.2.7 re-base that removed nine
   patches wholesale (vsock dgram, virtio-CAN, virtio_rtc, virtgpu partial map,
   scanout import).
2. Port what conflicts, then regenerate the patch files with
   `git format-patch <new-base>..series` and renumber them - the `Makefile`
   applies `patches/0*.patch` in sorted order and then the hardened patch, and
   each of them has to apply on a pristine tree.
3. Refresh the x86_64 configs from the `.config` `olddefconfig` produces during
   a real build, and check the options cang needs survived (`CONFIG_UDMABUF`,
   `CONFIG_SECURITY_LANDLOCK`, `CONFIG_DRM_VIRTIO_GPU`, `CONFIG_FUSE_DAX`,
   `CONFIG_NFT_TPROXY`, `CONFIG_ZRAM`, `CONFIG_KVM`, `CONFIG_NR_CPUS`). There are
   four of them and they differ only in a handful of lines: `-kvm` is what cang's
   own `libkrunfw` build uses (lz4 kernel + deferred struct-page init), the
   release's plain `x86_64` swaps those two back to the upstream defaults (gzip,
   no deferred init), and `-lto`/`-kvm-lto` add `CONFIG_LTO_CLANG_THIN` for
   `MakefileLto`, which carries its own copy of `KERNEL_VERSION`, `FULL_VERSION`
   and `TIMESTAMP` - move those with the base, or the LTO assets keep being built
   from the old kernel under the new release tag.
   A local LTO build needs an *unwrapped* clang: nix's wrapped one feeds its own
   `--target`/`-nostdlibinc` into the kernel's flags and turns them into errors,
   and the final `-shared` link cannot find `crtn.o`. Build it as
   `make -f MakefileLto package HOSTCC=gcc HOSTCXX=g++ 'CLANG=clang -nostartfiles'`
   with `nixpkgs#llvmPackages.clang-unwrapped` and
   `nixpkgs#llvmPackages.bintools-unwrapped` on `PATH`; CI's stock clang needs
   none of that. `nix shell` supplies only `bin`, so a build outside `nix
   develop` also has to be handed, through the environment, what a devshell
   gives for free: libelf for `tools/objtool` (`CPATH` = `elfutils.dev`'s
   `include`, `LIBRARY_PATH` += elfutils' `lib`), the GCC library directories
   (`dirname "$(gcc -print-file-name=libgcc.a)"`, the same for `libgcc_s.so` and
   `libc.so` - the unwrapped clang has no configured GCC installation, so the
   final link otherwise fails with `unable to find library -lgcc_s`), and
   `PYTHONPATH` for pyelftools, which `bin2cbundle.py` imports
   (`python3Packages.pyelftools`'s `lib/python3.*/site-packages`).
4. Build the kernel (`make` in the fork checkout, or
   `nix build .#cang-dev --override-input libkrunfw-src path:$PWD/deps/libkrunfw`)
   and **boot a real guest** with the built firmware
   (`CANG_LIBKRUNFW_LIBRARY=<checkout>/libkrunfw.so.5` plus the harness in
   `docs/wayfinder/libkrunfw-kernel-rebase/notes/`). Re-base on that line's own
   branch, add an architecture to `release-arches` only once its config is
   refreshed and its build is verified, and cut and pin the fork release as in
   the scheme above.

Traps worth knowing, all found the hard way:

- **Virtualization feature bits collide with upstream.** The fork's
  `VIRTIO_GPU_F_FENCE_PASSING` and upstream's `VIRTIO_GPU_F_BLOB_ALIGNMENT` are
  both bit 5. Because the libkrun host offers bit 5 as `RESOURCE_SYNC` and has no
  blob-alignment config field, reading the bit as `BLOB_ALIGNMENT` left
  `vgdev->blob_alignment` at zero and the create-blob ioctl's
  `IS_ALIGNED(size, 0)` check rejected every blob - a dead GPU. Re-check every
  fork bit against the new kernel's `include/uapi/linux/virtio_*.h`.
- **Kernel-internal APIs drift under the patches.** In 7.x, `proto_ops.bind`/
  `.connect` take `struct sockaddr_unsized *` (`.getname` still takes
  `struct sockaddr *`), `__udp4/6_lib_lookup()` dropped the `udp_table`
  argument, and `v4l2_fh_add()`/`v4l2_fh_del()` take the `struct file *`. A
  three-way merge can also drop a closing brace or a `break` at a hunk boundary
  without complaining, so compile every touched file - the kernel build is the
  only check that matters.

- **A stable point release can backport a revert of the commit a fork patch
  extends.** linux-7.2.9 picked up upstream's `1e3b08de` (a revert of the 3D
  PRIME-import patch the fork's `CREATE_GUEST_HANDLE` hunk builds on,
  stable `bed76f2c0f9e`), so a hunk whose context was `if
  (!vgdev->has_resource_blob)` on 7.2.7 stopped applying on 7.2.10 - the new tree
  already read `if (!vgdev->has_resource_blob || vgdev->has_virgl_3d)`. Read the
  new base's actual file (`git.kernel.org`'s `plain/<path>?h=vX.Y.Z` is enough)
  and the stable `ChangeLog-X.Y.Z` for the revert, rather than assuming a
  patch-level bump only moves feature bits.
- **The release asset's hash is not reproducible across CI runs.** `tar czf`
  stores member mtimes, so re-running the publish workflow for the same commit
  re-uploads the same `libkrunfw.so.5.6.2` inside a `.tgz` with a different
  sha256. Pin only after the last workflow run for that tag has finished (a
  queued or re-triggered run `--clobber`s the assets and silently invalidates a
  pin taken earlier), and compare builds by the library's own sha256.

`deps/libkrunfw` works the same way: its **`libkrunfw-src` input** (the kernel
source `.#cang-dev` builds) moves with the **submodule pointer**, while the
*released* kernel bundle cang opens at run time stays the separate
`libkrunfwRelease` pin refreshed below. Neither fork checkout needs a commit to
be built against:
`nix build .#cang --override-input libkrun-src "git+file://$PWD/deps/libkrun"`
(or `libkrunfw-src`) compiles the worktree.

Refresh pinned `zeroqn/libkrunfw` release metadata in `nix/pins.nix`:

```bash
nix develop --command ./scripts/update-libkrunfw.sh
```

### libkrun/libkrunfw fork release schemes

Both forks publish two kinds of prerelease on `zeroqn/libkrun` and
`zeroqn/libkrunfw`, and both attest their assets with
`actions/attest-build-provenance`, so
`gh attestation verify <asset> --repo zeroqn/libkrun` (or `libkrunfw`) works for
any of them:

- **Rolling `<line>-<sha>`**: built and published on every push to the fork's
  release branch - `cang` on `zeroqn/libkrun`, and `cang` or `cang-lts` on
  `zeroqn/libkrunfw`, the latter publishing `cang-lts-<sha>`. The publish
  workflow keeps only the newest ten per line, so these are disposable dev
  artifacts.
- **Permanent `v<libkrun|libkrunfw version>-cang.<n>`** (for example
  `v2.0.0-cang.3`), and `v<version>-cang-lts.<n>` for the libkrunfw LTS line:
  published by a manual `workflow_dispatch` run of the same workflow, or by
  pushing the tag directly (the workflow also triggers on tags). The prune job
  never touches these, so a pin into one never ages out.

A versioned release is created with:

```bash
gh workflow run publish-cang-release.yml --repo zeroqn/libkrun -f version=2.0.0-cang.3
gh workflow run publish-cang-release.yml --repo zeroqn/libkrunfw -f version=5.6.2-cang.1
```

The workflow rejects a version whose base does not match the branch's
`FULL_VERSION`, and refuses to republish an existing version at a different
commit (bump the number instead).

The libkrunfw workflow publishes the kernel bundle cang opens at run time
(`krunfw`). cang does not pin the libkrun workflow's C-ABI assets any more - see
`./deps/libkrun` under "Updating the libkrun fork" - but the fork
keeps publishing them for third-party C-ABI consumers, and the workflow still
builds with `FFI=1` for them: ABI 2 gates the whole C surface behind that cargo
feature, so without it the asset builds fine and ships a `libkrun.so` that
exports **nothing**.

Any libkrun change cang picks up is re-verified through the GPU smoke, not just a
green build: `.2` exported the ABI but regressed venus to the 2D fallback, which
only the Chromium smoke catches (`tools/chromium-cang-smoke`, GPU and
`--waypipe` modes). `.3` carries that fix. A change to cang's host-side
virglrenderer, or to the guest GPU/video stack, is re-verified the same way with
`tools/virglrenderer-cang-smoke`, which runs the Chromium smoke and adds VA-API
encode/decode arms plus host-side attribution that `.#virglrenderer` served
them.

#### libkrunfw's two kernel lines

`zeroqn/libkrunfw` keeps one kernel line per branch, so a kernel re-base never
has to drag a second line along:

- **`cang`** is the newest kernel line (linux-7.3.5 + linux-hardened
  v7.3.5-hardened1). cang's `libkrunfw-src` input and the `deps/libkrunfw`
  submodule follow it, which is what `nix build .#cang-dev` compiles, and the
  `libkrunfwRelease` pin installs it for x86_64 - the line a launch on that
  architecture runs. The `/nix` block lower is safe on it: the lost pages that
  once kept this line out of the pin were libkrun rejecting a descriptor buffer
  that spanned two guest-memory regions, not a guest-kernel defect (see
  [the `/nix` block lower](images-and-storage.md#the-nix-block-lower)).
- **`cang-lts`** is the LTS line (linux-6.12.115 + v6.12.115-hardened1, rebased
  onto upstream `libkrunfw` main). It also carries the fork's arm64 patches, and
  it is what the pin installs for aarch64 and riscv64.

`release-arches` in the fork tree names the architectures a line's release
carries, and the publish workflow builds and asserts exactly those: a line whose
kernel config has not been refreshed for its `KERNEL_VERSION` publishes no asset
for that architecture rather than a stale one. Today that is x86_64 for `cang`
(whose aarch64/riscv64 configs are still 6.12-era) and x86_64, aarch64, riscv64
for `cang-lts`.

Pin a permanent libkrunfw release, and use it for any tagged cang release:

```bash
nix develop --command ./scripts/update-libkrunfw.sh --system x86_64-linux --tag v5.6.2-cang.5
nix develop --command ./scripts/update-libkrunfw.sh --system aarch64-linux --tag v5.6.2-cang-lts.2
nix develop --command ./scripts/update-libkrunfw.sh --system riscv64-linux --tag v5.6.2-cang-lts.2
```

Each `update-libkrunfw.sh` run rewrites one system: the x86_64 run moves the
primary `tag` (the release `publish_release.yml`, `nix/pkgs/libkrunfw.nix` and the
primary pin all key off), while another system records a `tag` of its own only
when its asset is published on the other line - a system without one inherits the
primary. The `.github/workflows/publish_release.yml` job for a cang version tag
refuses to run while `libkrunfwRelease.tag` is still a rolling tag.

### cang release scheme

`zeroqn/cang` publishes itself from git tags: `publish_release.yml` runs on
`tags: "*"` (and on every `main` push, for the rolling alpha), so releasing needs
no `gh` authentication and no `workflow_dispatch`. A **tag push** publishes

- the permanent `v<version>` release, carrying the neutral assets
  `cang-v<version>-<arch>-unknown-linux-gnu` and
  `cang-relay-pump-v<version>-<arch>-unknown-linux-gnu` (the workspace relay's
  host half) with their `.sha256` files;
- the same asset on the immutable `sha-<short-sha>` prerelease of that revision;
- a build-provenance attestation
  (`gh attestation verify <asset> --repo zeroqn/cang`);
- and, from `publish_image.yml`, the image `ghcr.io/zeroqn/cang:<tag>`.

A **branch push** names the assets `cang-<arch>-unknown-linux-gnu` and
`cang-relay-pump-<arch>-unknown-linux-gnu` instead and only touches the rolling
releases, which keep the 20 newest `sha-*` prereleases; pin a `v<version>`
release.

`publish_release.yml` serializes both ref types in one
`rolling-alpha-release` concurrency group with `cancel-in-progress: true`, so the
*later* run cancels the earlier one - not necessarily the tag run. Pushing `main`
and the tag in one command is therefore a race, and v0.9.1 lost it: the branch
run was created second, the tag run was cancelled, and no `v0.9.1` release was
published at all. The tag run is the one that has to survive - it publishes the
versioned release *and* updates the `sha-<short-sha>` prerelease for its
revision - so push the branch first, wait for its run to finish, and only then
push the tag. If the tag run does get cancelled, re-create the tag at the same
commit (`git push --delete origin v<version>` and then `git push origin
v<version>`) to trigger it again.

`just release <version>` runs the phases below as one command - gates, version
bump, the CI-checked pin, the tag, and the post-publish verification - and is the
supported way to cut a release. Before the gates it resolves the live smokes: a
move in the `/nix` block-lower surface (`crates/cang-guest-init`, the
`persistent_disks` and `disk` components, `tools/nix-lower-cang-smoke`) makes the
driver *run* `tools/nix-lower-cang-smoke` itself, while a move in
`deps/libkrun`/`deps/libkrunfw` requires `CANG_RELEASE_SMOKE_OK=1` after the three
GPU smokes (chromium, virglrenderer, zg-vulkan). The block-lower smoke runs with
`CANG_LENIENT_NIX_LOWER_LOSS=1` so a lost page is recorded as `KNOWN` rather than
blocking a release (the region-spanning descriptor fault that caused it is fixed
in `deps/libkrun`, and the flag can be dropped once a run is clean without it);
every other check in it is cang's own and fails the release. Its output root must be on btrfs (cang's only
task-rootfs backend is btrfs-snapshot and keeps its image cache on the state
root), so point
`CANG_RELEASE_SMOKE_DIR` at one when the checkout itself is not:
`CANG_RELEASE_SMOKE_DIR=/home/dev/disp/release-smoke just release 0.19.2`.

The checkout's own `.smoke/` is on whatever filesystem the repo is, which on a
typical host is **not** btrfs — the release then dies in the smoke's btrfs
preflight with

```
<out-dir> is on <fs>; cang's only task-rootfs backend is btrfs-snapshot and it needs btrfs
```

`findmnt -t btrfs` names the candidates; any directory on one works. The smoke
needs roughly 10-15 GiB there, and it keeps cang's shared image store and btrfs
snapshot cache under the out-dir: `du -sh` over-reports its size on btrfs (shared
extents), while `df` shows what was actually released, and the directory only
goes away with `cang unshare -- rm -rf` because its rootfs entries are
subuid-owned.
When a binary cannot be resolved at all, the smoke's
`logs/resolve-<attr>.log` holds nix's own output for that build.

The driver never computes the asset SRI locally: it pins
the hash CI published for the same source, which is why the patchelf question in
step 2 cannot go wrong with it. `just release-plan <version>` prints the phases
without touching anything, and `just release-verify <published-version>`
re-checks a released version against its pin. What follows is what each phase
proves, and the manual fallback.

Release a version in this order:

1. Bump `workspace.package.version` in `Cargo.toml` and the workspace-member
   entries in `Cargo.lock` (this is what `pins.cangVersion` reads) and commit it.
   The vendored lock carries those member versions, so `cargoDeps.hash` in
   `nix/pkgs/cang-rust.nix` has to move in the same commit: set it to
   `pkgs.lib.fakeHash`, run `nix build .#cang`, and copy the `got:` hash out of
   the mismatch. Nothing else about the graph changes, so that is the only hash
   a version bump touches.
2. Compute the asset SRI from a local build normalized exactly like the release
   workflow. `scripts/cang-release.sh` does not do this — it takes the hash from
   the `main` push's own `Publish release binaries` run instead, whose alpha asset
   is the same bytes — so this is the fallback for cutting a release by hand. The asset is patched to a neutral interpreter and embeds no
   `/nix/store` paths, so the result is byte-reproducible and is the hash CI
   publishes:

   ```bash
   nix build .#cang-ci-sccache -o result-cang-ci
   install -m 0755 result-cang-ci/bin/cang "/tmp/cang-v<version>-x86_64-unknown-linux-gnu"
   nix shell nixpkgs#patchelf -c patchelf \
     --set-interpreter /lib64/ld-linux-x86-64.so.2 --set-rpath "" \
     "/tmp/cang-v<version>-x86_64-unknown-linux-gnu"
   sha256sum "/tmp/cang-v<version>-x86_64-unknown-linux-gnu"
   ```

   Run this from `nix develop`, which provides `readelf` and `sha256sum`.

   The `nixpkgs#patchelf` in that snippet comes from the *flake registry*, not
   from this repo's pinned `nixpkgs`, so which patchelf normalizes the asset
   depends on the host's registry: on CI it resolves to nixpkgs-unstable's
   (0.19.2 as of v0.15.0), while a NixOS host's channel registry may still
   resolve an older one (0.15.2), and patchelf 0.18 changed where
   `--set-interpreter` places the interpreter - a 0.15.2-normalized asset is a
   different byte stream (different size, different hash) from CI's, so the pin
   silently misses. Fetch the same patchelf CI uses instead of trusting `nixpkgs#`:

   ```bash
   curl -L https://github.com/NixOS/patchelf/releases/download/0.19.2/patchelf-0.19.2-x86_64.tar.gz | tar xz -C /tmp
   /tmp/bin/patchelf --version
   ```

   and, as below, treat the branch push's `.sha256` as the authoritative value
   before the tag goes out - that cross-check is what catches a mismatch. v0.15.1
   cut its pin from the host's 0.15.2 and published a stream 2241 bytes bigger
   (`18ce3cb4` locally, `d473df49` published); re-normalizing the same store
   build with the runner's 0.19.2 reproduced the published bytes exactly. A pin
   that misses can be corrected without a new version: rewrite the SRI from the
   published asset, commit, and re-create the tag at that commit - the asset
   bytes do not change, so the re-run uploads the same file. `nix build
   .#cang-prebuilt` is the check that the pin holds (it fetches the asset).

   The `.#cang-ci-sccache` attribute hard-codes `SCCACHE_DIR=/nix/var/cache/sccache`
   (the CI runner creates it), so a local build dies in that directory with
   `sccache: failed to create directory /nix/var/cache/sccache/preprocessor:
   Permission denied`. The workflow's own workaround,
   `--option extra-sandbox-paths "/nix/var/cache/sccache=<host dir>"`, is a
   restricted nix setting: an untrusted user only gets
   `ignoring the client-specified setting 'sandbox-paths'`, the sandbox keeps
   its read-only `/nix`, and the build fails the same way. Point `SCCACHE_DIR`
   at a sandbox-writable path for the local hash run instead - `overrideAttrs`
   needs no source edit:

   ```bash
   nix build --impure --expr 'let
     f = builtins.getFlake "git+file://'"$PWD"'";
     p = f.packages.x86_64-linux.cang-ci-sccache;
   in p.overrideAttrs (oa: { SCCACHE_DIR = "/build/cang-sccache"; })' -o result-cang-ci
   ```

   The hash does not depend on which cache directory is used: verified 2026-09
   by building the attribute twice with two different `SCCACHE_DIR` values and
   hashing both normalized assets, and again when cutting v0.9.1 by rebuilding
   v0.9.0's `038ef6f` this way and getting the published
   `19d4d67f...` back. It *does* depend on building this attribute: with
   `RUSTC_WRAPPER` set the binary comes out un-LTO'd (about 10 MB), while a plain
   `nix build .#cang` links with `lto = "thin"` (about 4.6 MB).
3. Commit the pin in `nix/pins.nix`: `cangPrebuiltRelease.tag = "v<version>"`, the
   versioned `asset` name from step 2 and that SRI, plus the per-system
   `relayPumpAsset`/`relayPumpHash` for the pump asset published by the same run.
   One pin carries both assets; `scripts/update-cang-prebuilt.sh` writes them
   together (`--hash` and `--pump-hash` from the same CI run).
4. Tag **the pin commit** — not the version bump — and push branch and tag, with
   the branch push's run finished before the tag goes out (v0.7.2 and v0.8.0 are
   both lightweight tags):

   ```bash
   git tag v<version>
   git push origin main
   # wait for the "Publish release binaries" run for main, then:
   git push origin "v<version>"
   ```

   One `git push origin main "v<version>"` is what v0.9.1 did, and it lost the
   race described above: the tag run was cancelled, so the tag had to be
   re-created before the versioned release appeared.

The tag has to point at the pin commit because `nix build .#cang-prebuilt` reads
the pin out of the tagged tree: tagging the bump commit leaves the pinned hash
behind the tag, so a `v<version>` checkout would still pin the previous release.
Do not tag first and pin afterwards, and do not move a tag once it is pushed.

The libkrunfw pin must already be a permanent `v<version>-cang.<n>` release. The
tag-triggered job refuses to publish while `libkrunfwRelease.tag` is a rolling
`cang-<sha>` tag, because those are pruned.

Verify the published release against the pin:

```bash
nix build .#cang-prebuilt -o result-cang-prebuilt
./result-cang-prebuilt/bin/cang --version   # prints `cang <version>`
./result-cang-prebuilt/libexec/cang-helpers/relay-pump --version   # prints `relay-pump <version>`
readlink -f ./result-cang-prebuilt/libexec/cang-helpers/relay-pump   # …-cang-relay-pump-<version>-prebuilt-v<version>/bin/relay-pump
```

`.#cang-prebuilt` adds the runtime helpers from nixpkgs around the released
`cang` ELF; the one helper nixpkgs cannot supply, the workspace relay's host
half `relay-pump`, is a cang binary, so a release publishes it as a second
neutral ELF and the same pin names it (`relayPumpAsset`/`relayPumpHash`) and
links it into `libexec/cang-helpers` from the fetched asset - never a build of
this tree. `just release-verify` proves that (`readlink -f` on the helper lands
in a `…-cang-relay-pump-<version>-prebuilt-v<version>` store path, and
`relay-pump --version` reports the release version). v0.23.0's prebuilt omitted
even the source build, so
`--workspace-relay` and `cang workspace serve` failed with
`failed to start the cang workspace relay pump '"relay-pump"'` (the helper falls
back to a bare `PATH` lookup, and there is no `relay-pump` on a host's).

#### Fork releases

`zeroqn/libkrunfw` and `zeroqn/libkrun` publish their own artifacts from pushed
permanent tags: push the fork's `cang` branch, then a `v<BASE>-cang.<n>` tag
(`<BASE>` is the fork `Makefile`'s `FULL_VERSION`, e.g. `5.6.2` / `2.0.0`). The
fork's `publish-cang-release.yml` validates the tag against that Makefile and
publishes the release plus build-provenance attestations, so no `gh` auth is
needed - the tag push is the whole trigger. Rolling `cang-<sha>` tags are
disposable and pruned; only `v*` tags are pinnable.

cang pins `libkrunfwRelease` only (it links libkrun's Rust API compiled from
source, so the `libkrun` and `libkrunfw` revisions live in the submodule
pointers plus the `libkrun-src`/`libkrunfw-src` inputs, not in a release pin).
After the fork release is published:

```bash
for system in x86_64-linux aarch64-linux riscv64-linux; do
  nix develop --command ./scripts/update-libkrunfw.sh --tag v<version>-cang.<n> --system "$system"
done
nix build .#libkrunfw
```

#### Released so far

- `v0.33.0` (`e8b23853`) - the host distribution is Buildah/Podman-free: the
  host image source uses a pinned `kiri-image` store and cang-owned layer
  extractor, `/nix` lower and overlay plus btrfs task rootfs run in the keep-id
  namespace, and host smoke scripts use `cang images import` and `cang unshare`.
  `cang unshare -- <command>` replaces `podman unshare` in user instructions;
  guest rootless Podman tooling stays. cang asset sha256
  `6402904a3e4842b3dd2192156c0f6351af0861e79bc6d0a6f2739daa391859be`,
  relay-pump sha256
  `22c38f6f14eedf41d3dc7da73a5062ca7178b6e898e5ea2e84b5e9c8ba92e5a6`.
- `v0.32.1` (`7ae71630`) - automatic balloon inflation now works for
  `--gpu=drm` and workspace-relay layouts: libkrun accepts VMM-created memfd
  guest RAM, discards it with `MADV_REMOVE`, excludes device shared-memory
  windows from eligible ranges and free-page reports, and the fork is cut as
  `v2.0.0-cang.28`. `--gpu=drm` also launches with the default seccomp and
  Landlock policies: the default seccomp policy allows `dup2`, and the VM worker
  gets read-only access to `/nix/store` and `/run/opengl-driver` for its host
  Mesa loaders. cang asset sha256
  `4bee54a47648df1d334c86daaf13ece19cecb53ecf07200a94341393dce38fcf`,
  relay-pump sha256
  `9903c69d3425d60c3760f1e7029aec612f5c7b0a06232d5548b42a483045e162`.
- `v0.31.0` (`ae4a2898`) - GPU support works on Mesa 26.3.2: radeonsi now
  zeroes `enc->si` so a VCN encoder session cannot follow stale memory after a
  hardware decode (Mesa issue #16824 / MR !46500), virglrenderer maps the
  renumbered chroma enum at the wire boundary, and the render server skips a
  duplicate allocator preload and allows `statfs` for RADV's physical-device
  initialization. The Mesa 26.3.2 prebuilt is rebuilt with those patches, the
  virglrenderer prebuilt pin moves to the chroma-patched build, the stable image
  input moves to nixpkgs 26.11 with the fuse module exposed, and the pinned monty
  worker switches to static musl. cang asset sha256
  `9baa7b7cb81efe1b3a80f201752ac016a841f3cb7cf92b0d7057616ca2fe50c1`,
  relay-pump sha256
  `c0d0fdaf791e1853e7ee73109a43ac87e7c9e946a68c2facf96f501648f4ce09`.
- `v0.24.1` (`8c7a912a`) - a hotfix for the host's reverse share into
  `/workspace`: `mkdir` and `ln -s` through the mount answered "Operation not
  permitted" while `touch`, writes into existing files, and the relay crate's
  own CREATE/MKDIR test as a foreign identity all worked. The fault was in the
  pinned `fuse-backend-rs`: its `mkdir` and `symlink` reopen the parent inode
  *inside* the `set_creds` scope, and with `inode_file_handles` on - the
  relay's shipped policy, since it is guest root with CAP_DAC_READ_SEARCH -
  that reopen is `open_by_handle_at`, which needs the capability that scope has
  just cleared by changing euid; `create` and `mknod` open their parent before
  it. The pin moves to `zeroqn/fuse-backend-rs` `9c464cb0` (upstream `506952b9`
  plus one commit hoisting both opens ahead of `set_creds`), which re-hashes the
  vendored set and lets `deny.toml` allow the fork's git source; the live arm
  shows `mkdir`, `ln -s` and `cp -a` succeeding with entries owned `1000:993`.
  The `/nix` block-lower smoke now keeps nix's own output in
  `logs/resolve-<attr>.log` instead of discarding it, so a build resolution
  that fails for a reason names that reason instead of `could not resolve a
  cang binary`. Cut as a hotfix with the live smokes skipped: no deps pin moved
  since `v0.24.0`, and the only `/nix`-lower change since it is that smoke's
  own diagnostics. cang asset sha256
  `29dd5ba64e32e765c76dab42a52c803cb5a4af53707d99d457a751afcfe01a9a`,
  relay-pump sha256
  `601781eda201501e343b54d6cd0b8e0e9fa13638328373c86a2f6b62ed22347b`.
- `v0.23.2` (`57235e65`) - a cang release publishes the workspace relay's host
  half `relay-pump` as a second neutral ELF
  (`cang-relay-pump-<arch>-unknown-linux-gnu`, under the same payload contract
  and attestation as the `cang` ELF), and `.#cang-prebuilt` fetches it from the
  same pin (`relayPumpAsset`/`relayPumpHash`) instead of compiling it out of
  this tree. Measured on the release: `.#cang-prebuilt`'s build inputs no longer
  contain `cargo-deps-vendor`, `rustc` or the workspace source, its
  `libexec/cang-helpers/relay-pump` is
  `…-cang-relay-pump-0.23.2-prebuilt-v0.23.2/bin/relay-pump`, and both binaries
  report the version (`cang 0.23.2`, `relay-pump 0.23.2`).
  `scripts/update-cang-prebuilt.sh` now pins the two assets together - it
  validates both payloads before writing anything, so a release with a broken or
  missing pump leaves `nix/pins.nix` untouched - and `scripts/cang-release.sh`
  reads both SRIs from one CI run, re-checks both, and proves the helper came
  from the pin at verify time. Its convergence loop compares every pin commit
  against the hashes that pin carries, bounded, instead of reading a loop
  variable after the fact. cang asset sha256
  `d3bec44a1f38afae366d65629bac64930e039b13178442b50f236317fde3b413`,
  relay-pump sha256
  `e2748aaf25350ecf3895850475518609d071afcebc0e9bc5b0c61b4afc370146`.
- `v0.14.0` (`7b7184e`) - the guest's VA-API decode is fixed where it broke:
  vrend's `h264_decode_bitstream()` filled only the members the H.264 picture
  descriptor carried, so the host's VA driver read the slice type out of whatever
  the stack held and refused the opening pictures of a decode ("Need at least one
  reference for P/B frames") - which is why an unrelated libkrun change could
  blank it. `virglrenderer-decode-slice-params.patch` clears
  `VAPictureParameterBufferH264`, `VAIQMatrixBufferH264` and
  `VASliceParameterBufferH264` and fills the geometry, size/offset and slice type
  the syntax it is handed cannot answer; the prebuilt pin keys on the patch set as
  well as the source revision (`1.3.0-c8e3fc3b-peabcc329`), so a patch change
  republishes the asset the image ships. The libkrun fork is re-based onto
  upstream main with upstream PR 889 merged (`v2.0.0-cang.9`), so holding the fork
  one PR behind main is over, and the guest kernel moves to
  linux-7.2.10-hardened1 (`v5.6.2-cang.4`), which needed one re-authored kernel
  patch because an earlier stable release backported the 3D PRIME-import revert
  the fork's series extends. The image starts its own `zg`: the wrapper's
  `LD_LIBRARY_PATH` carried gcc-15's `libstdc++` (a `GLIBCXX_3.4.34` ceiling under
  a `3.4.35/36` consumer) and the preloaded mimalloc 3.3.2 faulted before its own
  initialiser under glibc 2.44, so the wrapper carries gcc-16's `libstdc++` and the
  image builds mimalloc 3.5.3 from its own nixpkgs; and `onnxruntime-node` and
  `zg` both get `OrtGetApiBase` from one versioned-symbol shim
  (`nix/pkgs/onnxruntime-shim.nix`), since no nixpkgs ONNX Runtime exports both
  `@VERS_1.24.3` and `@VERS_1.27.1`. The pinned Pi coding agent is v1.3.0, the
  pinned zg prebuilt 0.3.0, and a pre-commit hook runs `nixfmt` over staged Nix
  files. The released tree passes `tools/virglrenderer-cang-smoke` end to end
  (Chromium on venus over Waypipe, and VA-API decode/encode/round trip) at the
  pre-re-base PSNR; x86_64 asset sha256
  `773a90b9c9b225c42ff6240949fe2b1a053b735be0dc3c1eac94772479b2462f`.

- `v0.13.1` (`5169870`) - the guest image's Waypipe is the prebuilt revision
  `zeroqn/headless` publishes for its own hosts (upstream plus the fork's
  128 MiB vsock buffer patch, so a guest server and a host client built from
  `.#waypipe-bin` speak one protocol version) instead of nixpkgs' 0.11.0, and
  the agent layer's `zg` is the Rust rewrite in the same upstream repository,
  built from a pinned revision with its own published prebuilt, rather than the
  Node package. The host's `virglrenderer` fences the decoder's inputs before
  `vaEndPicture` - the missing ordering behind the guest's blank VA-API hardware
  decode - and the prebuilt pin keys on the patch set as well as the source
  revision, so a patch change republishes the asset the image ships. The pinned
  Pi coding agent is v1.2.0 and the pinned packages are herdr v0.9.5, fresh
  v0.5.3 and rtk v1.0.1; x86_64 asset sha256
  `6da2a3bff5989f3495ee9d3aace1021d3c82da7fa9e7865fa5f3e877353e8fbe`.
- `v0.13.0` (`a3b9fed`) - the host GPU runtime becomes diagnosable and the
  guest's VA-API decode works. `cang doctor` reports the host's GPU runtime, the
  render-server environment points at cang's own mesa (renamed `mesa-cang`) and
  the host's `virglrenderer` comes from a pinned prebuilt revision, and the new
  `tools/virglrenderer-cang-smoke` live smoke covers Chromium-on-venus over
  Waypipe and the guest's VA-API encode/decode against a host control. The
  libkrun fork is re-based onto upstream main (`v2.0.0-cang.7`, ABI 2) and
  upstream PR 889 is deliberately left out because it blanks the guest's VA-API
  decode (see `wayfinder/libkrun-main-rebase`). The guest image gains
  `cang-chromium`, ffmpeg and libva-utils and drops rio, and nixpkgs plus
  nixpkgs-unstable are bumped; x86_64 asset sha256
  `38f13f56e5b2c2cc88e095e29583501cdc9141043279d4ef0440e24d3863fc8a`.
- `v0.12.0` (`942c4bc`) - the `--gpu=drm` VA-API video path is complete on both
  halves. The host's `virglrenderer` now carries the client's packed parameter
  sets, the picture-order DPB references and reference lists a B-frame needs and
  the client's rate-control mode, and allocates the video surface linearly, so a
  guest's `h264_vaapi`/`hevc_vaapi` encode matches a host control's PSNR. Guest
  presentation is GPU-side: `GBM_BACKENDS_PATH` makes Waypipe carry dma-bufs,
  guest-init builds the NixOS-shaped `/run/opengl-driver` farm and exposes the
  glvnd EGL dispatcher so Chromium's GPU process boots on native EGL, and
  `mpv --hwdec=vaapi --vo=gpu --gpu-api=opengl` presents `vaapi` surfaces. A
  host whose own mesa VA driver needs the RBSP bound applies
  `cang.overlays.default` (`packages.mesa-cang`) or points
  `CANG_VA_DRIVER_PATH` at its own build, which the VM worker's `dlopen`
  interposer reads because secure-execution mode makes libva ignore
  `LIBVA_DRIVERS_PATH`. The render server's seccomp policy now allows
  `rename()`, which had been SIGSYS-killing it mid-present; x86_64 asset sha256
  `e5e0c90f5bd732ea4b6b78fa01c165940b7c6517cef15f8f6ef4d872ae5676f4`.
- `v0.11.2` (`b3007a1`) - the guest attach session no longer drops a child's
  final PTY output (it is forwarded before the `Exit` frame) and the
  guest-init suite is deterministic under load, so the nix builds whose
  checkPhase runs it stop failing at random; x86_64 asset sha256
  `290f103ce0999f0a0abf384a8dd0eb88a98f1ed10acffcdfbeba864c5174089d`.
- `v0.11.1` (`6cd1bd8`) - the default host sandbox boots again: Landlock
  relax mode accepts the managed guest kernel console log and the console
  device builders' duplicates of the worker's own stdio descriptors, and the
  packaged seccomp policy allows `sigaltstack`, which libkrun calls while it
  builds the VMM; x86_64 asset sha256
  `23b0953e9cbd197a4b872b8c9a955fa15f44c90e1de0de9a5d28fb3100dc9066`.
- `v0.11.0` (`4a6ad8b`) - the libkrun fork is re-based onto upstream main
  (`v2.0.0-cang.5`) and reads virtio-blk in parallel, libkrunfw moves to the
  7.2.7 kernel line (`v5.6.2-cang.3`, with aarch64/riscv64 on
  `v5.6.2-cang-lts.1`), and the agent layer ships the pinned `fresh` editor;
  x86_64 asset sha256
  `9c76d8f3e5d9a43db4fed4f21cb7144cf23407622793ba80cf365e98ff2632c6`.
- `v0.10.1` (`f0d5ecb`) - the libkrun and libkrunfw forks arrive as flake inputs
  (a Nix build no longer needs submodule contents and `nix/dev` is gone) and
  `ffier` leaves cang's lock; x86_64 asset sha256
  `c1384613589aec772efa9eee84fde4ca6e4f3769a442324c5c0af1ea6228ba32`.
- `v0.10.0` (`a9e9e66`) - the `CREATE_GUEST_HANDLE` zero-copy `wl_shm` fast path
  (`--zero-copy-shm`), on the libkrunfw `v5.6.2-cang.2` kernel (patches
  0037-0039 plus `CONFIG_UDMABUF=y`); x86_64 asset sha256
  `8ddc3b889224a90a63f799c2c1f7b007952861f03156aba4089c5c590f8a3c8e`.
- `v0.9.1` (`dd9d248`) - the virtio-balloon attach; x86_64 asset sha256
  `8488e43c320d76b48526d7e022774a065e8dc307001c5c0259b642ec50472edc`.
- `v0.9.0` (`4cd3dce`) - the Rust-API link that closed the prebuilt-libkrun map;
  x86_64 asset sha256
  `19d4d67f04d7c9f74f6b739f3e309eaf51011f4a5d5bdec766c410027e683ecd`.

Each of these is the hash its release publishes, and each was reproduced locally
from the tagged tree with the `overrideAttrs` recipe above (v0.9.0 while
validating that recipe; v0.9.1, v0.10.1, v0.11.0, v0.11.1, v0.11.2, v0.12.0,
v0.13.0, v0.13.1 and v0.14.0 before their pins went in - for v0.10.1, v0.11.0,
v0.11.2, v0.12.0, v0.13.0, v0.13.1 and v0.14.0 the main-branch run of the same
commit published the same bytes as the rolling `sha-<shortsha>` artifact first,
while for v0.11.1 that run's build step failed and the tag run published the
bytes the local recipe had already produced; v0.13.1 was reproduced from three
separate `.#cang-ci-sccache` builds - two `SCCACHE_DIR` values and the tagged
tree - before the tag moved, and v0.14.0 from two `SCCACHE_DIR` values before
its pin went in), so a freshly published `.sha256` that disagrees with this list means
the build inputs moved: check `cargoDeps.hash` and the `cang-ci-sccache`
attribute first.

Refresh the pinned zeroqn/pi AOT host and the Bun canary it was compiled with
(`piAotRelease` in `nix/pins.nix`: the release tag, the version its asset names
carry, the per-system asset hashes and the canary's own
`--version`/`--revision`). The updater takes the per-system entries of that
release's `tui/nix/manifest.nix`, checks each download against the manifest's
hash and the digest GitHub reports for the asset, and then builds `.#bun` from
the new pin to read the canary's answers:

```bash
nix develop --command ./scripts/update-pi-aot.sh --tag pi-v1.6.1
```

Nothing is compiled from pi's source tree any more: the host is the released
`pi-aot-*` tarball and the toolchain is the released `bun-aot-*` archive, both
installed by `nix/pkgs/pi-aot.nix` and `nix/pkgs/bun-aot.nix`.

Refresh the pinned terminal client - a release stream of its own (`tui-v…`), so
this moves `piTuiRelease` alone and leaves the host where it is. The updater
takes the per-system entries of that repository's `tui/nix/manifest-tui.nix` and
checks each download against the manifest's hash and the digest GitHub reports:

```bash
nix develop --command ./scripts/update-pi-tui.sh --tag tui-v0.1.5
```

The client's wrapper names the pinned host (`PI_TUI_HOST`), so a client bump does
not need a host bump, and a host bump keeps `rpi` starting the host that pin
names.

Refresh pinned `herdrdev/herdr` prebuilt release metadata (tag and per-system
asset hashes) in `nix/pins.nix`:

```bash
nix develop --command ./scripts/update-herdr.sh
```

Refresh pinned `sinelaw/fresh` prebuilt release metadata (tag and per-system
static-musl asset hashes) in `nix/pins.nix`. The updater refuses to pin a release
younger than two days - without `--tag` it selects the newest release that has
already aged past that, and with `--tag` it verifies the named release is old
enough too:

```bash
nix develop --command ./scripts/update-fresh-prebuilt.sh
```

Refresh the pinned `waypipe` prebuilt release metadata (version, upstream
revision and the per-system asset hash) in `nix/pins.nix` from zeroqn/headless's
`release-assets.json` - the file that repository's own flake reads and its
`update-release-assets` app writes. That asset lives on the repository's rolling
`main-build` prerelease, so the asset name, not the tag, carries the revision.
The updater recomputes each asset's SRI hash from the download and reports a
disagreement with the published one:

```bash
nix develop --command ./scripts/update-waypipe-prebuilt.sh
```

Refresh the pinned `zvec-ai/zvec-grep` revision in `nix/pins.nix` (the `rev` and
`srcHash` of the `rust/` workspace `nix/pkgs/zvec-grep.nix` compiles). Pass the
revision explicitly - upstream's release tags still name the TypeScript build, so
there is no release to default to; the updater rejects a revision without
`rust/Cargo.lock` or whose `zvec-rust` crate version no longer matches the pinned
`zvecRustLib` release asset:

```bash
nix develop --command ./scripts/update-zvec-grep-source.sh --rev <revision-or-tag>
```

`nix/pins.nix` also pins `zvecRustLib` (the zvec C API release asset the Rust
workspace links) and cang's own prebuilt `zg`, and
`.github/workflows/build-zg.yml` fills the per-system `zgPrebuiltRelease` asset
(name and SRI hash) whenever the pinned revision, the `zg` stamp or a
`nixpkgs-unstable` move requires a rebuild. The pin is normally written by that
workflow; refresh it by hand to re-pin an already published asset:

```bash
nix develop --command ./scripts/update-zg-prebuilt.sh
```

The workspace pins dependencies exactly, and four of them reach into
`nix/pkgs/zvec-grep.nix`, so a revision bump can move more than `rev`/`srcHash`:

- `zvec-rust`/`zvec-rust-build` (`=0.8.1` at the current revision) have to match
  `zvecRustLib` in `nix/pins.nix`; the updater refuses a mismatch rather than
  writing a pin whose build cannot resolve the C API it links.
- `llama-cpp-2`/`llama-cpp-sys-2` come from zvec's llama.cpp fork as a git
  dependency, which `importCargoLock` can only vendor with a hash per locked
  package (`cargoLock.outputHashes`), and the fork's build verifies its llama.cpp
  source against the SHA-256 pins in its own `build_support/source-lock.json`.
  That tree is not vendored in the crate, so the derivation fetches the matching
  `ggml-org/llama.cpp` archive itself; when a bump moves the revision in that
  lock file, the `llamaCppSource` URL and hash move with it.
- nixpkgs' Rust setup hook (`cargoUseSystemLibs`) exports system-library switches
  for the crates its `defaultCrateOverrides` supply, and this derivation uses none
  of those inputs: `preBuild` resets `AWS_LC_SYS_USE_SYSTEM`,
  `LIBSQLITE3_SYS_USE_PKG_CONFIG` and `ZSTD_SYS_USE_PKG_CONFIG` so `aws-lc-sys`
  builds its vendored AWS-LC and `rusqlite`/`zstd-sys` keep their bundled ones.
  Taking the system libraries instead would put them in the published prebuilt's
  `NEEDED` set and therefore in the guest image. v0.3.1 is the first revision that
  pulls `aws-lc-rs` (through `reqwest`'s rustls), which is where the hook first
  bit.
- `ort` is built with `load-dynamic`: nothing links against ONNX Runtime, and
  `zg` resolves `lib/libonnxruntime.so.1` relative to its own executable (or
  `ORT_DYLIB_PATH`) at run time. The derivation installs that link, the prebuilt
  consumer rebinds it to its own `pkgs.onnxruntime`, and `ORT_DYLIB_PATH` is what
  keeps `zg-engine`'s build script from downloading a runtime mid-build.

### wl-cross-domain-proxy subtree

`deps/wl-cross-domain-proxy` is a git subtree of
<https://codeberg.org/drakulix/wl-cross-domain-proxy>, not a submodule: the
sources are committed directly, so every flake source carries them. (The two
real submodules do not rely on that: their checkouts arrive as the
`libkrun-src` and `libkrunfw-src` inputs.) `nix/wl-cross-domain-proxy.nix`
builds that directory and the cang image installs the resulting guest proxy.

Pull upstream commits with:

```bash
git subtree pull --prefix=deps/wl-cross-domain-proxy \
  https://codeberg.org/drakulix/wl-cross-domain-proxy.git main -m "..."
```

`Cargo.lock` is committed inside the subtree, so a pull that changes
dependencies invalidates the `cargoHash` in `nix/wl-cross-domain-proxy.nix`.
Set it to `lib.fakeHash`, run `nix build .#wl-cross-domain-proxy`, and copy the
hash printed in the mismatch error.
