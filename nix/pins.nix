let
  cargoToml = builtins.fromTOML (builtins.readFile ../Cargo.toml);
in
{
  cangVersion = cargoToml.workspace.package.version;

  # The image's `pi` and its `bun` are the two artifacts zeroqn/pi publishes, as
  # the per-system assets of one `pi-v<version>` release (that tree's
  # `tui/nix/manifest.nix`): `pi` compiled ahead of time with Bun's `--aot`
  # (`nix/pkgs/pi-aot.nix`), and the Bun canary that compiled it
  # (`nix/pkgs/bun-aot.nix`). `tui/flake.nix` there is the source of both
  # packages; the release copies their pinned bytes beside the host so neither a
  # downstream build nor an old pin depends on oven-sh's movable `canary` tag.
  # The host is stock upstream pi (no fork, no per-release patch), so what cang
  # ships is exactly that release's executable and the assets beside it.
  #
  # `bunVersion`/`bunRevision` are the executable's own output (`bun --version`,
  # `bun --revision`), not the archive's canary-date label; the image asserts
  # both. Refreshed by scripts/update-pi-aot.sh from that `tui/nix/manifest.nix`.
  #
  # `systems` is exactly the manifest's per-system list, which is x86_64-linux
  # alone for this release: zeroqn/pi publishes no aarch64 `pi-aot`/`bun-aot`
  # asset for it (its manifest carries no aarch64 entry), so a system without an
  # entry makes `nix/pkgs/pi-aot.nix` and `nix/pkgs/bun-aot.nix` refuse instead
  # of building a pair the release does not ship.
  piAotRelease = {
    owner = "zeroqn";
    repo = "pi";
    tag = "pi-v1.10.0-r2";
    version = "1.10.0";
    bunVersion = "1.5.0";
    bunRevision = "1.5.0-canary.1+bb127875f";
    systems = {
      x86_64-linux = {
        piAot = {
          asset = "pi-aot-1.10.0-x86_64-linux.tar.gz";
          hash = "sha256-DHNr9tfo+wEn9kP/KIDNnAclHl/36vb9egfrnqKZzKg=";
        };
        bunAot = {
          asset = "bun-aot-canary-20261215-x86_64-linux.zip";
          hash = "sha256-ZPtwx9zltal99OV+PfOO6Bgm0pfOCNB/XUAPujAO9pY=";
        };
      };
    };
  };

  # The Rust terminal client for that host: `rpi`, published on its own
  # `tui-v<version>` release stream of the same repository (its
  # `tui/nix/manifest-tui.nix`) so a client release never waits for a pi one.
  # `nix/pkgs/pi-tui.nix` installs the released client and wraps it with
  # `PI_TUI_HOST` naming the AOT host above, so `rpi` starts that exact pi in
  # `--mode rpc` - the client has no host flag and otherwise falls back to
  # whatever `pi` its `PATH` finds. Refreshed by scripts/update-pi-tui.sh.
  #
  # The pin lists exactly the systems the client's manifest lists; a system
  # without an entry makes `nix/pkgs/pi-tui.nix` refuse rather than install a
  # client the release does not ship.
  piTuiRelease = {
    owner = "zeroqn";
    repo = "pi";
    tag = "tui-v0.1.1";
    version = "0.1.1";
    systems = {
      x86_64-linux = {
        piTui = {
          asset = "pi-tui-0.1.1-x86_64-linux.tar.gz";
          hash = "sha256-KZnFfMXTpFtfhNK9UJR4aKNNQd5hbgiISt8v35w9w8U=";
        };
      };
    };
  };

  # Pinned by scripts/update-herdr.sh (tag + per-system asset hashes).
  # Prebuilt mesa carrying cang's VA-API encode fixes (nix/lib/mesa-patched.nix).
  # `.github/workflows/build-mesa.yml` builds it and fills `systems` with the
  # published asset per platform; while a platform is absent, nix/lib/mesa-cang.nix
  # falls back to building the same patches from source.
  mesaPrebuiltRelease = {
    owner = "zeroqn";
    repo = "cang";
    tag = "alpha";
    version = "26.3.3";
    revision = "mesa-26.3.3";
    systems = {
      x86_64-linux = {
        asset = "mesa-26.3.3-x86_64-linux.tar.gz";
        hash = "sha256-C4etj1KdUJEKMAJkiIE+l2k96glXVWjbCtH2PdW5U5Y=";
      };
    };
  };

  # cang's virglrenderer source (nix/lib/virglrenderer-patched.nix): a post-1.3.0
  # upstream revision plus cang's host-side patches. The revision is main rather
  # than a release because nixpkgs still pins 1.3.0, and it drags in the vrend
  # robustness fixes since (shader/resource bounds and NULL checks, sampler-view
  # swizzle, sync-thread teardown), the glibc 2.43 build fix, and the amdgpu
  # `inttypes` fix nixpkgs otherwise carries as its own patch. Note that the
  # panfrost `res_id_count` fix in it is NOT reachable from cang: cang does not
  # support ARM/Mali hosts and the nixpkgs build's `-Ddrm-renderers` list
  # (amdgpu-experimental, asahi, msm) does not compile the panfrost renderer in.
  #
  # The revision builds venus-protocol as a meson subproject; a Nix build has no
  # network, so the wrap's checkout is pinned and vendored by
  # nix/lib/virglrenderer-patched.nix.
  virglrendererSource = {
    rev = "502822354d59757c4b0e0d2c2d6b61ff1a1abd63";
    hash = "sha256-JFT35ChsNpB7FTEyM2SkWl9Zlu5BmWakzPDQHCTxLfw=";
    venusProtocolTag = "v1.1.3";
    venusProtocolHash = "sha256-epSb26uLAbHYBDr+ju6rzFu4ozD/LUpRuou6hA/BFRM=";
  };

  # Prebuilt virglrenderer carrying the same patches.
  # `.github/workflows/build-virglrenderer.yml` builds it and fills `systems` with
  # the published asset per platform; while a platform is absent,
  # nix/lib/virglrenderer-cang.nix falls back to building the same source.
  # `revision` records the virglrendererSource.rev the assets were built from -
  # the upstream version does not move when the revision does.
  virglrendererPrebuiltRelease = {
    owner = "zeroqn";
    repo = "cang";
    tag = "alpha";
    version = "1.3.0-50282235-pbc5816b3";
    revision = "502822354d59757c4b0e0d2c2d6b61ff1a1abd63";
    # Empty on purpose: the asset for this revision does not exist yet. The push
    # that moves `virglrendererSource.rev` is what makes
    # `.github/workflows/build-virglrenderer.yml` build it, upload it to the
    # rolling `alpha` release and commit the `systems` entry here (it reads the
    # same pin, so this block's `version`/`revision` are already what it writes).
    # Until then `nix/lib/virglrenderer-cang.nix` falls back to the source build -
    # and its `prebuiltIsCurrent` guard refuses a stale asset even if one is
    # listed.
    systems = {
      # The prebuilt asset predates `virglrenderer-chroma-enum-263.patch`; build
      # from source until the asset is republished with the Mesa 26.3.2 wire fix.
      x86_64-linux = {
        asset = "virglrenderer-1.3.0-50282235-pbc5816b3-x86_64-linux.tar.gz";
        hash = "sha256-AX6y40J0tPDqd26e18ufXMMr48C3UqF/r5ZChe3+HJ8=";
      };
    };
  };

  # The prebuilt waypipe the guest image ships. It is zeroqn/headless's published
  # `waypipe-bin` release asset - that repository's `waypipe/prebuilt-package.nix`
  # recipe, built from the upstream revision below with the fork's
  # vsock-buffer-128m patch - taken from its rolling `main-build` prerelease, so
  # the asset name (not the tag) carries the revision. The guest's waypipe server
  # and a host client built from the same asset then speak the same waypipe
  # protocol. `systems` mirrors that repository's `release-assets.json`, which
  # `scripts/update-waypipe-prebuilt.sh` refreshes.
  waypipePrebuiltRelease = {
    owner = "zeroqn";
    repo = "headless";
    tag = "main-build";
    version = "0.11.2-unstable-2026-09-26";
    revision = "6cccb84b74f2e9e5e88a77d004a58c7a87f5b97e";
    systems = {
      x86_64-linux = {
        asset = "waypipe-6cccb84b-x86_64-linux.tar.gz";
        hash = "sha256-C2BUekOLe6TEWv98i92zV0ljj4YML12hPopU8K5N6iU=";
      };
    };
  };

  # The prebuilt mimalloc the image preloads for its Nix-linked binaries and the
  # launcher preloads into the venus render server. It is zeroqn/headless's
  # published `mimalloc-bin` release asset - that repository's
  # `mimalloc/prebuilt-package.nix` recipe - taken from its rolling `main-build`
  # prerelease, so the asset name carries the version. Newer than nixpkgs'
  # (3.3.2, which faults when a preload is called before its own initialisation;
  # see nix/lib/mimalloc-cang.nix), and the same object the headless desktop uses.
  mimallocPrebuiltRelease = {
    owner = "zeroqn";
    repo = "headless";
    tag = "main-build";
    version = "3.7.1";
    systems = {
      x86_64-linux = {
        asset = "mimalloc-3.7.1-x86_64-linux.tar.gz";
        hash = "sha256-E3Pgbk6ibAvNiCg5r1wU27kob7W9c26F5I5hLCsvCSs=";
      };
    };
  };

  herdrPrebuiltRelease = {
    owner = "herdrdev";
    repo = "herdr";
    tag = "v0.9.5";
    systems = {
      x86_64-linux = {
        asset = "herdr-linux-x86_64";
        hash = "sha256-FNnovItKngEY13wyJm921GHwm0A0LrI3UpYL2J9Zkp0=";
      };
      aarch64-linux = {
        asset = "herdr-linux-aarch64";
        hash = "sha256-F9dTby2lCFlSNoDvJ53/ysjkojX05G/o2mwuxEFBiXw=";
      };
    };
  };

  # Refreshed by scripts/update-fresh-prebuilt.sh (tag + per-system asset
  # hashes); that updater refuses to pin a release younger than two days.
  freshPrebuiltRelease = {
    owner = "sinelaw";
    repo = "fresh";
    tag = "v0.5.3";
    systems = {
      x86_64-linux = {
        asset = "fresh-editor-x86_64-unknown-linux-musl.tar.gz";
        hash = "sha256-Ad1A+HO5Qg35tfCicaEs7WcUDb1KmQ6egmcJHF91zbU=";
      };
      aarch64-linux = {
        asset = "fresh-editor-aarch64-unknown-linux-musl.tar.gz";
        hash = "sha256-ISlHWXilDdgQa7n1ij1o6GdAplVFBMPfNSGAhu5licY=";
      };
    };
  };

  rmuxPrebuiltRelease = {
    owner = "Helvesec";
    repo = "rmux";
    tag = "v0.10.0";
    systems = {
      x86_64-linux = {
        asset = "rmux-0.10.0-linux-x86_64.tar.gz";
        hash = "sha256-G+wR7/CMMxPDpAAZbnqT0AuK1KJPge8T3rsDNVwmlsU=";
      };
      aarch64-linux = {
        asset = "rmux-0.10.0-linux-aarch64.tar.gz";
        hash = "sha256-fpFlYOoPuQhkuMJOXQ+BtOPgsBO4qtWrU4Odfo5eGSY=";
      };
    };
  };

  # Pinned by scripts/update-dolt-prebuilt.sh (tag + per-system asset hashes).
  doltPrebuiltRelease = {
    owner = "dolthub";
    repo = "dolt";
    tag = "v2.3.2";
    systems = {
      x86_64-linux = {
        asset = "dolt-linux-amd64.tar.gz";
        hash = "sha256-eilJ+isrN5nuHlfm1kUZqNZdZ1/YMvZGnU4H5aHHKxQ=";
      };
      aarch64-linux = {
        asset = "dolt-linux-arm64.tar.gz";
        hash = "sha256-siMehOBq35XqgcboiUCe56ct5alssDu/G/NDOsdjz5w=";
      };
    };
  };

  # Pinned by scripts/update-beads-prebuilt.sh (tag + per-system asset hashes).
  beadsPrebuiltRelease = {
    owner = "gastownhall";
    repo = "beads";
    tag = "v1.3.0-rc.1";
    systems = {
      x86_64-linux = {
        asset = "beads_1.3.0-rc.1_linux_amd64.tar.gz";
        hash = "sha256-8CO25ild0W82hli6XUv/6ZHDaF3kDm3OknX6WGmr9s4=";
      };
      aarch64-linux = {
        asset = "beads_1.3.0-rc.1_linux_arm64.tar.gz";
        hash = "sha256-NMpPH3ij0nyNgzAu9mydY5bgCfcbGHB6giVTjP31DYw=";
      };
    };
  };

  # Pinned to the published `@pydantic/monty-linux-x64-musl` npm tarball. The pin
  # records the *protocol window*, not a version equality: `crates/monty-proto/
  # src/lib.rs` at the tag declares `PROTOCOL_VERSION = 9` and
  # `MIN_SUPPORTED_PROTOCOL_VERSION = 7`, so this worker serves clients 7
  # through 9 - and a `Configure` outside that range is fatal to the handshake
  # ("unsupported protocol version 6 (server supports protocol versions 7 to 9,
  # try updating to a newer client version)"). The `@pydantic/monty` JS client
  # the RLM / code-mode / skill-bridge extensions install must therefore stay
  # inside that window; they moved to 1.7.0 (protocol 9) with this bump.
  montyPrebuiltRelease = {
    version = "1.7.0";
    systems = {
      x86_64-linux = {
        asset = "monty-linux-x64-musl-1.7.0.tgz";
        hash = "sha256-/E5u/q0DldMuImvN6qjeh2+GFFu//8ZIyLz0nwJQ7/c=";
      };
    };
  };

  containerLibPolicySeccompJson = {
    owner = "containers";
    repo = "container-libs";
    rev = "8840603a8795210e1cc80aac1b81eb7acfa9dbee";
    path = "common/pkg/seccomp/seccomp.json";
    hash = "sha256-m3VSAlFq7ktF2dQRq4AMIP5PevlxZqk7fwfVsWwaTs0=";
  };

  libkrunfwRelease = {
    owner = "zeroqn";
    repo = "libkrunfw";
    tag = "v5.6.2-cang.10";
    systems = {
      x86_64-linux = {
        asset = "libkrunfw-x86_64-kvm-lto.tgz";
        hash = "sha256-gaAgGTtHP/T8ZfSPgVUqQqy1f8fW0Rypwhsd4pwiz18=";
      };
      aarch64-linux = {
        tag = "v5.6.2-cang-lts.2";
        asset = "libkrunfw-aarch64.tgz";
        hash = "sha256-h3hUVLwxFaD7Iw26Bjva0cKLtCj4bVjEUjRrOwv2SQw=";
      };
      riscv64-linux = {
        tag = "v5.6.2-cang-lts.2";
        asset = "libkrunfw-riscv64.tgz";
        hash = "sha256-CGiyU7TIXEfvCc3s2mpp9n+HwiX0Vgq771Dxpq73iL0=";
      };
    };
  };

  cangPrebuiltRelease = {
    owner = "zeroqn";
    repo = "cang";
    # Pinned by scripts/update-cang-prebuilt.sh, which rejects wrapper-script,
    # legacy flake-locked, and concrete /nix/store/<hash>-referencing cang
    # release payloads. Each system entry carries the release's two assets: the
    # `cang` ELF and `relayPumpAsset`/`relayPumpHash`, the workspace relay's host
    # half (`cang-relay-pump-*`). The updater pins them together or not at all.
    tag = "v0.32.6";
    systems = {
      x86_64-linux = {
        asset = "cang-v0.32.6-x86_64-unknown-linux-gnu";
        # The bytes CI published for the source this pin sits on: `just release
        # <version>` reads the hash from the main push's own release run, whose
        # alpha asset is the same file the tag publishes. Never pin a locally
        # normalized asset - which patchelf normalized it decides the byte
        # stream, and v0.15.1 shipped a pin for the wrong one. See the cang
        # release scheme in docs/maintenance.md.
        hash = "sha256-CDvmX46htvOBhV7DMQb2RHmJBOrcEPxvVYnyYDdwoY4=";
        relayPumpAsset = "cang-relay-pump-v0.32.6-x86_64-unknown-linux-gnu";
        relayPumpHash = "sha256-FxREfJLtlGZDw3tfmF0Sa7QVpF1S7UAbf+YS0hrEgFo=";
      };
    };
  };

  rtkPrebuiltRelease = {
    owner = "rtk-ai";
    repo = "rtk";
    tag = "v1.0.1";
    systems = {
      x86_64-linux = {
        asset = "rtk-x86_64-unknown-linux-musl.tar.gz";
        binary = "rtk";
        hash = "sha256-W5GcO8y3mbZ6YYZtDmF0EKT83xc+JhREDlneL6IANDY=";
      };
    };
  };

  # Pinned by scripts/update-zvec-grep-source.sh (rev + srcHash). The revision
  # carries the Rust rewrite under `rust/`, which is what the image and downstream
  # consumers get as `zg`; upstream publishes no Rust binary (its release assets
  # and platform npm packages are the TypeScript build), so
  # nix/pkgs/zvec-grep.nix compiles it.
  # The revision is the commit upstream's v0.3.1 tag names - the release
  # whose workspace version is the port itself (`[workspace.package] version`),
  # so `version` normally matches it. The package still stamps `version` into
  # every `env!("CARGO_PKG_VERSION")` site, because that workspace version sat at
  # 0.0.1 through the whole rewrite and may drift again.
  # The stamp also moves when cang carries its own patches: 0.3.1 is that tag plus
  # the ArkTS/GLSL format registration in nix/pkgs/zvec-grep.nix. `zvecRustLib`
  # below is pinned to the crate version the workspace's
  # `zvec-rust`/`zvec-rust-build` deps require.
  zvecGrep = {
    version = "0.3.1";
    owner = "zvec-ai";
    repo = "zvec-grep";
    rev = "40b6005bd9adc784cf24c41afd2e753c883e44d4";
    srcHash = "sha256-9Knxg5TEDpQj1iRViga/EkAKsrTJioBRj9TjkmWOTeA=";
  };

  # zvec's C API shared library (`libzvec_c_api.so` plus the jieba dictionary the
  # Rust bindings load relative to it), taken from zvec-ai/zvec-rust's own prebuilt
  # release asset for the crate version the zvec-grep workspace pins.
  # `zvec-rust-build` resolves `ZVEC_LIB_DIR` before downloading or CMake-building
  # the C++ vector database, so pointing it here keeps the ABI matched and the Nix
  # build offline.
  zvecRustLib = {
    version = "0.8.1";
    owner = "zvec-ai";
    repo = "zvec-rust";
    asset = "zvec-prebuilt-x86_64-unknown-linux-gnu.tar.gz";
    hash = "sha256-xnj0XbDeF2UHMLg1OQIZ8me1CPKOdykbOBE4v3TkVa0=";
  };

  # Prebuilt zg built from the zvecGrep revision above.
  # `.github/workflows/build-zg.yml` builds it and fills `systems` with the
  # published asset per platform; while a platform is absent,
  # nix/lib/zvec-grep-cang.nix falls back to building the same source, so the
  # container build stays reproducible before an asset exists.
  zgPrebuiltRelease = {
    owner = "zeroqn";
    repo = "cang";
    tag = "alpha";
    version = "0.3.1";
    revision = "40b6005bd9adc784cf24c41afd2e753c883e44d4";
    # The Vulkan build (`nix/pkgs/patches/zvec-grep-vulkan-backend.patch`), whose
    # asset is ~2x the non-Vulkan one: llama.cpp's 155 shaders are compiled to
    # SPIR-V at build time and embedded. `build-zg.yml` rebuilt and uploaded it
    # under the same name; these are its bytes.
    systems = {
      x86_64-linux = {
        asset = "zg-0.3.1-40b6005b-x86_64-linux.tar.gz";
        hash = "sha256-0dx3JtF/9Uqr1k+AgecX0Drwt6ZnoRlIOxFaTNp/Hcw=";
      };
    };
  };

  # The guest's compiler cache: upstream `kunobi-ninja/kache` release assets,
  # not nixpkgs' `pkgs.kache`. nixpkgs carries the package as a source build
  # whose version follows a channel - `nixos-unstable` still says 2.2.0 - while
  # upstream publishes static musl tarballs with a `.sha256` beside each one, the
  # same shape the other prebuilt pins here take. `nix/pkgs/kache-prebuilt.nix`
  # installs the four binaries of the tarball (`kache`, the `kache-engine` it
  # runs beside, and the `kache-cl`/`kache-clang-cl` C/C++ shims).
  #
  # Refreshed by scripts/update-kache-prebuilt.sh, which hashes the asset bytes
  # and refuses a pin whose `.sha256` sidecar disagrees with them.
  kachePrebuiltRelease = {
    owner = "kunobi-ninja";
    repo = "kache";
    tag = "v2.4.0";
    version = "2.4.0";
    systems = {
      x86_64-linux = {
        asset = "kache-x86_64-unknown-linux-musl.tar.gz";
        hash = "sha256-bcX+sv3MmCU4hpvA0PY60NosjxosImSedwf/TrTbqrc=";
      };
      aarch64-linux = {
        asset = "kache-aarch64-unknown-linux-musl.tar.gz";
        hash = "sha256-Bh4CIyuhtfZKC7O44c25fNLf8SkyoVImZuMmcfgYKq4=";
      };
    };
  };
}
