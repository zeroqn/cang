{
  # cang's workspace tree with the fork checkouts grafted into `deps/` (see
  # nix/pkgs/workspace-src.nix).
  src,
  pkgs,
  pins,
  # The pinned Rust toolchain (`nix/lib/rust-toolchain.nix`): the same rustc,
  # cargo and rustfmt the dev shell and the guest image use.
  rustToolchain,
  krunInitBinary,
  libkrunfw ? null,
  enableCiSccache ? false,
}:
let
  cangVersion = pins.cangVersion;
  ciSccacheNativeBuildInputs = pkgs.lib.optionals enableCiSccache [ pkgs.sccache ];
  ciSccacheEnv = pkgs.lib.optionalAttrs enableCiSccache {
    RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
    SCCACHE_IGNORE_SERVER_IO_ERROR = "1";
  };
  # The shared cache directory is the CI runner's bind mount
  # (`--option extra-sandbox-paths /nix/var/cache/sccache=<dir>`, see the image
  # workflows), so the derivation cannot name it unconditionally: under
  # `nix flake check` or any plain `nix build` the directory does not exist and
  # cannot be created inside the sandbox, and sccache treats that as fatal -- the
  # C compiler is routed through it too, because cc-rs wraps `CC` with the
  # `RUSTC_WRAPPER` when that is sccache or ccache, which fails
  # `mimalloc-sys`'s build script with `Permission denied` and exit 254.
  # Use the shared directory when it is actually writable and a build-local one
  # otherwise; the cache never affects the output bytes.
  ciSccachePreBuild = pkgs.lib.optionalString enableCiSccache ''
    if mkdir -p /nix/var/cache/sccache 2>/dev/null && [ -w /nix/var/cache/sccache ]; then
      export SCCACHE_DIR=/nix/var/cache/sccache
    else
      export SCCACHE_DIR="$TMPDIR/sccache"
      mkdir -p "$SCCACHE_DIR"
    fi
  '';
  ciSccacheAttrs = pkgs.lib.optionalAttrs enableCiSccache {
    preBuild = ciSccachePreBuild;
  };
  # cang links libkrun's Rust API (crates/cang-libkrun), so libkrun's crates are
  # part of cang's lock and have to be vendored. The graph's packages that do not
  # come from crates.io are path dependencies on the `deps/` checkouts (libkrun,
  # plus `rutabaga_gfx` and its `magma-gpu` through the workspace `[patch]`), so
  # the vendored set is what is left over from the registry, produced by
  # `fetchCargoVendor` running `cargo vendor` over this tree. A libkrun or
  # rutabaga bump refreshes this hash in the same commit as the submodule
  # pointers and the matching flake inputs, and so does a bump of either
  # git-pinned crate - the guest relay's `fuse-backend-rs`
  # (`crates/cang-guest-relay/Cargo.toml`) and the workspace's `mimalloc`
  # (`https://github.com/microsoft/mimalloc`, the official bindings in that
  # tree's `contrib/rust`) - which are vendored like registry crates.
  #
  # This deliberately stays on nixpkgs' `rustPlatform` and not the pinned
  # toolchain's: the hash is a function of the lock file and the crate sources,
  # not of the compiler, so vendoring with a fixed cargo keeps a toolchain bump
  # (`nix flake update fenix`) from re-hashing it.
  cargoDeps = pkgs.rustPlatform.fetchCargoVendor {
    inherit src;
    hash = "sha256-bketcau88Hrs8f7Vm43tTcxYYKr2TMQooEnfePqaQLk=";
  };

  # `mimalloc-sys`'s build script compiles the C sources at the root of
  # Microsoft's repository, finding them through `MIMALLOC_SRC_DIR` or the git
  # checkout's own tree. `cargo vendor` unpacks a git source into one directory per crate, which
  # leaves those sources behind, so the Nix build names the tree explicitly - the
  # same release the workspace's `mimalloc` dependency pins by `tag`. The crate's
  # own `mimalloc::version()` assertion runs in the check phase, so a tag that
  # disagrees with these sources fails there rather than at runtime.
  mimallocSrc = pkgs.fetchFromGitHub {
    owner = "microsoft";
    repo = "mimalloc";
    tag = "v3.7.1";
    hash = "sha256-dtRITXT07ZdJdvmh+rPNacid82bT7I1EdFPGCstEbD8=";
  };
  mimallocEnv = {
    MIMALLOC_SRC_DIR = "${mimallocSrc}";
  };

  # Building libkrun is what needs clang/libclang (krun-display and krun-input
  # run bindgen), pkg-config plus virglrenderer and gbm (rutabaga_gfx's
  # virgl_renderer feature), and rustfmt (ffier's client generator shells out to
  # it). `krunInitBinary` is the musl guest init the embedded init blob needs.
  libkrunNativeBuildInputs = [
    pkgs.rustPlatform.bindgenHook
    pkgs.pkg-config
    # ffier's client generator shells out to `rustfmt`, which has to be the
    # pinned toolchain's (formatting is version-dependent).
    rustToolchain.toolchain
    pkgs.patchelf
  ];
  libkrunBuildInputs = [
    pkgs.virglrenderer
    pkgs.libgbm
  ];
  libkrunEnv = {
    KRUN_INIT_BINARY_PATH = "${krunInitBinary}/bin/krun-init";
  };

  # Keep $out/bin/cang a raw ELF. The release workflow publishes it as the
  # neutral asset and refuses a wrapper script, and a wrapper would also hide
  # the helper/library lookup below behind shell setup. Runtime tools resolve
  # from $out/libexec/cang-helpers, and the firmware (`libkrunfw.so.5`, opened by
  # libkrun itself) from $out/lib/cang.
  rustPackage = rustToolchain.rustPlatform.buildRustPackage (
    {
      pname = "cang";
      version = cangVersion;
      inherit src;

      inherit cargoDeps;

      # `cargoCheckHook` runs the workspace test binaries, and the repository
      # tests shell out to the `nix/pins.nix` updaters - bash scripts that edit
      # the pin with python3 - against a copy of the pin. That check environment
      # is this package's, so python3 has to be in it; without it the pin-updater
      # test fails on a missing command instead of on what it asserts.
      nativeBuildInputs =
        ciSccacheNativeBuildInputs
        ++ libkrunNativeBuildInputs
        ++ [
          pkgs.python3
        ];
      buildInputs = libkrunBuildInputs;
      env = libkrunEnv // mimallocEnv;

      # nixpkgs' rust setup hook (`cargoUseSystemLibs`, a `preConfigureHook`)
      # exports `ZSTD_SYS_USE_PKG_CONFIG`, which makes `zstd-sys` probe
      # pkg-config for a system zstd instead of compiling the one it vendors -
      # and this derivation takes no zstd input (the crate arrives through the
      # libkrun workspace). The hook export happens in `preConfigure`, so the
      # reset belongs after it, in `postConfigure`.
      #
      # `unset`, not `=0`: `zstd-sys`'s build.rs switches on
      # `env::var_os("ZSTD_SYS_USE_PKG_CONFIG").is_some()` (build.rs:490), so a
      # "0" still takes the pkg-config path and only removing the variable
      # leaves the vendored build. What that preserves is the released ELF:
      # in pkg-config mode the crate links a `libzstd.so` the asset neither
      # carries nor declares, while the static zstd keeps its `DT_NEEDED` set
      # to libvirglrenderer, libgcc_s, libc and ld-linux, as v0.30.2 shipped it.
      #
      # Not `preBuild`: the `cang-ci-sccache` variant overrides that one to set
      # `SCCACHE_DIR`, and the release asset is built from it.
      postConfigure = ''
        unset ZSTD_SYS_USE_PKG_CONFIG
      '';

      # `cargoCheckHook` runs the test binaries, and cang links libkrun and
      # therefore `libvirglrenderer.so.1`, which a build shell does not put on
      # the loader path. Scoped to the check phase on purpose: a global
      # `LD_LIBRARY_PATH` changes what `patchelf --shrink-rpath` does in
      # `fixupPhase` and strips the run paths the installed binary needs.
      preCheck = ''
        export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath libkrunBuildInputs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
        # The rust setup hook exports `CARGO_BUILD_JOBS` for the build's own job
        # count, and a cang-guest-init test asserts the export the *guest* shell
        # derives - which exists only when the environment names no count, since
        # a user's value wins. nixos-26.11's hook started exporting it, so the
        # test read the sandbox's count instead of the guest's rule; keeping it
        # out of the check environment restores what the test measures.
        unset CARGO_BUILD_JOBS
      '';

      postInstall = ''
        mkdir -p "$out/libexec/cang-helpers" "$out/lib/cang"
        install -Dm644 ${src}/crates/cang/assets/seccomp/default.json "$out/share/cang/seccomp/default.json"
        install -Dm644 ${src}/crates/cang/assets/seccomp/render-server.json "$out/share/cang/seccomp/render-server.json"
        install -Dm644 ${src}/crates/cang/assets/seccomp/registry.json "$out/share/cang/seccomp/registry.json"
        install -Dm644 ${src}/crates/cang/LICENSE.kiri "$out/share/cang/LICENSE.kiri"
        ln -s ${pkgs.btrfs-progs}/bin/btrfs "$out/libexec/cang-helpers/btrfs"
        ln -s ${pkgs.btrfs-progs}/bin/mkfs.btrfs "$out/libexec/cang-helpers/mkfs.btrfs"
        ln -s ${pkgs.util-linux}/bin/blkid "$out/libexec/cang-helpers/blkid"
        ln -s ${pkgs.passt}/bin/pasta "$out/libexec/cang-helpers/pasta"
        ln -s ${pkgs.passt}/bin/passt "$out/libexec/cang-helpers/passt"
        ln -s ${pkgs.strace}/bin/strace "$out/libexec/cang-helpers/strace"
        # The workspace reverse share's host half. It stays a plain child of the
        # cang process - `fusermount3` needs its setuid mount, which
        # `no_new_privs` in cang's sandbox would refuse - so it is installed as a
        # helper rather than confined like the render server.
        if [ -x "$out/bin/relay-pump" ]; then
          mv "$out/bin/relay-pump" "$out/libexec/cang-helpers/relay-pump"
        fi
        ln -s ${pkgs.virglrenderer}/libexec/virgl_render_server "$out/libexec/cang-helpers/virgl_render_server"
        ${pkgs.lib.optionalString (libkrunfw != null) ''
          for library in ${pkgs.lib.getLib libkrunfw}/lib/libkrunfw.so*; do
            ln -s "$library" "$out/lib/cang/$(basename "$library")"
          done
        ''}
      '';
      # libkrun opens the firmware (`libkrunfw.so.5`) by soname, from the cang
      # process itself. That used to resolve through the dlopen'd libkrun.so's
      # `$ORIGIN` runpath; now the binary carries a package-relative rpath for it,
      # which also keeps `$out/bin/cang` runnable without a wrapper.
      #
      # The second run path is for `libvirglrenderer.so.1`, which the binary
      # needs because it links libkrun (whose GPU device links vrend). The
      # pinned toolchain's link step does not leave the linker's search
      # directories in the output, so the package states them: without them the
      # loader cannot start `$out/bin/cang` outside a shell that already has the
      # store on `LD_LIBRARY_PATH`. `libvirglrenderer.so.1` carries its own run
      # path for everything below it.
      postFixup = ''
        patchelf --add-rpath '$ORIGIN/../lib/cang' "$out/bin/cang"
        patchelf --add-rpath '${pkgs.lib.makeLibraryPath libkrunBuildInputs}' "$out/bin/cang"
      '';
    }
    // ciSccacheEnv
    // ciSccacheAttrs
  );

  muslTarget =
    if pkgs.stdenv.hostPlatform.system == "x86_64-linux" then
      "x86_64-unknown-linux-musl"
    else if pkgs.stdenv.hostPlatform.system == "aarch64-linux" then
      "aarch64-unknown-linux-musl"
    else
      throw "cang-musl is only supported on Linux";

  # The musl guest init stays on `pkgsStatic`'s rustPlatform rather than the
  # pinned toolchain: it builds with `CARGO_BUILD_TARGET` on a musl target, and
  # the static package set is what carries a rustc and std for it. Nothing it
  # compiles is shared with the host crate graph beyond the protocol crates.
  cangMuslPackage = pkgs.pkgsStatic.rustPlatform.buildRustPackage (
    {
      pname = "cang";
      version = cangVersion;
      inherit src;

      # The workspace lock now resolves libkrun's crates too, so the musl build
      # needs the same vendored registry for resolution even though it compiles
      # only `cang-guest-init`.
      inherit cargoDeps;

      nativeBuildInputs = ciSccacheNativeBuildInputs;

      env = mimallocEnv;
      CARGO_BUILD_TARGET = muslTarget;

      # The same two hook exports as the host package: `zstd-sys` is not built
      # here (only `cang-guest-init` and `cang-guest-relay` are), but
      # `CARGO_BUILD_JOBS` reaches the guest-init tests, which assert the
      # count the *guest* shell derives and read a user's own value instead
      # while the sandbox names one. See the host package's `postConfigure`.
      postConfigure = ''
        unset ZSTD_SYS_USE_PKG_CONFIG
      '';
      preCheck = ''
        unset CARGO_BUILD_JOBS
      '';
      # The workspace reverse share's guest half ships in the same store path as
      # the bootstrap, so `cang-guest-init` resolves it as a sibling
      # (`/nix/store/<hash>-cang/bin/cang-guest-relay`) and no store path has to
      # be baked into a launch.
      cargoBuildFlags = [
        "--package"
        "cang-guest-init"
        "--package"
        "cang-guest-relay"
      ];
      cargoTestFlags = [
        "--package"
        "cang-guest-init"
        "--package"
        "cang-guest-relay"
      ];
    }
    // ciSccacheEnv
    // ciSccacheAttrs
  );
in
{
  inherit rustPackage cangMuslPackage;
}
