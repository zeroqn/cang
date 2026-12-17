const FLAKE_NIX: &str = include_str!("../../../flake.nix");
const ADR_0005_NEUTRAL_CANG_PREBUILT_ASSETS_MD: &str =
    include_str!("../../../docs/adr/0005-neutral-cang-prebuilt-assets.md");
const ADR_0008_CANG_LINKS_LIBKRUN_RUST_API_MD: &str =
    include_str!("../../../docs/adr/0008-cang-links-libkrun-rust-api.md");
const GLOSSARY_MD: &str = include_str!("../../../GLOSSARY.md");
const MAINTENANCE_MD: &str = include_str!("../../../docs/maintenance.md");
const JUSTFILE: &str = include_str!("../../../Justfile");
const CANG_RELEASE_SH: &str = include_str!("../../../scripts/cang-release.sh");
const UPDATE_CANG_PREBUILT_SH: &str = include_str!("../../../scripts/update-cang-prebuilt.sh");
const README_ROOT: &str = include_str!("../../../README.md");
const DEVSHELL_NIX: &str = include_str!("../../../nix/shell/devshell.nix");
const LAYERS: &str = include_str!("../../../nix/image/layers.nix");
const CONTAINER_NIX: &str = include_str!("../../../nix/image/container.nix");
const IMAGE_CONFIG_NIX: &str = include_str!("../../../nix/image/config.nix");
const NIX_CONFIG_NIX: &str = include_str!("../../../nix/image/nix-config.nix");
const IMAGE_CHECKS_NIX: &str = include_str!("../../../nix/image/checks.nix");
const NIX_STORE_DB_CHECK_NIX: &str = include_str!("../../../nix/image/nix-store-db-check.nix");
const NIX_STORE_REPAIR_NIX: &str = include_str!("../../../nix/image/nix-store-repair.nix");
const BUILD_MD: &str = include_str!("../../../docs/build.md");
const NIX_GENERATION_SMOKE: &str =
    include_str!("../../../tools/nix-generation-smoke/nix-generation-smoke.sh");
const PINS_NIX: &str = include_str!("../../../nix/pins.nix");
const WORKSPACE_SRC_NIX: &str = include_str!("../../../nix/pkgs/workspace-src.nix");
const CARGO_TOML: &str = include_str!("../../../Cargo.toml");
const SECCOMP_JSON_NIX: &str =
    include_str!("../../../nix/pkgs/container-lib-policy-seccomp-json.nix");
const CANG_RUST_NIX: &str = include_str!("../../../nix/pkgs/cang-rust.nix");
const RUST_TOOLCHAIN_NIX: &str = include_str!("../../../nix/lib/rust-toolchain.nix");
const SYSTEMS_NIX: &str = include_str!("../../../nix/lib/systems.nix");
const CLANG_WILD_WRAPPER_NIX: &str = include_str!("../../../nix/lib/clang-wild-wrapper.nix");
const FLAKE_LOCK: &str = include_str!("../../../flake.lock");
const CANG_PREBUILT_NIX: &str = include_str!("../../../nix/pkgs/cang-prebuilt.nix");
const NIXOS_MODULE_NIX: &str = include_str!("../../../nix/nixos-module.nix");
const SERVICE_DISCOVERY_MD: &str = include_str!("../../../docs/service-discovery.md");
const NETWORKING_MD: &str = include_str!("../../../docs/networking.md");
const DIAGNOSTICS_MD: &str = include_str!("../../../docs/diagnostics.md");
const GUEST_LOOPBACK_RS: &str =
    include_str!("../../../crates/cang-guest-init/src/guest_init/components/net/loopback.rs");
const GUEST_ENTRY_RS: &str =
    include_str!("../../../crates/cang-guest-init/src/guest_init/runtime/cang.rs");
const REGISTRY_GUIDE_MD: &str = include_str!("../../../crates/cang/assets/registry-guide.md");
const EXECUTOR_RS: &str = include_str!("../../../crates/cang/src/runtime/launch/config/model.rs");
const TEST_YML: &str = include_str!("../../../.github/workflows/test.yml");
const PUBLISH_RELEASE_YML: &str = include_str!("../../../.github/workflows/publish_release.yml");
const PUBLISH_IMAGE_YML: &str = include_str!("../../../.github/workflows/publish_image.yml");
const PUBLISH_DEV_IMAGE_YML: &str =
    include_str!("../../../.github/workflows/publish_dev_image.yml");
fn nix_list_body<'a>(source: &'a str, list_name: &str) -> &'a str {
    source
        .split(&format!("{list_name} = ["))
        .nth(1)
        .and_then(|tail| tail.split("];").next())
        .unwrap_or_else(|| panic!("{list_name} list should exist"))
}

fn nix_top_level_attr_body<'a>(source: &'a str, attr_name: &str) -> &'a str {
    source
        .split(&format!("  {attr_name} = {{\n"))
        .nth(1)
        .and_then(|tail| tail.split("\n  };").next())
        .unwrap_or_else(|| panic!("{attr_name} attrset should exist"))
}

fn is_numeric(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
}

/// A permanent fork release tag of the form `v<upstream version>-cang.<n>`, or
/// `v<upstream version>-cang-lts.<n>` for the LTS kernel line. The fork CI
/// publishes these on demand and never prunes them; its rolling `<line>-<sha>`
/// prereleases are deleted once ten newer ones exist per line.
fn is_versioned_fork_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let rest = match rest.rsplit_once("-cang-lts.") {
        Some((base, counter)) => (base, counter),
        None => match rest.rsplit_once("-cang.") {
            Some((base, counter)) => (base, counter),
            None => return false,
        },
    };
    let (base, counter) = rest;
    let parts: Vec<&str> = base.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_numeric(part)) && is_numeric(counter)
}

/// A permanent cang release tag of the form `v<major>.<minor>.<patch>`. The
/// release workflow never prunes versioned releases, while it keeps only the 20
/// newest rolling `sha-<revision>` prereleases.
fn is_cang_version_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_numeric(part))
}

/// Every `tag = "<release>";` inside a pinned release attrset, in order.
fn pinned_release_tags(attr_name: &str) -> Vec<(usize, String)> {
    let body = nix_top_level_attr_body(PINS_NIX, attr_name);
    body.split("tag = \"")
        .skip(1)
        .enumerate()
        .filter_map(|(index, tail)| tail.split('"').next().map(|tag| (index, tag.to_owned())))
        .collect()
}

fn pinned_release_tag(attr_name: &str) -> String {
    let body = nix_top_level_attr_body(PINS_NIX, attr_name);
    body.split("tag = \"")
        .nth(1)
        .and_then(|tail| tail.split('"').next())
        .unwrap_or_else(|| panic!("{attr_name} should pin a release tag"))
        .to_owned()
}

fn heredoc_bodies<'a>(source: &'a str, start: &str, end: &str) -> Vec<&'a str> {
    source
        .split(start)
        .skip(1)
        .filter_map(|tail| tail.split(end).next())
        .collect()
}

fn all_heredoc_bodies(source: &str) -> Vec<&str> {
    heredoc_bodies(source, "cat > release-notes.md <<EOF_NOTES", "EOF_NOTES")
}

fn assert_no_unescaped_backticks(source: &str) {
    let mut escaped = false;
    for character in source.chars() {
        if character == '`' && !escaped {
            panic!("unescaped backtick would execute as shell command substitution");
        }
        escaped = character == '\\' && !escaped;
        if character != '\\' {
            escaped = false;
        }
    }
}

#[test]
fn flake_exposes_container_lib_seccomp_policy_package() {
    for required in [
        "containerLibPolicySeccompJson = import ./nix/pkgs/container-lib-policy-seccomp-json.nix",
        "container-lib-policy-seccomp-json = containerLibPolicySeccompJson;",
        "containerLibPolicySeccompJson",
    ] {
        assert!(FLAKE_NIX.contains(required), "missing {required}");
    }
}

#[test]
fn flake_exposes_nixos_module_for_fuse_helper() {
    assert!(
        FLAKE_NIX.contains("nixosModules.default = import ./nix/nixos-module.nix;"),
        "flake.nix should expose the NixOS module"
    );
    assert!(
        NIXOS_MODULE_NIX.contains("programs.fuse.enable = true;"),
        "the NixOS module should enable programs.fuse for fusermount3"
    );
    for required in ["cang.nixosModules.default", "programs.fuse.enable = true"] {
        assert!(
            README_ROOT.contains(required),
            "README.md missing {required}"
        );
    }
}

#[test]
fn flake_exposes_cang_outputs() {
    for required in [
        "cangImage = mkImage rustPackages.cangMuslPackage;",
        "cang = rustPackages.rustPackage;",
        "prebuiltCang = import ./nix/pkgs/cang-prebuilt.nix",
        "cang-prebuilt = prebuiltCang;",
        "cang-musl = rustPackages.cangMuslPackage;",
        "cang-musl-ci-sccache = rustPackagesCiSccache.cangMuslPackage;",
        "container = cangImage;",
        "cang-ci-sccache = rustPackagesCiSccache.rustPackage;",
        "container-ci-sccache = cangImageCiSccache;",
        "container-nix-db-metadata = cangImageChecks.imageConfigNixDbRefs;",
    ] {
        assert!(FLAKE_NIX.contains(required), "missing {required}");
    }
}

/// The fork checkouts a build compiles arrive as flake inputs, not as Git
/// submodule contents: a flake's own source cannot carry those, and
/// `inputs.self.submodules = true` only records `submodules = true` on the
/// ref a downstream `github:` lock writes, which that scheme then rejects with
/// "input attribute 'submodules' not supported by scheme 'github'"
/// (NixOS/nix#13571).
#[test]
fn fork_sources_are_flake_inputs_grafted_into_the_workspace() {
    for required in [
        "libkrun-src = {",
        "libkrunfw-src = {",
        "rutabaga-gfx-src = {",
        "url = \"github:zeroqn/libkrun/cang\";",
        "url = \"github:zeroqn/libkrunfw/cang\";",
        "url = \"github:zeroqn/rutabaga_gfx/cang\";",
        "rutabagaGfxSrc = rutabaga-gfx-src;",
        "flake = false;",
        "workspaceSrc = import ./nix/pkgs/workspace-src.nix {",
    ] {
        assert!(FLAKE_NIX.contains(required), "missing {required}");
    }
    assert!(
        !FLAKE_NIX.contains("self.submodules = true;"),
        "inputs.self.submodules poisons a downstream github: lock ref without \
         carrying submodule contents; the fork inputs do that instead"
    );
    for required in [
        "cp -r --no-preserve=mode,ownership ${libkrunSrc} $out/deps/libkrun",
        "cp -r --no-preserve=mode,ownership ${libkrunfwSrc} $out/deps/libkrunfw",
        "cp -r --no-preserve=mode,ownership ${rutabagaGfxSrc} $out/deps/rutabaga_gfx",
    ] {
        assert!(WORKSPACE_SRC_NIX.contains(required), "missing {required}");
    }
    // libkrun's `rutabaga_gfx` dependency is patched to the checkout cang grafts
    // in, so both builds and the lock use `deps/rutabaga_gfx` rather than a
    // revision fetched from GitHub (the fork carries VIRGL_RENDERER_USE_VIDEO).
    for required in [
        "[patch.\"https://github.com/zeroqn/rutabaga_gfx\"]",
        "rutabaga_gfx = { path = \"deps/rutabaga_gfx\" }",
    ] {
        assert!(CARGO_TOML.contains(required), "missing {required}");
    }
}

/// `cang-dev` used to live in the `nix/dev` sub-flake, whose source was the
/// same submodule-less tree as the root flake's. It is a root output now, and
/// every build compiles the grafted workspace source instead of `self`.
#[test]
fn flake_exposes_cang_dev_output_from_the_grafted_source() {
    for required in [
        "cang-dev = rustPackagesDev.rustPackage;",
        "rustPackagesDev = import ./nix/pkgs/cang-rust.nix {",
        "libkrunfw = libkrunfwLocal;",
        "libkrunfwSrc = libkrunfw-src;",
    ] {
        assert!(FLAKE_NIX.contains(required), "missing {required}");
    }
    assert_eq!(
        FLAKE_NIX.matches("src = workspaceSrc;").count(),
        3,
        "cang, cang-ci-sccache and cang-dev should all build the grafted workspace source"
    );
}

#[test]
fn crun_fork_is_removed_from_the_flake_and_image_modules() {
    for (label, source) in [
        ("flake.nix", FLAKE_NIX),
        ("nix/image/layers.nix", LAYERS),
        ("nix/image/container.nix", CONTAINER_NIX),
        ("nix/image/checks.nix", IMAGE_CHECKS_NIX),
    ] {
        for removed in [
            "nix/pkgs/crun.nix",
            "crun = import",
            "crun = crun;",
            "crun ? pkgs.crun",
            "podman.override",
            "podman ? pkgs.podman",
        ] {
            assert!(
                !source.contains(removed),
                "{label} still contains {removed}"
            );
        }
    }
    assert!(
        LAYERS.contains("pkgs.crun"),
        "the image should still ship the nixpkgs crun for guest podman"
    );
    assert!(
        FLAKE_NIX.contains("podman = pkgs.podman;"),
        "the flake should expose the plain nixpkgs podman"
    );
}

#[test]
fn dirge_and_omp_surface_is_removed() {
    for removed in [
        "dirgeSandboxPrebuiltRelease",
        "ompPrebuiltRelease",
        "dirgePrebuilt",
        "ompPrebuilt",
        "dirge-prebuilt",
        "omp-prebuilt",
        "nix/pkgs/dirge.nix",
        "nix/pkgs/omp-prebuilt.nix",
    ] {
        for (label, source) in [("flake.nix", FLAKE_NIX), ("nix/pins.nix", PINS_NIX)] {
            assert!(
                !source.contains(removed),
                "{label} still contains {removed}"
            );
        }
    }
}

#[test]
fn publish_image_workflows_publish_only_cang() {
    for workflow in [PUBLISH_IMAGE_YML, PUBLISH_DEV_IMAGE_YML] {
        for required in [
            "image_name: cang",
            "flake_attr: container-ci-sccache",
            "local_image: localhost/cang:latest",
            "init_binary: /bin/cang-guest-init",
            "uses: actions/cache@v6",
            r#"docker load --input "$(cat "${{ matrix.image_name }}-container-path.txt")""#,
            r#"docker run --rm --entrypoint "${{ matrix.init_binary }}" "${{ matrix.local_image }}" --help > /dev/null"#,
            "nix shell --inputs-from . nixpkgs#skopeo -c skopeo",
            "skopeo copy \\",
            "for attempt in 1 2 3; do",
            "--retry-times 5",
            "--dest-compress-format zstd",
            "--dest-compress-level 12",
            "--dest-force-compress-format",
            r#"--dest-creds "${GHCR_USER}:${GHCR_TOKEN}""#,
            r#""docker-archive:${archive}" "docker://${GHCR_IMAGE}:${GHCR_TAG1}""#,
            r#""docker://${GHCR_IMAGE}:${GHCR_TAG1}" "docker://${GHCR_IMAGE}:${GHCR_TAG2}""#,
        ] {
            assert!(workflow.contains(required), "missing {required}");
        }

        // Docker publishes the archive's uncompressed layer tars as they are, so
        // a push through it leaves every pull fetching all 8.4 GB of layers.
        for forbidden in ["docker push", "docker tag ", "docker/login-action"] {
            assert!(
                !workflow.contains(forbidden),
                "the published image must be pushed with zstd layers by skopeo, found {forbidden}"
            );
        }
    }

    for required in [
        r#"if [ "${GITHUB_REF_TYPE}" = "tag" ]; then"#,
        "tag1=${GITHUB_REF_NAME}",
        "tag1=latest",
        "tag2=sha-${short_sha}",
    ] {
        assert!(PUBLISH_IMAGE_YML.contains(required), "missing {required}");
    }

    for required in ["tag1=dev", "tag2=sha-${short_sha}"] {
        assert!(
            PUBLISH_DEV_IMAGE_YML.contains(required),
            "missing {required}"
        );
    }
}

/// One release publishes two neutral ELFs from one build: the host `cang` binary
/// and the workspace reverse share's host half `relay-pump`. A downstream flake
/// that consumes `.#cang-prebuilt` must not have to compile the pump out of the
/// workspace tree, so it is published next to `cang` on the same releases.
#[test]
fn publish_release_publishes_the_neutral_cang_and_relay_pump_assets() {
    // One payload contract for both assets: raw ELF in, neutral interpreter and
    // RPATH, no concrete store reference, smoke-tested before upload.
    for required in [
        "uses: actions/cache@v6",
        "path: /tmp/cang-ci-sccache-release",
        "nix build --option extra-sandbox-paths \"${sccache_sandbox_path}\" .#cang-ci-sccache -o result-cang",
        "cang_asset_name=\"cang-${arch}-unknown-linux-gnu\"",
        "relay_pump_asset_name=\"cang-relay-pump-${arch}-unknown-linux-gnu\"",
        "cang_asset_name=\"cang-${release_version}-${arch}-unknown-linux-gnu\"",
        "relay_pump_asset_name=\"cang-relay-pump-${release_version}-${arch}-unknown-linux-gnu\"",
        "publish_neutral_elf() {",
        "refusing to publish wrapper script as ${asset_name}",
        "refusing to publish non-ELF asset ${asset_name}",
        "patchelf --set-interpreter",
        "grep -aEq '/nix/store/[0-9a-df-np-sv-z]{32}-'",
        "publish_neutral_elf \"result-cang/bin/cang\" \"${cang_asset_name}\" \"--help\"",
        "publish_neutral_elf \"result-cang/libexec/cang-helpers/relay-pump\" \"${relay_pump_asset_name}\" \"--version\"",
        "CANG_ASSET_PATH",
        "CANG_CHECKSUM_PATH",
        "RELAY_PUMP_ASSET_PATH",
        "RELAY_PUMP_CHECKSUM_PATH",
        "neutral dynamically linked cang ELF packaging input",
    ] {
        assert!(PUBLISH_RELEASE_YML.contains(required), "missing {required}");
    }

    // Both assets reach every release kind and the attestation, not just alpha.
    assert_eq!(
        PUBLISH_RELEASE_YML
            .matches("\"${RELAY_PUMP_ASSET_PATH}\"")
            .count(),
        3,
        "the relay pump asset should be uploaded to alpha, the versioned and the sha release"
    );
    assert_eq!(
        PUBLISH_RELEASE_YML
            .matches("${{ steps.prep.outputs.relay_pump_asset_path }}")
            .count(),
        2,
        "the relay pump asset has to be an attestation subject and the upload env value"
    );
}

#[test]
fn test_workflow_runs_the_documented_gates() {
    for required in [
        "cargo test \\",
        "--package cang-repository-tests",
        "cargo fmt --check",
        "cargo clippy --all-targets --all-features -- -D warnings",
        "cargo deny check",
        "nix flake check -L",
    ] {
        assert!(TEST_YML.contains(required), "missing {required}");
    }
}

#[test]
fn publish_release_prunes_only_dev_releases() {
    for required in [
        r#"map(select(.tag_name | startswith("sha-")))"#,
        "refusing to prune non-dev release",
        r#"case "${tag}" in"#,
    ] {
        assert!(PUBLISH_RELEASE_YML.contains(required), "missing {required}");
    }
    assert_eq!(
        PUBLISH_RELEASE_YML.matches("gh release delete").count(),
        1,
        "the prune step should delete through one guarded call site"
    );
}

#[test]
fn pinned_fork_releases_use_permanent_version_tags() {
    // libkrunRelease left with the prebuilt C-ABI libkrun pipeline (ADR 0008);
    // libkrunfw is the fork pin a cang release still depends on.
    let attr_name = "libkrunfwRelease";
    // The x86_64 assets come from the newest-kernel line and the other
    // architectures from the LTS line, so a system may carry its own tag.
    for (_line_number, tag) in pinned_release_tags(attr_name) {
        assert!(
            is_versioned_fork_release_tag(&tag),
            "{attr_name} pins rolling {tag}; pin a permanent \
             v<version>-cang.<n> / v<version>-cang-lts.<n> release so a tagged \
             cang release cannot reference a pruned artifact"
        );
    }
    let tag = pinned_release_tag(attr_name);
    assert!(
        is_versioned_fork_release_tag(&tag),
        "{attr_name} pins rolling {tag}; pin a permanent v<version>-cang.<n> \
         release so a tagged cang release cannot reference a pruned artifact"
    );
}

#[test]
fn versioned_fork_release_tag_shape_is_enforced() {
    for accepted in [
        "v1.19.5-cang.1",
        "v5.6.2-cang.42",
        "v10.0.0-cang.7",
        "v5.6.2-cang-lts.1",
        "v10.0.0-cang-lts.7",
    ] {
        assert!(
            is_versioned_fork_release_tag(accepted),
            "should accept {accepted}"
        );
    }
    for rejected in [
        "cang-8390691dec6e",
        "cang-lts-8390691dec6e",
        "v1.19.5",
        "1.19.5-cang.1",
        "v1.19-cang.1",
        "v1.19.5.1-cang.1",
        "v1.19.5-cang",
        "v1.19.5-cang.x",
        "v1.19.5-cang-lts",
        "v1.19.5-canglts.1",
        "v1.19.5-cang-lts.x",
    ] {
        assert!(
            !is_versioned_fork_release_tag(rejected),
            "should reject {rejected}"
        );
    }
}

#[test]
fn cang_version_tag_shape_is_enforced() {
    for accepted in ["v0.7.1", "v1.0.0", "v10.20.30"] {
        assert!(is_cang_version_tag(accepted), "should accept {accepted}");
    }
    for rejected in ["sha-3300a11ece86", "0.7.1", "v0.7", "v0.7.1.2", "v0.7.x"] {
        assert!(!is_cang_version_tag(rejected), "should reject {rejected}");
    }
}

#[test]
fn publish_release_gates_tagged_releases_on_permanent_fork_pins() {
    for required in [
        "Require a versioned libkrunfw pin",
        "refusing to publish a tagged cang release with a rolling fork pin",
        "libkrunfwRelease",
        // The gate's shell glob must accept the same permanent shapes as
        // `is_versioned_fork_release_tag`, including the LTS line the pin
        // currently installs; accepting only `-cang.<n>` fails every tag.
        "v[0-9]*-cang-lts.*",
    ] {
        assert!(PUBLISH_RELEASE_YML.contains(required), "missing {required}");
    }
    // cang links libkrun's Rust API, so the pinned prebuilt C-ABI library is no
    // longer something a cang release depends on.
    assert!(
        !PUBLISH_RELEASE_YML.contains("libkrunRelease"),
        "the release pin gate should no longer mention the retired prebuilt libkrun pin"
    );
}

/// The prebuilt C-ABI libkrun pipeline existed to give the dlopen binding
/// something to load. cang now compiles libkrun's Rust API out of
/// `deps/libkrun`, so the packager, its pin and its updater have no consumer,
/// and the image must not carry a `libkrun.so` that nothing links.
#[test]
fn prebuilt_libkrun_pipeline_stays_retired() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for removed in ["nix/pkgs/libkrun.nix", "scripts/update-libkrun.sh"] {
        assert!(
            !repo_root.join(removed).exists(),
            "{removed} should stay deleted: cang links libkrun's Rust API from deps/libkrun, so the prebuilt C-ABI library has no consumer"
        );
    }
    // `packages.libkrunfw` and `libkrun-loadable`-style neighbours make a bare
    // `libkrun` needle useless: assert the whole retired form instead.
    for (source, absent) in [
        (PINS_NIX, "libkrunRelease = {"),
        (FLAKE_NIX, "libkrun-loadable"),
        (FLAKE_NIX, "packages.libkrun;"),
        (FLAKE_NIX, "nix/pkgs/libkrun.nix"),
    ] {
        assert!(
            !source.contains(absent),
            "the retired prebuilt libkrun pipeline should not reappear: found {absent}"
        );
    }
    assert!(
        !LAYERS.contains("\n    libkrun\n") && LAYERS.contains("\n    libkrunfw\n"),
        "the image tooling layer should carry libkrunfw (the firmware), not libkrun.so"
    );
}

#[test]
fn publish_release_notes_escape_markdown_backticks_for_shell_heredoc() {
    let bodies = all_heredoc_bodies(PUBLISH_RELEASE_YML);
    assert_eq!(
        bodies.len(),
        2,
        "expected tag and branch release notes heredocs"
    );
    let combined: String = bodies.join("\n");

    assert_no_unescaped_backticks(&combined);
    for required in [
        r"\`${{ steps.prep.outputs.cang_asset_name }}\`",
        r"\`${{ steps.prep.outputs.relay_pump_asset_name }}\`",
        r"\`nix build .#cang\`",
        r"\`nix build .#cang-prebuilt\`",
        r"\`ghcr.io/<repo-owner>/cang\`",
        r"\`alpha\`",
        r"\`${{ steps.prep.outputs.sha_tag }}\`",
    ] {
        assert!(combined.contains(required), "missing {required}");
    }
}

#[test]
fn cang_package_exposes_stable_raw_elf_payload_for_release_workflow() {
    for required in [
        "enableCiSccache ? false,",
        "ciSccacheNativeBuildInputs = pkgs.lib.optionals enableCiSccache [ pkgs.sccache ];",
        r#"RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";"#,
        // The shared cache directory is the CI runner's bind mount, so it is
        // chosen at build time: a plain `nix build` (and `nix flake check`)
        // cannot create it in the sandbox, and sccache fails the build when
        // cc-rs routes the C compiler through it.
        r#"ciSccachePreBuild = pkgs.lib.optionalString enableCiSccache"#,
        r#"export SCCACHE_DIR=/nix/var/cache/sccache"#,
        r#"export SCCACHE_DIR="$TMPDIR/sccache""#,
        "ciSccacheAttrs = pkgs.lib.optionalAttrs enableCiSccache {",
        r#"SCCACHE_IGNORE_SERVER_IO_ERROR = "1";"#,
        r#"mkdir -p "$out/libexec/cang-helpers" "$out/lib/cang""#,
        r#"ln -s ${pkgs.buildah}/bin/buildah "$out/libexec/cang-helpers/buildah""#,
        r#"ln -s ${pkgs.btrfs-progs}/bin/btrfs "$out/libexec/cang-helpers/btrfs""#,
        r#"ln -s ${pkgs.btrfs-progs}/bin/mkfs.btrfs "$out/libexec/cang-helpers/mkfs.btrfs""#,
        r#"ln -s ${pkgs.util-linux}/bin/blkid "$out/libexec/cang-helpers/blkid""#,
        r#"ln -s ${pkgs.passt}/bin/pasta "$out/libexec/cang-helpers/pasta""#,
        r#"ln -s ${pkgs.passt}/bin/passt "$out/libexec/cang-helpers/passt""#,
        "${pkgs.lib.getLib libkrunfw}/lib/libkrunfw.so*",
    ] {
        assert!(CANG_RUST_NIX.contains(required), "missing {required}");
    }

    for required in [
        // cang compiles libkrun's Rust API from the fork source grafted into
        // `deps/`, so the packager has to carry libkrun's build inputs and the
        // musl guest init blob.
        "pkgs.rustPlatform.bindgenHook",
        "pkgs.pkg-config",
        // rustfmt (ffier's client generator shells out to it) is the pinned
        // toolchain's, not nixpkgs': formatting is version-dependent.
        "rustToolchain.toolchain",
        "pkgs.virglrenderer",
        "pkgs.libgbm",
        "KRUN_INIT_BINARY_PATH",
        // Vendoring stays on nixpkgs' rustPlatform so a toolchain bump does not
        // re-hash the vendor set.
        "pkgs.rustPlatform.fetchCargoVendor",
    ] {
        assert!(CANG_RUST_NIX.contains(required), "missing {required}");
    }

    for removed in [
        r#"install -Dm755 "$out/bin/cang" "$out/libexec/cang""#,
        // The release workflow publishes $out/bin/cang as the neutral asset and
        // refuses a wrapper script, so the package must stay wrapper-free.
        r#"wrapProgram "$out/bin/cang""#,
        "pkgs.makeWrapper",
        // libkrun is linked into the binary; the shared object symlinks and the
        // pre-libkrun vendoring must not come back.
        r#"${pkgs.lib.getLib libkrun}/lib/libkrun.so*"#,
        r#"${pkgs.lib.getLib libkrun}/lib/libkrun_init.so*"#,
        "cargoLock = {",
    ] {
        assert!(!CANG_RUST_NIX.contains(removed), "still contains {removed}");
    }

    let musl_build_flags = nix_list_body(CANG_RUST_NIX, "cargoBuildFlags");
    assert!(musl_build_flags.contains("cang-guest-init"));
    let musl_test_flags = nix_list_body(CANG_RUST_NIX, "cargoTestFlags");
    assert!(musl_test_flags.contains("cang-guest-init"));
}

#[test]
fn seccomp_policy_package_fetches_pinned_raw_container_libs_file() {
    for required in [
        "containerLibPolicySeccompJson = {",
        "owner = \"containers\";",
        "repo = \"container-libs\";",
        "path = \"common/pkg/seccomp/seccomp.json\";",
        "hash = \"sha256-m3VSAlFq7ktF2dQRq4AMIP5PevlxZqk7fwfVsWwaTs0=\";",
    ] {
        assert!(PINS_NIX.contains(required), "missing {required}");
    }

    for required in [
        "pkgs.fetchurl",
        "raw.githubusercontent.com/${pin.owner}/${pin.repo}/${pin.rev}/${pin.path}",
        "$out/share/containers/seccomp.json",
    ] {
        assert!(SECCOMP_JSON_NIX.contains(required), "missing {required}");
    }
}

#[test]
fn image_writes_global_seccomp_profile_config() {
    for required in [
        "./etc/containers",
        "cat > ./etc/containers/containers.conf <<'EOF_CONTAINERS_CONF'",
        "[containers]",
        "seccomp_profile = \"${containerLibPolicySeccompJson}/share/containers/seccomp.json\"",
        "chmod 0644 ./etc/containers/containers.conf",
    ] {
        assert!(CONTAINER_NIX.contains(required), "missing {required}");
    }
}

#[test]
fn image_includes_seccomp_policy_data_without_adding_it_to_path() {
    let image_contents = LAYERS
        .split("imageContents =\n")
        .nth(1)
        .and_then(|tail| tail.split("];").next())
        .expect("imageContents should exist");
    assert!(image_contents.contains("containerLibPolicySeccompJson"));

    let image_path_start = LAYERS.find("imagePath =").expect("imagePath should exist");
    let image_path_end = LAYERS[image_path_start..]
        .find("cangImageMaxLayers")
        .map(|offset| image_path_start + offset)
        .expect("imagePath section should end before maxLayers");
    assert!(!LAYERS[image_path_start..image_path_end].contains("containerLibPolicySeccompJson"));
}

#[test]
fn image_layers_keep_version_coupled_wrappers_out_of_the_bottom_layer() {
    // The compat wrappers name `${cangMuslPackage}`, so a cang version bump
    // changes their store path. Splitting them into their own layer is what
    // keeps a bump from rewriting the multi-GiB bottom layer they used to
    // share with the toolchains.
    let compat = LAYERS
        .split("compatLayerPaths =")
        .nth(1)
        .and_then(|tail| tail.split("];").next())
        .expect("compatLayerPaths should exist");
    for required in [
        "nixCommandCompat",
        "podmanCommandCompat",
        "dockerCommandCompat",
        "dockerComposeCommandCompat",
        "cangAsDevCommandCompat",
    ] {
        assert!(
            compat.contains(required),
            "compatLayerPaths should carry {required}"
        );
    }

    let pipeline = &LAYERS[LAYERS
        .find("cangImageLayeringPipeline =")
        .expect("cangImageLayeringPipeline should exist")..];
    assert!(
        pipeline.contains("compatLayerPaths"),
        "the layering pipeline should split compatLayerPaths into its own layer"
    );

    // `limit_layers` keeps (budget - 1) groups and merges every group after
    // them into the bottom layer, so a budget below the group count silently
    // collapses the per-group split. Each `split_paths` stage contributes at
    // most a main and a common group, plus the trailing "rest": a budget above
    // twice the stage count cannot merge anything.
    let stage_count = LAYERS.matches("\"split_paths\"").count();
    let max_layers = LAYERS
        .split("cangImageMaxLayers = ")
        .nth(1)
        .and_then(|tail| tail.split(';').next())
        .expect("cangImageMaxLayers should exist");
    let max_layers: usize = max_layers
        .trim()
        .parse()
        .expect("cangImageMaxLayers should be a number");
    assert!(
        max_layers > 2 * stage_count,
        "cangImageMaxLayers ({max_layers}) must exceed twice the {stage_count} \
         layering pipeline stages, or limit_layers merges the toolchain layers \
         back into the image's bottom layer"
    );
}

#[test]
fn image_config_defines_cang_entrypoint() {
    for required in [
        r#""${cangMuslPackage}/bin/cang-guest-init""#,
        r#""enter""#,
        r#"Entrypoint = ["#,
        r#"name = "localhost/cang";"#,
    ] {
        assert!(
            IMAGE_CONFIG_NIX.contains(required) || CONTAINER_NIX.contains(required),
            "missing {required}"
        );
    }
    assert!(!IMAGE_CONFIG_NIX.contains("variants = {"));
    assert!(CONTAINER_NIX.contains("builtins.toJSON imageConfig"));
}

#[test]
fn image_env_exposes_guest_init_runtime_payloads() {
    for required in [
        r#"SHELL=${pkgs.fish}/bin/fish"#,
        r#"CANG_FISH_CONFIG_SOURCE=${configPayloads.fishConfig}/share/cang/fish/conf.d/cang-starship.fish"#,
        r#"CANG_STARSHIP_CONFIG_SOURCE=${configPayloads.starshipConfig}/share/cang/starship.toml"#,
        r#"CANG_REAL_PODMAN=${layers.realPodmanBin}"#,
    ] {
        assert!(IMAGE_CONFIG_NIX.contains(required), "missing {required}");
    }
}

#[test]
fn image_exports_real_podman_path_for_guest_init_service_start() {
    assert!(LAYERS.contains(r#"realPodmanBin = "${pkgs.podman}/bin/podman";"#));
    assert!(LAYERS.contains("realPodmanBin"));
    assert!(IMAGE_CONFIG_NIX.contains(r#"CANG_REAL_PODMAN=${layers.realPodmanBin}"#));
}

#[test]
fn cang_prebuilt_package_pins_and_patches_neutral_elf() {
    let cang_pin = nix_top_level_attr_body(PINS_NIX, "cangPrebuiltRelease");

    for required in [
        "owner = \"zeroqn\";",
        "repo = \"cang\";",
        "systems = {",
        "x86_64-linux = {",
        "hash = \"sha256-",
    ] {
        assert!(cang_pin.contains(required), "missing {required}");
    }

    // A rolling sha-<revision> prerelease carries the unversioned neutral asset
    // name, a permanent v<version> release the versioned one; the tag and the
    // asset name have to agree or pkgs.fetchurl cannot resolve the pin.
    let tag = pinned_release_tag("cangPrebuiltRelease");
    assert!(
        tag.starts_with("sha-") || is_cang_version_tag(&tag),
        "cangPrebuiltRelease pins {tag}; pin a rolling sha-<revision> prerelease \
         or a permanent v<version> release"
    );
    let expected_asset = if tag.starts_with("sha-") {
        "cang-x86_64-unknown-linux-gnu".to_owned()
    } else {
        format!("cang-{tag}-x86_64-unknown-linux-gnu")
    };
    assert!(
        cang_pin.contains(&format!("asset = \"{expected_asset}\";")),
        "cangPrebuiltRelease tag {tag} should pin the {expected_asset} asset"
    );
    assert!(
        !cang_pin.contains("systems = { };"),
        "cang prebuilt pin should not remain in bootstrap-empty state"
    );

    for required in [
        "libkrunfw ? null,",
        "cangPrebuiltRelease = pins.cangPrebuiltRelease;",
        "throw ''",
        "cang-<arch>-unknown-linux-gnu",
        "pkgs.autoPatchelfHook",
        "pkgs.stdenv.cc.cc.lib",
        "pkgs.stdenv.cc.libc",
        "pkgs.buildah",
        "pkgs.btrfs-progs",
        "pkgs.fuse-overlayfs",
        "pkgs.util-linux",
        "pkgs.lib.getLib libkrunfw",
        // Since cang links libkrun's Rust API the released asset has a
        // libvirglrenderer DT_NEEDED and a stripped rpath, so the packager has to
        // resolve it with autoPatchelfHook from its own inputs.
        "pkgs.virglrenderer",
        r#"magic="$(dd if="$src" bs=4 count=1"#,
        r#""7f454c46""#,
        r#"readelf -h "$src" >/dev/null"#,
        r#"install -Dm755 "$src" "$out/bin/cang""#,
        r#"mkdir -p "$out/libexec/cang-helpers" "$out/lib/cang""#,
        r#"ln -s ${pkgs.buildah}/bin/buildah "$out/libexec/cang-helpers/buildah""#,
        r#"ln -s ${pkgs.util-linux}/bin/blkid "$out/libexec/cang-helpers/blkid""#,
        "Do not pin wrapper-script release assets",
        "after a neutral sha-* release is published",
        r#"mainProgram = "cang";"#,
        "sourceProvenance = [ pkgs.lib.sourceTypes.binaryNativeCode ];",
    ] {
        assert!(CANG_PREBUILT_NIX.contains(required), "missing {required}");
    }

    for removed in [
        r#"install -Dm755 "$src" "$out/libexec/cang""#,
        r#"makeWrapper "$out/libexec/cang" "$out/bin/cang""#,
        "runtimeWrapperArgs",
        r#""LD_LIBRARY_PATH""#,
    ] {
        assert!(
            !CANG_PREBUILT_NIX.contains(removed),
            "still contains {removed}"
        );
    }
}

/// The workspace relay's host half (`relay-pump`) is a cang binary that the single
/// `cang` ELF cannot carry, so the release publishes it as its own neutral asset
/// and `.#cang-prebuilt` fetches it from the same pin. A downstream flake
/// consuming `.#cang-prebuilt` must not compile it - and the rest of the workspace
/// - from this tree.
#[test]
fn cang_prebuilt_fetches_the_published_relay_pump_asset() {
    for required in [
        "relayPumpAsset = assetInfo.relayPumpAsset or null;",
        "relayPumpHash = assetInfo.relayPumpHash or null;",
        "carries no relay-pump asset for ${prebuiltSystem}",
        "pname = \"cang-relay-pump\";",
        "relayPumpReleaseUrl = ",
        r#"install -Dm755 "$src" "$out/bin/relay-pump""#,
        r#"ln -s ${relayPump}/bin/relay-pump "$out/libexec/cang-helpers/relay-pump""#,
        r#"mainProgram = "relay-pump";"#,
        "sourceProvenance = [ pkgs.lib.sourceTypes.binaryNativeCode ];",
    ] {
        assert!(CANG_PREBUILT_NIX.contains(required), "missing {required}");
    }

    // The pin names both assets of one release, so the pump it fetches was built
    // from the same source as the `cang` ELF it accompanies.
    for required in [
        r#"relayPumpAsset = "cang-relay-pump-"#,
        r#"relayPumpHash = "sha256-"#,
    ] {
        assert!(
            PINS_NIX.contains(required),
            "nix/pins.nix missing {required}"
        );
    }

    // Nothing hands a source build of the pump to the package any more: the
    // prebuilt path would be pointless if the flake still compiled it.
    for (label, source, absent) in [
        (
            "nix/pkgs/cang-prebuilt.nix",
            CANG_PREBUILT_NIX,
            "  relayPump,",
        ),
        ("nix/pkgs/cang-rust.nix", CANG_RUST_NIX, "relayPumpPackage"),
        (
            "flake.nix",
            FLAKE_NIX,
            "relayPump = rustPackages.relayPumpPackage;",
        ),
    ] {
        assert!(
            !source.contains(absent),
            "{label} should not carry a source-built relay pump: found {absent}"
        );
    }

    for (label, source) in [
        ("README.md", README_ROOT),
        ("docs/maintenance.md", MAINTENANCE_MD),
        ("docs/build.md", BUILD_MD),
    ] {
        assert!(
            source.contains("cang-relay-pump-"),
            "{label} should document the relay pump release asset"
        );
    }
}

#[test]
fn cang_prebuilt_adr_records_neutral_asset_decision() {
    for required in [
        "# Neutral cang prebuilt release assets",
        "Status: accepted",
        "cang-<arch>-unknown-linux-gnu",
        "cang-relay-pump-<arch>-unknown-linux-gnu",
        "fetches both from one pin",
        "not standalone portable executables",
        "autoPatchelfHook",
        "concrete
  `/nix/store/<hash>-...` references",
        "Use `unsafeDiscardReferences`: rejected",
    ] {
        assert!(
            ADR_0005_NEUTRAL_CANG_PREBUILT_ASSETS_MD.contains(required),
            "missing {required}"
        );
    }
}

/// cang used to `dlopen` a pinned prebuilt libkrun; it now compiles libkrun's
/// Rust API out of the submodule. The rationale and the parts of the old design
/// that must not come back are recorded in ADR 0008, and GLOSSARY.md's vocabulary
/// has to keep saying so.
#[test]
fn cang_links_libkrun_adr_records_the_binding_decision() {
    for required in [
        "# cang links libkrun's Rust API instead of loading a shared library",
        "Status: accepted",
        "cang-libkrun",
        "deps/libkrun",
        "krun-init-blob",
        "secure-execution mode",
        "Retire the prebuilt C-ABI libkrun pipeline",
        "libvirglrenderer.so.1",
    ] {
        assert!(
            ADR_0008_CANG_LINKS_LIBKRUN_RUST_API_MD.contains(required),
            "missing {required}"
        );
    }
    // The amending note keeps ADR 0005 from contradicting 0008.
    assert!(
        ADR_0005_NEUTRAL_CANG_PREBUILT_ASSETS_MD.contains("0008-cang-links-libkrun-rust-api.md"),
        "ADR 0005 should point at the amendment"
    );
    for required in [
        "links libkrun's Rust API into itself and opens only the firmware",
        "including the `libvirglrenderer` the linked libkrun needs",
    ] {
        assert!(
            GLOSSARY_MD.contains(required),
            "GLOSSARY.md missing {required}"
        );
    }
}

#[test]
fn cang_release_workflow_is_documented() {
    for required in [
        // The prebuilt updater only re-pins a published asset, so the procedure
        // that computes the SRI before the release exists has to stay written
        // down next to it.
        "follow the [cang release scheme](#cang-release-scheme)",
        "### cang release scheme",
        "cang-v<version>-<arch>-unknown-linux-gnu",
        "`rolling-alpha-release` concurrency group",
        "nix build .#cang-ci-sccache",
        "--set-interpreter /lib64/ld-linux-x86-64.so.2",
        r#"sha256sum "/tmp/cang-v<version>-x86_64-unknown-linux-gnu""#,
        "Tag **the pin commit**",
        "leaves the pinned hash",
        r#"git push origin main "v<version>""#,
        "nix build .#cang-prebuilt",
    ] {
        assert!(MAINTENANCE_MD.contains(required), "missing {required}");
    }
}

#[test]
fn image_layers_include_guest_init_config_payloads() {
    assert!(LAYERS.contains("fishConfig"));
    assert!(LAYERS.contains("starshipConfig"));
    assert!(LAYERS.contains("cangMuslPackage"));
}

/// The guest's `/etc/nix/nix.conf` trusts the fenix cache the flake's own
/// `nixConfig` adds, so a guest `nix build` of a fenix-derived derivation (the
/// Rust toolchain above all) substitutes instead of building. A `substituters`
/// line replaces the default set, so `cache.nixos.org` is restated beside it,
/// and the signing key is fenix's own - the cache's value from
/// `https://fenix.cachix.org/api/v1/cache/fenix`.
#[test]
fn guest_nix_conf_trusts_the_fenix_cache() {
    let fenix_key = "fenix.cachix.org-1:ecJhr+RdYEdcVgUkjruiYhjbBloIEGov7bos90cZi0Q=";
    let nix_community_key =
        "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs=";
    for required in [
        "substituters = https://cache.nixos.org https://fenix.cachix.org https://nix-community.cachix.org",
        "trusted-substituters = https://fenix.cachix.org https://nix-community.cachix.org",
        "trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY= fenix.cachix.org-1:ecJhr+RdYEdcVgUkjruiYhjbBloIEGov7bos90cZi0Q= nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs=",
    ] {
        assert!(NIX_CONFIG_NIX.contains(required), "missing {required}");
    }
    // One payload reaches the file the guest's `nix-daemon` reads as root and
    // one reaches the image environment; the two are not interchangeable.
    assert!(CONTAINER_NIX.contains("cat > ./etc/nix/nix.conf <<'EOF_NIX_CONF'"));
    assert!(CONTAINER_NIX.contains("${nixConfig.file}"));
    assert!(IMAGE_CONFIG_NIX.contains(r#""NIX_CONFIG=${nixConfig.env}""#));
    assert!(
        NIX_CONFIG_NIX.contains(r#"env = "experimental-features = nix-command flakes";"#),
        "NIX_CONFIG must stay the single experimental-features line"
    );
    for key in [fenix_key, nix_community_key] {
        assert!(
            FLAKE_NIX.contains(key),
            "both guest cache keys have to be the keys the flake's nixConfig trusts"
        );
    }
}

#[test]
fn cang_wrappers_use_cang_internal_wait_contracts() {
    for required in [
        "cangNixCommandCompat = pkgs.writeShellScriptBin \"nix\"",
        "CANG_NIX_OVERLAY",
        "cang-guest-init internal nix wait",
        "cangPodmanCommandCompat = pkgs.writeShellScriptBin \"podman\"",
        "CANG_CONTAINERS_STORAGE",
        "cang-guest-init internal podman wait",
        "cangDockerCommandCompat = pkgs.writeShellScriptBin \"docker\"",
        "cang-guest-init internal podman service-wait",
        "cangDockerComposeCommandCompat = pkgs.writeShellScriptBin \"docker-compose\"",
        "cang_nix_ready_marker",
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn cang_image_includes_root_only_as_dev_helper() {
    for required in [
        r#"cangAsDevCommandCompat = pkgs.writeShellScriptBin "cang-as-dev""#,
        "cang-guest-init as-dev",
        "cangOnlyCommandCompat = [ cangAsDevCommandCompat ]",
        "++ imagePathPackages",
        "++ cangOnlyCommandCompat",
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn image_materializes_mimalloc_default_and_hardened_allocator_metadata() {
    for required in [
        r#"mimallocLib = "${mimalloc}/lib/libmimalloc.so""#,
        r#"hardenedMallocLib = "${grapheneHardenedMalloc}/lib/libhardened_malloc.so""#,
        r#"printf '%s\n' '${layers.mimallocLib}' > ./etc/ld-nix.so.preload"#,
        "cat > ./etc/nix-allocator-libs <<EOF_NIX_ALLOCATOR_LIBS",
        "mimalloc=${layers.mimallocLib}",
        "hardened=${layers.hardenedMallocLib}",
        "chmod 0644 ./etc/ld-nix.so.preload",
        "chmod 0644 ./etc/nix-allocator-libs",
        r#"CANG_MIMALLOC_LIB=${layers.mimallocLib}"#,
        r#"CANG_GRAPHENE_HARDENED_MALLOC_LIB=${layers.hardenedMallocLib}"#,
    ] {
        assert!(
            LAYERS.contains(required)
                || CONTAINER_NIX.contains(required)
                || IMAGE_CONFIG_NIX.contains(required),
            "missing {required}"
        );
    }
    assert!(!CONTAINER_NIX.contains("LD_PRELOAD=${layers.hardenedMallocLib}"));
    assert!(!CONTAINER_NIX.contains("LD_PRELOAD=${layers.mimallocLib}"));
}

#[test]
fn image_preloads_a_mimalloc_that_survives_early_initialisation() {
    // The preloaded allocator is called before its own initialisation (ld.so runs
    // a preload's constructor after the binary's dependency initialisers) and
    // mimalloc 3.3.2 does not survive that under the glibc the unstable input
    // brings: while the image carried 3.3.2 the image's `zg` died with a SIGSEGV
    // before `main`, where 3.5.3 and later do not. The recipe lives in
    // nix/lib/mimalloc-cang.nix - one file, because the launcher preloads the same
    // object into its venus render server - and prefers zeroqn/headless's pinned
    // prebuilt asset, falling back to a source build under the same version guard
    // once the inputs catch up. See docs/diagnostics.md.
    const MIMALLOC_CANG_NIX: &str = include_str!("../../../nix/lib/mimalloc-cang.nix");
    const RENDER_SERVER_ENV_NIX: &str = include_str!("../../../nix/lib/render-server-env.nix");
    for required in [
        "mimallocLib = \"${mimalloc}/lib/libmimalloc.so\";",
        // The image takes the resolved package as an argument, so both
        // consumers read the one recipe.
        "  mimalloc,\n",
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
    assert!(
        FLAKE_NIX.contains("import ./nix/lib/mimalloc-cang.nix"),
        "the flake must resolve the allocator package through nix/lib/mimalloc-cang.nix"
    );
    assert!(
        RENDER_SERVER_ENV_NIX.contains("CANG_MIMALLOC_LIB = \"${mimalloc}/lib/libmimalloc.so\";"),
        "the render-server preload must be the same mimalloc package as the image's"
    );
    for required in [
        "pins.mimallocPrebuiltRelease",
        "versionAtLeast base.version \"3.5.3\"",
        r#"repo = "mimalloc";"#,
        r#"tag = "v3.5.3";"#,
        r#"hash = "sha256-GmLMWdUR2/VXJY7A8dZtwoV9FJIx0sxj8KWI4kG8IrU=";"#,
    ] {
        assert!(MIMALLOC_CANG_NIX.contains(required), "missing {required}");
    }
    // The pin itself: the headless asset the image and the render-server preload
    // both take.
    for required in [
        "mimallocPrebuiltRelease",
        r#"repo = "headless";"#,
        r#"asset = "mimalloc-3.7.1-x86_64-linux.tar.gz";"#,
    ] {
        assert!(PINS_NIX.contains(required), "missing {required}");
    }
}

#[test]
fn image_nix_db_roots_include_libclang_config_reference() {
    for required in [
        r#"LIBCLANG_PATH=${pkgs.libclang.lib}/lib"#,
        "pkgs.libclang.lib",
        "cToolchainImagePackages = cToolchainPathPackages ++ [",
    ] {
        assert!(
            LAYERS.contains(required) || IMAGE_CONFIG_NIX.contains(required),
            "missing {required}"
        );
    }
}

#[test]
fn image_retains_graphene_hardened_malloc_for_hardened_mode() {
    for required in [
        "grapheneHardenedMalloc = pkgs.graphene-hardened-malloc.overrideAttrs",
        r#"version = "14";"#,
        r#"tag = "14";"#,
        r#"hash = "sha256-QUGDJyTnD5MuBUMlc4PZOZSAfevVUB6QbncVyXIAgb8=";"#,
        r#"hardenedMallocLib = "${grapheneHardenedMalloc}/lib/libhardened_malloc.so""#,
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn image_includes_real_tmux_and_keeps_rmux() {
    for required in [
        "rmuxPrebuilt = import ./nix/pkgs/rmux-prebuilt.nix",
        "rmux-prebuilt = rmuxPrebuilt;",
        "rmuxPrebuilt",
        "pkgs.tmux",
        "test -x ${pkgs.tmux}/bin/tmux",
        "rmuxPrebuiltRelease = {",
        r#"owner = "Helvesec";"#,
        r#"repo = "rmux";"#,
        "./etc/rmux.conf",
        "set -g mouse off",
        r##"bind T if-shell -F '#{mouse}' 'set -g mouse off ; display-message "mouse OFF: native terminal selection enabled"' 'set -g mouse on ; display-message "mouse ON: pane mouse mode enabled"'"##,
        "set -g history-limit 100000",
        "set -g renumber-windows on",
        "set -g base-index 1",
        "setw -g pane-base-index 1",
        "setw -g mode-keys vi",
        "set -g status-keys vi",
        r##"bind | split-window -h -c "#{pane_current_path}""##,
        r##"bind - split-window -v -c "#{pane_current_path}""##,
        r##"bind c new-window -c "#{pane_current_path}""##,
        "./etc/tmux.conf",
        "bind-key | split-window -h",
        "bind-key - split-window -v",
        "bind-key h select-pane -L",
        "bind-key l select-pane -R",
        "bind-key j select-pane -D",
        "bind-key k select-pane -U",
    ] {
        assert!(
            FLAKE_NIX.contains(required)
                || LAYERS.contains(required)
                || CONTAINER_NIX.contains(required)
                || IMAGE_CHECKS_NIX.contains(required)
                || PINS_NIX.contains(required),
            "missing {required}"
        );
    }
    assert!(!LAYERS.contains("rmuxTmuxCommandCompat"));
    assert!(!LAYERS.contains("rmux-tmux-command-compat"));
}

#[test]
fn image_includes_hardening_run_for_foreign_binary_allocator_opt_in() {
    for required in [
        r#"pkgs.writeShellScriptBin "hardening-run""#,
        "allocator_lib=${hardenedMallocLib}",
        r#"export LD_PRELOAD="$allocator_lib""#,
        r#"export LD_PRELOAD="$allocator_lib:$LD_PRELOAD""#,
        r#"exec "$@""#,
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn rust_tool_wrappers_mask_nix_loader_preload_only_when_it_is_not_mimalloc() {
    // The mask is what keeps the Rust tools off `hardened_malloc`; the image's
    // default preload is mimalloc, which rustc was measured working under, and
    // the mask costs a bubblewrap namespace that a plain container cannot
    // create. So the mask stays for every preload except mimalloc (and no
    // preload at all, which is `--alloc=glibc`), and the plain `exec` is the
    // allowlisted branch.
    for required in [
        "rustToolCommandCompat =",
        r#"rustcCommandCompat = rustToolCommandCompat "rustc" "${rustToolchain.toolchain}/bin/rustc";"#,
        r#"rustToolCommandCompat "rust-analyzer" "${pkgs.rust-analyzer}/bin/rust-analyzer""#,
        "preload=$(cat /etc/ld-nix.so.preload",
        "libmimalloc.so",
        r#"exec ${binary} "$@""#,
        "cang-empty-ld-nix-so-preload",
        "--ro-bind ${emptyLdNixSoPreload} /etc/ld-nix.so.preload",
        "--unsetenv LD_PRELOAD",
        "--unsetenv NSS_WRAPPER_PASSWD",
        "--unsetenv NSS_WRAPPER_GROUP",
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
    // The allowlist must be the empty preload and mimalloc only: everything
    // else - hardened_malloc included - has to reach the masking branch.
    assert!(
        LAYERS.contains(r#"if [ -z "$name" ] || [ "$name" = libmimalloc.so ]; then"#),
        "the plain-exec branch should be the mimalloc/empty allowlist"
    );
    assert!(
        !LAYERS.contains("pkgs.writeShellScriptBin \"rustc\""),
        "both Rust tools should be built by the one gated wrapper"
    );
}

#[test]
fn nix_wrapper_waits_and_probes_only_for_cang_nix_overlay() {
    assert!(LAYERS.contains(r#"if [ "''${CANG_NIX_OVERLAY:-}" = "1" ]; then"#));
    assert!(LAYERS.contains(
        r#"export NIX_REMOTE="''${NIX_REMOTE:-unix:///nix/var/nix/daemon-socket/socket}""#
    ));
    assert!(LAYERS.contains("cang-guest-init internal nix wait"));
    assert!(LAYERS.contains(r#"${pkgs.nix}/bin/nix store info --store "$NIX_REMOTE" --json"#));
    assert!(LAYERS.contains("cang_nix_ready_marker"));

    let gate = LAYERS
        .find("CANG_NIX_OVERLAY")
        .expect("libkrun nix overlay gate should exist");
    let wait = LAYERS
        .find("cang-guest-init internal nix wait")
        .expect("nix wait should exist");
    let probe = LAYERS
        .find(r#"${pkgs.nix}/bin/nix store info --store "$NIX_REMOTE" --json"#)
        .expect("real nix connectivity probe should exist");
    let exec = LAYERS
        .find(r#"exec ${pkgs.nix}/bin/nix "$@""#)
        .expect("real nix exec should exist");
    assert!(gate < wait);
    assert!(wait < probe);
    assert!(probe < exec);
}

#[test]
fn nix_wrapper_uses_real_nix_path_for_probe_and_exec() {
    for required in [
        "nixCommandCompat",
        "pkgs.writeShellScriptBin \"nix\"",
        "unset LD_PRELOAD",
        "unset NSS_WRAPPER_PASSWD",
        "unset NSS_WRAPPER_GROUP",
        r#"${pkgs.nix}/bin/nix store info --store "$NIX_REMOTE" --json"#,
        r#"exec ${pkgs.nix}/bin/nix "$@""#,
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn nix_wrapper_uses_marker_to_probe_connectivity_once_per_guest() {
    let marker = LAYERS
        .find("cang_nix_ready_marker")
        .expect("nix ready marker should exist");
    let probe = LAYERS
        .find(r#"${pkgs.nix}/bin/nix store info --store "$NIX_REMOTE" --json"#)
        .expect("real nix connectivity probe should exist");
    let marker_write = LAYERS
        .find(r#": > "$cang_nix_ready_marker""#)
        .expect("marker write should exist");

    assert!(marker < probe);
    assert!(probe < marker_write);
}

#[test]
fn image_static_nix_db_metadata_check_is_flake_exposed() {
    for required in [
        "checks = systems.forAllSystems",
        "import ./nix/image/checks.nix",
        "container-nix-db-metadata = cangImageChecks.imageConfigNixDbRefs;",
    ] {
        assert!(FLAKE_NIX.contains(required), "missing {required}");
    }

    for required in [
        "storeRefsIn =",
        "pkgs.lib.splitString \"/nix/store/\" text",
        "imageConfigText = builtins.unsafeDiscardStringContext",
        "imageNixDbClosureInfo = pkgs.closureInfo",
        "rootPaths = layers.imageContents;",
        "imageNixDbStorePathsText = builtins.readFile",
        "missingImageConfigNixDbRefs = builtins.filter",
        "Missing from pkgs.closureInfo { rootPaths = layers.imageContents; }:",
        "It does not inspect, repair, or mutate the host Nix DB.",
        "cat ${missingRefsMessageFile} >&2",
    ] {
        assert!(IMAGE_CHECKS_NIX.contains(required), "missing {required}");
    }

    assert!(!LAYERS.contains("imageMetadataNixDbRoots"));

    for required in [
        "imageChecks = import ./checks.nix",
        "image = pkgs.dockerTools.buildLayeredImage",
        "config = builtins.fromJSON (",
        "builtins.unsafeDiscardStringContext (builtins.toJSON imageConfig)",
        "if imageChecks.missingImageConfigNixDbRefs != [ ] then",
        "builtins.throw imageChecks.missingRefsMessage",
        "image.overrideAttrs",
        "checking cang image config Nix DB metadata coverage",
        "test -e ${imageChecks.imageConfigNixDbRefs}/passed",
        "(old.buildCommand or \"\");",
    ] {
        assert!(CONTAINER_NIX.contains(required), "missing {required}");
    }
}

#[test]
fn image_includes_manual_nix_store_db_checker() {
    for required in [
        r#"toolName = "cang-nix-store-db-check";"#,
        "nix path-info --all",
        "nix-store --verify-path",
        "! -name .links",
        "! -name '*.lock'",
        r#"runDir = "/run/cang";"#,
        r#"libkrun_upper_dir="${runDir}/nix-disk/upper""#,
        "/store/",
        "/var/nix",
        "store object present in libkrun upperdir",
        "store object not found in libkrun upperdir; may come from lower image or another mounted view",
        "upperdir unavailable; overlay source evidence not inspected",
        "upper store subdir unavailable/empty",
        "store-layer evidence only; not root-cause evidence",
        "metadata-shadow context only",
        "no repair was attempted",
    ] {
        assert!(
            NIX_STORE_DB_CHECK_NIX.contains(required),
            "missing {required}"
        );
    }

    for forbidden in ["caused by upperdir", "lower image is at fault"] {
        assert!(
            !NIX_STORE_DB_CHECK_NIX.contains(forbidden),
            "misleading causal wording present: {forbidden}"
        );
    }

    for required in [
        "nixStoreDbCheck = import ./nix-store-db-check.nix { inherit pkgs; };",
        "nixStoreDbCheck",
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

/// The reconciler exists because a cang workspace `/nix` overlays an upper that
/// outlives image generations: after an image move the copied-up DB can name a
/// path only the old image supplied, and Nix never re-substitutes a valid row.
/// The shape that matters is the order — restore the object first (the row
/// already carries the right narHash and every `Refs` edge survives), and touch
/// the DB only for a path no substituter can supply.
#[test]
fn image_includes_nix_store_reconciler_that_restores_before_deregistering() {
    const GUEST_INIT_NIX_ROOT_RS: &str =
        include_str!("../../../crates/cang-guest-init/src/guest_init/components/nix/root.rs");
    const README: &str = include_str!("../../../README.md");
    const BUILD_MD: &str = include_str!("../../../docs/build.md");

    for required in [
        r#"pkgs.writeShellScriptBin "cang-nix-store-repair""#,
        "path-info --store \"$store\" --all",
        "--verify-path",
        "--dry-run",
        "delete from Refs",
        "delete from DerivationOutputs",
        "delete from ValidPaths",
        "registered-but-absent",
        "present-but-unregistered",
        "ok - every path in the Nix DB has its store object",
        // A seeded generation merges the previous DB (a union, Nix's own schema)
        // and purges rows whose object went with the old image, without fetching.
        "--import-db",
        "--purge-only",
        "insert into ValidPaths (path, hash, registrationTime, deriver, narSize, ultimate, sigs, ca)",
        "insert into Refs (referrer, reference)",
        "attach database",
        "select path from ValidPaths",
    ] {
        assert!(
            NIX_STORE_REPAIR_NIX.contains(required),
            "nix-store-repair.nix missing {required}"
        );
    }

    let restore = NIX_STORE_REPAIR_NIX
        .find("&& restore_object \"$path\"; then")
        .expect("the repair loop should try restoring the object first");
    let deregister = NIX_STORE_REPAIR_NIX
        .find("if deregister \"$path\"; then")
        .expect("the repair loop should deregister only as a fallback");
    assert!(
        restore < deregister,
        "restoring the store object must be attempted before any DB row is dropped"
    );

    for forbidden in [
        "--ignore-liveness",
        "nix-collect-garbage",
        "rm -rf /nix/store",
        "nix store gc",
    ] {
        assert!(
            !NIX_STORE_REPAIR_NIX.contains(forbidden),
            "the reconciler must not delete store objects or collect garbage: {forbidden}"
        );
    }

    assert!(
        LAYERS.contains("nixStoreRepair = import ./nix-store-repair.nix { inherit pkgs; };"),
        "layers.nix should build the reconciler"
    );
    assert!(
        IMAGE_CHECKS_NIX.contains("layers.nixStoreRepair"),
        "the image wrapper contracts should exercise the reconciler"
    );

    for required in [
        r#"const PROFILE_REPAIR_STORE: &str = "nix-prep:repair-store";"#,
        r#"command::find_on_path("cang-nix-store-repair")"#,
        r#"command::run("cang-nix-store-repair", &args)"#,
        r#"const PARKED_PREVIOUS_DB: &str = "/nix/.cang-previous-db/db.sqlite";"#,
        r#"const STAGED_IMAGE_DB_DIR: &str = "/nix/.cang-image-db";"#,
        "fn install_staged_image_db()",
        r#"for stale in ["daemon-socket", "temproots"]"#,
        r#"const DAEMON_SOCKET_ENV: &str = "NIX_DAEMON_SOCKET_PATH";"#,
        "fn verify_daemon_answers(",
        "fn handshake(",
        r#"vec!["--import-db", PARKED_PREVIOUS_DB, "--purge-only"]"#,
    ] {
        assert!(
            GUEST_INIT_NIX_ROOT_RS.contains(required),
            "guest-init nix prep should run the reconciler and tolerate its absence: missing {required}"
        );
    }
    assert!(
        GUEST_INIT_NIX_ROOT_RS.contains("std::fs::remove_dir_all(Path::new(PARKED_DB_DIR))"),
        "a merged generation must drop the parked DB so it never becomes a second source of truth"
    );
    let mount = GUEST_INIT_NIX_ROOT_RS
        .find("profiler.measure_result(PROFILE_MOUNT_OVERLAY")
        .expect("internal prep should mount the overlay");
    let repair = GUEST_INIT_NIX_ROOT_RS
        .find("    repair_store(profiler)?;")
        .expect("prep should reconcile the store");
    let daemon = GUEST_INIT_NIX_ROOT_RS
        .find("profiler.measure_result(PROFILE_START_DAEMON, start_daemon)")
        .expect("prep should start the daemon on the guest's own socket");
    let check = GUEST_INIT_NIX_ROOT_RS
        .find("profiler.measure_result(PROFILE_CHECK_DAEMON")
        .expect("prep should make the daemon answer before the session starts");
    assert!(
        mount < repair && repair < daemon && daemon < check,
        "the store must be consistent before the daemon starts, and the daemon must answer \
         over its own protocol before the session does"
    );

    for (label, source) in [("README.md", README), ("docs/build.md", BUILD_MD)] {
        for required in ["cang-nix-store-repair", "registered-but-absent"] {
            assert!(
                source.contains(required),
                "{label} should document the /nix store reconciler: missing {required}"
            );
        }
    }

    // The host seeds a new /nix overlay generation instead of reusing a DB that
    // describes an older image: clone the previous upper (cache kept), install
    // the new image's DB, park the previous generation's for the guest to merge.
    const NIX_OVERLAY_RS: &str =
        include_str!("../../../crates/cang/src/runtime/session/nix_overlay.rs");
    for required in [
        "enum UpperSeedOutcome",
        "Seeded",
        "Reused",
        "Fresh",
        "fn prepare_upper_with(",
        "fn seed_from_previous(",
        "PARKED_DB_DIR",
        r#"const GENERATION_KEY: &str = "generation";"#,
        "fn generation_of(",
        "fn clone_tree(",
        "fn reflink(",
        "FICLONE",
        "fn install_image_db(",
        "fn retired_sibling(",
        // A generation is one directory holding upper/work/merged, created as a
        // btrfs subvolume so a new image generation is a constant-time snapshot.
        "fn create_generation_root(",
        "fn clone_generation(",
        r#"btrfs subvolume"#,
        "fn is_subvolume(",
        "that upperdir and workdir share a filesystem",
        // The guest installs the staged image DB and wipes the dead daemon's
        // state; the host only stages files at the upper's root, which it owns.
        "IMAGE_DB_DIR",
        "fn make_dirs_writable(",
    ] {
        assert!(
            NIX_OVERLAY_RS.contains(required),
            "the /nix overlay seed is missing {required}"
        );
    }
    for (label, source) in [("README.md", README), ("docs/build.md", BUILD_MD)] {
        for required in ["btrfs", "seed"] {
            assert!(
                source.contains(required),
                "{label} should document how a new image generation seeds /nix: missing {required}"
            );
        }
    }
}

#[test]
fn podman_wrapper_unsets_compat_env_before_execing_real_podman() {
    for required in [
        "podmanCommandCompat",
        "pkgs.writeShellScriptBin \"podman\"",
        "unset LD_PRELOAD",
        "unset NSS_WRAPPER_PASSWD",
        "unset NSS_WRAPPER_GROUP",
        r#"exec ${pkgs.podman}/bin/podman "$@""#,
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn docker_wrapper_unsets_compat_env_before_execing_podman() {
    for required in [
        "dockerCommandCompat",
        "pkgs.writeShellScriptBin \"docker\"",
        "unset LD_PRELOAD",
        "unset NSS_WRAPPER_PASSWD",
        "unset NSS_WRAPPER_GROUP",
        r#"exec ${pkgs.podman}/bin/podman "$@""#,
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
}

#[test]
fn image_places_cargo_deny_in_tooling_layer_without_symposium() {
    let rust_toolchain = nix_list_body(LAYERS, "stableRustToolchainPackages");
    let tooling = nix_list_body(LAYERS, "toolingImagePackages");

    // The lint gate and the image run the same cargo-deny, and it is
    // nixpkgs-unstable's (an explicit package, not part of the Rust toolchain
    // layer).
    assert!(!rust_toolchain.contains("pkgs.cargo-deny"));
    assert!(tooling.contains("cargoDeny"));
    assert!(!LAYERS.contains("pkgs.cargo-deny"));
    assert!(!LAYERS.contains("symposium"));
}

#[test]
fn image_roots_musl_bin_output_exposed_by_image_path() {
    let c_toolchain_path = nix_list_body(LAYERS, "cToolchainPathPackages");

    assert!(c_toolchain_path.contains("pkgs.clang"));
    assert!(c_toolchain_path.contains("pkgs.gcc"));
    assert!(c_toolchain_path.contains("muslBin"));
    assert!(LAYERS.contains("imagePathPackages"));
    assert!(LAYERS.contains("cangOnlyCommandCompat"));
    assert!(LAYERS.contains("++ imagePathPackages"));
    assert!(LAYERS.contains("muslBin = pkgs.lib.getBin pkgs.musl;"));
    assert!(LAYERS.contains("cToolchainImagePackages = cToolchainPathPackages ++ ["));
    assert!(LAYERS.contains("pkgs.musl"));
}

#[test]
fn image_does_not_wire_symposium_package_into_container_layers() {
    for retained_package_output in [
        "symposium = import ./nix/pkgs/symposium.nix",
        "symposium = symposium;",
    ] {
        assert!(
            FLAKE_NIX.contains(retained_package_output),
            "missing {retained_package_output}"
        );
    }

    assert!(!FLAKE_NIX.contains("symposium = packages.symposium;"));
    assert!(!FLAKE_NIX.contains("\n              symposium\n"));
    assert!(!CONTAINER_NIX.contains("symposium"));
    assert!(!IMAGE_CHECKS_NIX.contains("symposium"));
    assert!(!LAYERS.contains("symposium"));
}

#[test]
fn image_includes_btrfs_progs_for_guest_bootstrap() {
    assert!(LAYERS.contains("pkgs.btrfs-progs"));
}

#[test]
fn image_includes_rootless_container_stacks_without_fuse_overlayfs() {
    for required in [
        "rootlessPodmanImagePackages",
        "podmanCommandCompat",
        "podman",
        "crun",
        "pkgs.conmon",
        "pkgs.netavark",
        "pkgs.aardvark-dns",
        "pkgs.passt",
        "pkgs.shadow",
        "dockerCommandCompat",
        "dockerComposeCommandCompat",
        "pkgs.docker-compose",
    ] {
        assert!(LAYERS.contains(required), "missing {required}");
    }
    for forbidden in [
        "rootlessDockerImagePackages",
        "docker ? pkgs.docker",
        "pkgs.rootlesskit",
        "pkgs.slirp4netns",
        "pkgs.nftables",
        "dockerdRootlessCompat",
        "pkgs.writeShellScriptBin \"dockerd-rootless.sh\"",
        r#"exec ${docker}/bin/docker "$@""#,
    ] {
        assert!(!LAYERS.contains(forbidden), "unexpected {forbidden}");
    }
    assert!(!LAYERS.contains("fuse-overlayfs"));
}

#[test]
fn mesa_fix_is_shipped_for_the_guest_image_and_for_hosts() {
    // The VA-API encode fix has to reach both sides of the vrend video path: the
    // image's guest driver (mesaVaApi) and a downstream host's own driver, through
    // the overlay / package the flake exports. Both go through nix/lib/mesa-cang.nix,
    // which prefers cang's prebuilt mesa release asset when one is pinned.
    const MESA_PATCHED_NIX: &str = include_str!("../../../nix/lib/mesa-patched.nix");
    const MESA_CANG_NIX: &str = include_str!("../../../nix/lib/mesa-cang.nix");
    const MESA_PREBUILT_NIX: &str = include_str!("../../../nix/pkgs/mesa-prebuilt.nix");

    for patch in [
        "mesa-virgl-encode-raw-headers.patch",
        "mesa-virgl-rbsp-bounds.patch",
        "mesa-headless-virtio-modifiers.patch",
        "mesa-vcn-clear-encoder-session-buffer.patch",
    ] {
        assert!(
            MESA_PATCHED_NIX.contains(patch),
            "nix/lib/mesa-patched.nix should apply {patch}"
        );
    }
    assert!(
        MESA_CANG_NIX.contains("mesaPrebuiltRelease")
            && MESA_CANG_NIX.contains("mesa-prebuilt.nix"),
        "nix/lib/mesa-cang.nix should fall back to the prebuilt mesa package"
    );
    assert!(
        MESA_PREBUILT_NIX.contains("fetchurl") && MESA_PREBUILT_NIX.contains("autoPatchelfHook"),
        "the prebuilt mesa package should fetch and reconstruct a release asset"
    );

    // The flake has to expose the fix to hosts, not only to the image.
    for required in [
        "overlays.default",
        "mesa-cang = mesaCang pkgs;",
        "mesa-release-build",
        "mesaCang",
    ] {
        assert!(
            FLAKE_NIX.contains(required),
            "flake.nix should expose {required}"
        );
    }
    // The host-facing attribute was renamed from `mesa-rbsp-bounds`, a name that
    // described one of its patches; the retired spelling should not come back.
    assert!(
        !FLAKE_NIX.contains("mesa-rbsp-bounds"),
        "flake.nix should not expose the retired `mesa-rbsp-bounds` attribute"
    );
    assert!(
        LAYERS.contains("mesaVaApi"),
        "the image's VA driver should stay wired to mesaVaApi"
    );

    // The pin the release workflow fills in, and the workflow itself.
    assert!(
        PINS_NIX.contains("mesaPrebuiltRelease"),
        "nix/pins.nix should carry the prebuilt mesa pin"
    );
    const BUILD_MESA_WORKFLOW: &str = include_str!("../../../.github/workflows/build-mesa.yml");
    for required in [
        "mesa-release-build",
        "mesaPrebuiltRelease",
        "force_rebuild",
        "Mesa build inputs changed on push",
    ] {
        assert!(
            BUILD_MESA_WORKFLOW.contains(required),
            "the mesa workflow should mention {required}"
        );
    }
    const UPDATE_MESA_SCRIPT: &str = include_str!("../../../scripts/update-mesa-prebuilt.sh");
    assert!(
        UPDATE_MESA_SCRIPT.contains("mesaPrebuiltRelease"),
        "the mesa updater should write the pinned release"
    );
}

#[test]
fn virglrenderer_fix_is_shipped_for_the_cang_build_and_for_hosts() {
    // The host half of the vrend video path: the cang packages link
    // libvirglrenderer and spawn its render server, and the flake exports the same
    // package to hosts through the overlay. Both go through
    // nix/lib/virglrenderer-cang.nix, which prefers cang's prebuilt virglrenderer
    // release asset when one is pinned and otherwise builds the pinned upstream
    // revision with cang's patches.
    const VIRGLRENDERER_PATCHED_NIX: &str =
        include_str!("../../../nix/lib/virglrenderer-patched.nix");
    const VIRGLRENDERER_CANG_NIX: &str = include_str!("../../../nix/lib/virglrenderer-cang.nix");
    const VIRGLRENDERER_PREBUILT_NIX: &str =
        include_str!("../../../nix/pkgs/virglrenderer-prebuilt.nix");
    const SYSTEMS_NIX: &str = include_str!("../../../nix/lib/systems.nix");
    const RENDER_SERVER_ENV_NIX: &str = include_str!("../../../nix/lib/render-server-env.nix");

    for patch in [
        "virglrenderer-enum-26.patch",
        "virglrenderer-chroma-enum-263.patch",
        "virglrenderer-gbm-layout-linear-modifier.patch",
        "virglrenderer-encode-raw-headers.patch",
        "virglrenderer-encode-upload-fence.patch",
        "virglrenderer-linear-surface.patch",
        "virglrenderer-encode-caps.patch",
        "virglrenderer-encode-reference-frames.patch",
        "virglrenderer-encode-rate-control.patch",
        "virglrenderer-encode-rate-control-config.patch",
        // The decode-side trio: read the decoded surface itself (not the DMA-BUF
        // it exports, whose memory the driver may reuse) and pack each guest plane
        // from it, order the decode against that read, and fill the decode's VA
        // parameter buffers - vrend leaves most of them to the stack, and the
        // host's VA driver gates on the slice type it finds there.
        "virglrenderer-decode-surface-readback.patch",
        "virglrenderer-decode-surface-sync.patch",
        "virglrenderer-decode-slice-params.patch",
    ] {
        assert!(
            VIRGLRENDERER_PATCHED_NIX.contains(patch),
            "nix/lib/virglrenderer-patched.nix should apply {patch}"
        );
    }
    // The source is the pinned upstream revision rather than nixpkgs' 1.3.0
    // tarball, and that revision builds venus-protocol as a meson subproject that
    // a network-less Nix build has to vendor itself.
    for required in [
        "pins.virglrendererSource",
        "fetchFromGitLab",
        "venus-protocol",
        "subprojects/",
    ] {
        assert!(
            VIRGLRENDERER_PATCHED_NIX.contains(required),
            "nix/lib/virglrenderer-patched.nix should mention {required}"
        );
    }
    assert!(
        VIRGLRENDERER_CANG_NIX.contains("virglrendererPrebuiltRelease")
            && VIRGLRENDERER_CANG_NIX.contains("virglrenderer-prebuilt.nix"),
        "nix/lib/virglrenderer-cang.nix should fall back to the prebuilt virglrenderer package"
    );
    assert!(
        VIRGLRENDERER_PREBUILT_NIX.contains("fetchurl")
            && VIRGLRENDERER_PREBUILT_NIX.contains("autoPatchelfHook"),
        "the prebuilt virglrenderer package should fetch and reconstruct a release asset"
    );

    // The overlay is what the cang packages link against, and the flake has to
    // expose the fix to hosts, not only to cang.
    assert!(
        SYSTEMS_NIX.contains("virglrenderer = virglrendererCang prev;"),
        "nix/lib/systems.nix should wire the overlay's virglrenderer to virglrendererCang"
    );
    // The render-server environment (CANG_MESA_LIBDIR / CANG_MESA_ICD) has to name
    // cang's mesa, so a virtio-gpu host gets the DMA-BUF modifier fix in the render
    // server's own GL/Vulkan stack - not only in the VA driver `cang doctor`
    // resolves. The image's guest-side mesa stays the plain drop on purpose; its
    // wrapper contracts assert the two differ.
    assert!(
        RENDER_SERVER_ENV_NIX.contains("mesa = pkgs.mesaVaApi;"),
        "nix/lib/render-server-env.nix should take cang's mesa, not pkgs.mesa"
    );
    assert!(
        SYSTEMS_NIX.contains("mesaVaApi = mesaCang prev;"),
        "nix/lib/systems.nix should keep the mesaVaApi alias for cang's mesa"
    );
    for required in [
        "overlays.default",
        "virglrenderer = virglrendererCang prev;",
        "virglrenderer-release-build",
        "virglrendererCang",
    ] {
        assert!(
            FLAKE_NIX.contains(required),
            "flake.nix should expose {required}"
        );
    }

    // The pins the workflows fill in, and the workflows themselves.
    for required in ["virglrendererSource", "virglrendererPrebuiltRelease"] {
        assert!(
            PINS_NIX.contains(required),
            "nix/pins.nix should carry {required}"
        );
    }
    const BUILD_VIRGLRENDERER_WORKFLOW: &str =
        include_str!("../../../.github/workflows/build-virglrenderer.yml");
    for required in [
        "virglrenderer-release-build",
        "virglrendererPrebuiltRelease",
        "virglrendererSource",
        "force_rebuild",
    ] {
        assert!(
            BUILD_VIRGLRENDERER_WORKFLOW.contains(required),
            "the virglrenderer workflow should mention {required}"
        );
    }
    const UPDATE_VIRGLRENDERER_SCRIPT: &str =
        include_str!("../../../scripts/update-virglrenderer-prebuilt.sh");
    assert!(
        UPDATE_VIRGLRENDERER_SCRIPT.contains("virglrendererPrebuiltRelease"),
        "the virglrenderer updater should write the pinned release"
    );
}

/// The prebuilt virglrenderer asset is only the current binary while it was built
/// from the revision `virglrendererSource` names: the upstream version does not
/// move with the revision, so nothing else ties the two together. Two things
/// enforce it - `pins.nix`'s `revision` must equal the source `rev`, and the
/// selector must refuse a `systems` entry whose `revision` is not the pinned one
/// (which is what lets a source bump land before CI has published the new asset).
#[test]
fn virglrenderer_prebuilt_is_gated_on_the_pinned_source_revision() {
    const PINS_NIX: &str = include_str!("../../../nix/pins.nix");
    const VIRGLRENDERER_CANG_NIX: &str = include_str!("../../../nix/lib/virglrenderer-cang.nix");

    let source = PINS_NIX
        .split("virglrendererSource = {")
        .nth(1)
        .expect("nix/pins.nix should carry virglrendererSource");
    let rev = source
        .split("rev = \"")
        .nth(1)
        .and_then(|tail| tail.split('"').next())
        .expect("virglrendererSource should pin a rev");
    assert_eq!(
        rev.len(),
        40,
        "virglrendererSource.rev should be a full sha"
    );
    assert!(
        PINS_NIX.contains(&format!("revision = \"{rev}\";")),
        "virglrendererPrebuiltRelease.revision should be the pinned source rev ({rev})"
    );
    let asset_version = PINS_NIX
        .split("virglrendererPrebuiltRelease = {")
        .nth(1)
        .and_then(|block| block.split("version = \"").nth(1))
        .and_then(|tail| tail.split('"').next())
        .expect("virglrendererPrebuiltRelease should pin a version");
    assert!(
        asset_version.contains(&rev[..8]),
        "the prebuilt asset version ({asset_version}) should carry the pinned revision's stem ({})",
        &rev[..8]
    );

    assert!(
        VIRGLRENDERER_CANG_NIX.contains("prebuiltIsCurrent")
            && VIRGLRENDERER_CANG_NIX.contains("pins.virglrendererSource.rev")
            && VIRGLRENDERER_CANG_NIX.contains("if prebuiltIsCurrent && builtins.hasAttr"),
        "nix/lib/virglrenderer-cang.nix should gate the prebuilt on the pinned revision"
    );
}

/// `zg` on the guest GPU is checked live by `tools/zg-vulkan-cang-smoke`, not by a
/// unit test: it boots a `--gpu=drm` guest and indexes a fixed slice of this
/// repository's sources with the image's GGUF model. What can be asserted here is
/// that the scoring it documents is the scoring it runs - the checks that make a
/// silent CPU fallback a failure are the reason the tool exists.
#[test]
fn zg_vulkan_smoke_scores_the_guest_gpu_path() {
    const RUNNER: &str = include_str!("../../../tools/zg-vulkan-cang-smoke/zg-vulkan-smoke.sh");
    const GUEST: &str =
        include_str!("../../../tools/zg-vulkan-cang-smoke/smoke/run-guest-zg-vulkan.sh");
    const README: &str = include_str!("../../../tools/zg-vulkan-cang-smoke/README.md");
    const GRAPHICS_DOC: &str = include_str!("../../../docs/graphics-audio.md");

    for check in [
        "zg-vulkan-device",
        "zg-ggml-device",
        "zg-backend-vulkan",
        "zg-no-cpu-fallback",
        "zg-model-local",
        "zg-index-ready",
        "zg-query-hits",
        "zg-throughput",
        "virglrenderer-loaded",
    ] {
        assert!(
            RUNNER.contains(check),
            "the zg-vulkan smoke should score {check}"
        );
        assert!(
            README.contains(check),
            "tools/zg-vulkan-cang-smoke/README.md should document {check}"
        );
    }
    // The fallback lines are what the smoke fails on, so they have to stay named.
    for marker in [
        "falling back to CPU",
        "vulkan GPU backend is unavailable",
        "VK_ERROR_OUT_OF_DEVICE_MEMORY",
    ] {
        assert!(
            RUNNER.contains(marker),
            "the zg-vulkan smoke should fail on `{marker}`"
        );
    }
    // The corpus is this repository's own code, cut to a fixed size, so the
    // throughput figure is comparable across commits.
    assert!(
        RUNNER.contains("crates/cang/src") && RUNNER.contains("corpus_bytes=65536"),
        "the zg-vulkan smoke should cut a fixed-size corpus out of this repository"
    );
    // The guest client is the image's own zg, on the model guest-init seeds.
    assert!(
        GUEST.contains("local/qwen3-embedding-0.6b") && GUEST.contains("/dev/null"),
        "the guest arm should index with the image's GGUF model and never read stdin"
    );
    assert!(
        GRAPHICS_DOC.contains("tools/zg-vulkan-cang-smoke/"),
        "docs/graphics-audio.md should point at the live smoke for the guest GPU path"
    );
}

/// The image's `zg` is the zvec-grep Rust rewrite, built from the pinned
/// revision's `rust/` workspace - upstream publishes no Rust binary - and cang
/// publishes a prebuilt of the same derivation through the same
/// selector/workflow/updater shape mesa and virglrenderer use, so a container
/// build can skip the llama.cpp/bindgen compile once an asset exists.
#[test]
fn zg_is_built_from_the_zvec_grep_rust_workspace_with_a_prebuilt_asset_path() {
    const ZVEC_GREP_NIX: &str = include_str!("../../../nix/pkgs/zvec-grep.nix");
    const ZVEC_RUST_LIB_NIX: &str = include_str!("../../../nix/pkgs/zvec-rust-lib.nix");
    const ZVEC_GREP_CANG_NIX: &str = include_str!("../../../nix/lib/zvec-grep-cang.nix");
    const ZVEC_GREP_PREBUILT_NIX: &str = include_str!("../../../nix/pkgs/zvec-grep-prebuilt.nix");
    const BUILD_ZG_WORKFLOW: &str = include_str!("../../../.github/workflows/build-zg.yml");
    const UPDATE_ZG_SCRIPT: &str = include_str!("../../../scripts/update-zg-prebuilt.sh");

    // The Rust workspace, not the published npm package: it lives under `rust/`
    // with its own lock, and the stamp has to be substituted into the source
    // because the workspace version never moves (which is also why `cargoLock`
    // reads that lock rather than a vendor hash). The two crates the lock takes
    // from zvec's llama.cpp fork are git dependencies, which `importCargoLock`
    // cannot vendor without a hash each, so `outputHashes` has to be there too.
    for required in [
        "rustPlatform.buildRustPackage",
        "cargoRoot = \"rust\";",
        "buildAndTestSubdir = \"rust\";",
        "lockFile = \"${finalAttrs.src}/rust/Cargo.lock\";",
        "outputHashes",
        "\"llama-cpp-2-0.1.154\"",
        "\"llama-cpp-sys-2-0.1.154\"",
        "zvec-rust-lib.nix",
        "ZVEC_LIB_DIR",
        "env!(\"CARGO_PKG_VERSION\")",
    ] {
        assert!(
            ZVEC_GREP_NIX.contains(required),
            "nix/pkgs/zvec-grep.nix should mention {required}"
        );
    }
    assert!(
        !ZVEC_GREP_NIX.contains("buildNpmPackage"),
        "the agent layer's zg is the Rust binary, not the npm package"
    );
    assert!(
        ZVEC_RUST_LIB_NIX.contains("libzvec_c_api.so")
            && ZVEC_RUST_LIB_NIX.contains("autoPatchelfHook"),
        "nix/pkgs/zvec-rust-lib.nix should reconstruct the pinned zvec C API release asset"
    );

    // ONNX Runtime is loaded at run time (`ort`'s `load-dynamic`), not linked:
    // `zg-engine`'s build script staggers its own download behind
    // `ORT_DYLIB_PATH`, and the engine resolves `<exe>/../lib/libonnxruntime.so.1`
    // first, so both the source build and the prebuilt consumer have to put the
    // runtime there.
    for required in ["ORT_DYLIB_PATH", "$out/lib/libonnxruntime.so.1"] {
        assert!(
            ZVEC_GREP_NIX.contains(required),
            "nix/pkgs/zvec-grep.nix should mention {required}"
        );
    }
    for required in ["onnxruntime", "libonnxruntime.so.1"] {
        assert!(
            ZVEC_GREP_PREBUILT_NIX.contains(required),
            "nix/pkgs/zvec-grep-prebuilt.nix should rebind {required}"
        );
    }

    // The selector prefers cang's prebuilt asset when one is pinned for the
    // system and otherwise builds the same source, exactly like mesa and
    // virglrenderer; the prebuilt consumer reconstructs the tarball with
    // autoPatchelfHook.
    assert!(
        ZVEC_GREP_CANG_NIX.contains("zgPrebuiltRelease")
            && ZVEC_GREP_CANG_NIX.contains("zvec-grep-prebuilt.nix")
            && ZVEC_GREP_CANG_NIX.contains("nix/pkgs/zvec-grep.nix"),
        "nix/lib/zvec-grep-cang.nix should fall back from the prebuilt to the source build"
    );
    assert!(
        ZVEC_GREP_PREBUILT_NIX.contains("fetchurl")
            && ZVEC_GREP_PREBUILT_NIX.contains("autoPatchelfHook"),
        "the prebuilt zg package should fetch and reconstruct a release asset"
    );

    for required in [
        "zvecGrep = import ./nix/lib/zvec-grep-cang.nix",
        "zvec-grep-release-build",
        "zvec-grep = zvecGrep;",
    ] {
        assert!(
            FLAKE_NIX.contains(required),
            "flake.nix should expose {required}"
        );
    }
    // zg is the only package built against nixpkgs-unstable, which tracks the
    // Rust and ONNX Runtime versions its workspace targets.
    assert!(
        FLAKE_NIX.contains("zgPkgs = import nixpkgs-unstable { inherit system; };"),
        "flake.nix should build zg against nixpkgs-unstable"
    );

    for required in ["zvecGrep", "zvecRustLib", "zgPrebuiltRelease"] {
        assert!(
            PINS_NIX.contains(required),
            "nix/pins.nix should carry {required}"
        );
    }
    for required in [
        "zvec-grep-release-build",
        "zgPrebuiltRelease",
        "zvecGrep",
        "force_rebuild",
    ] {
        assert!(
            BUILD_ZG_WORKFLOW.contains(required),
            "the zg workflow should mention {required}"
        );
    }
    assert!(
        UPDATE_ZG_SCRIPT.contains("zgPrebuiltRelease"),
        "the zg updater should write the pinned release"
    );
}

/// `zg` ships llama.cpp's Vulkan backend, and the image pre-installs the embedding
/// models its guest picks between, so a first `zg --index` needs neither a GPU
/// driver install nor the network.
#[test]
fn zg_ships_the_vulkan_backend_and_the_image_models() {
    const VULKAN_PATCH: &str =
        include_str!("../../../nix/pkgs/patches/zvec-grep-vulkan-backend.patch");
    const ZVEC_GREP_NIX: &str = include_str!("../../../nix/pkgs/zvec-grep.nix");
    const ZG_MODELS_NIX: &str = include_str!("../../../nix/pkgs/zg-models.nix");
    const GUEST_ZG_RS: &str =
        include_str!("../../../crates/cang-guest-init/src/guest_init/components/zg.rs");
    const IMAGE_CONFIG_NIX: &str = include_str!("../../../nix/image/config.nix");

    // The backend is on by default, and the ONNX WebGPU execution provider is not
    // part of it: that one is wgpu, and cang's guest GPU stack is venus Vulkan
    // through llama.cpp. Upstream wires both to the same feature, so the split is
    // what keeps `ort/webgpu` out of the build.
    assert!(
        VULKAN_PATCH.contains("default = [\"vulkan\"]"),
        "the patch should enable the Vulkan backend by default"
    );
    assert!(
        VULKAN_PATCH.contains("vulkan = [\"llama-cpp-2/vulkan\"]"),
        "the vulkan feature should be llama.cpp's alone"
    );
    // ... which means removing upstream's line that had both.
    assert!(
        VULKAN_PATCH.contains("-vulkan = [\"llama-cpp-2/vulkan\", \"ort/webgpu\"]"),
        "the patch should drop upstream's vulkan feature that includes ort/webgpu"
    );
    assert!(
        VULKAN_PATCH.contains("+webgpu = [\"ort/webgpu\"]"),
        "the ONNX WebGPU provider should move to its own feature"
    );

    for required in [
        "pkgs.shaderc",
        "pkgs.vulkan-headers",
        "pkgs.spirv-headers",
        "pkgs.vulkan-loader",
        "zvec-grep-vulkan-backend.patch",
    ] {
        assert!(
            ZVEC_GREP_NIX.contains(required),
            "nix/pkgs/zvec-grep.nix should mention {required}"
        );
    }

    // The install layout is `zg`'s own: Model2Vec models under
    // `model2vec/<repo with / -> -->/<revision>/`, llama.cpp models by their
    // `cache_file` name at the cache root (`hf_`-prefixed).
    for required in [
        "minishlab--potion-code-16M-v2",
        "hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf",
    ] {
        assert!(
            ZG_MODELS_NIX.contains(required),
            "nix/pkgs/zg-models.nix should install {required}"
        );
    }

    // The guest and the image have to agree on where the models are and which one
    // a given guest uses.
    const IMAGE_LAYERS_NIX: &str = include_str!("../../../nix/image/layers.nix");
    assert!(
        IMAGE_LAYERS_NIX.contains("pkgs.vulkan-tools"),
        "the image should ship vulkaninfo for guest-init's device probe"
    );
    assert!(
        IMAGE_CONFIG_NIX.contains("CANG_ZG_MODELS_DIR=${layers.zgModels}/models"),
        "the image should expose the models directory to the guest"
    );
    for required in [
        "CANG_ZG_MODELS_DIR",
        "ZVEC_GREP_EMBEDDING",
        "ZVEC_GREP_DEVICE",
        "local/potion-code-16m-v2",
        "local/qwen3-embedding-0.6b",
        // The GPU default is taken only when the guest really has a device, so
        // the image has to ship the probe.
        "vulkaninfo",
    ] {
        assert!(
            GUEST_ZG_RS.contains(required),
            "guest-init's zg component should mention {required}"
        );
    }
    // The allowlist is what makes the image variable reachable in the guest at all.
    const ALLOWLIST_RS: &str =
        include_str!("../../../crates/cang/src/runtime/launch/config/model.rs");
    assert!(
        ALLOWLIST_RS.contains("\"CANG_ZG_MODELS_DIR\""),
        "cang must pass CANG_ZG_MODELS_DIR through to the guest"
    );
}

/// The image's `pi` is zeroqn/pi's AOT host - stock upstream pi compiled with
/// Bun's `--aot`, published as the assets of a `pi-v<version>` release - and the
/// image's `bun` is the canary archive from that same release that compiled it.
/// cang packages both from the pinned release, not from pi's source tree and not
/// from a nixpkgs bun, and the wrapper keeps carrying the native addon runtime
/// directory (ADR 0009) around the released executable.
#[test]
fn pi_and_bun_are_the_paired_assets_of_one_pi_aot_release() {
    const PI_AOT_NIX: &str = include_str!("../../../nix/pkgs/pi-aot.nix");
    const BUN_AOT_NIX: &str = include_str!("../../../nix/pkgs/bun-aot.nix");
    const UPDATE_PI_AOT_SCRIPT: &str = include_str!("../../../scripts/update-pi-aot.sh");

    let pin = nix_top_level_attr_body(PINS_NIX, "piAotRelease");
    for required in [
        "owner = \"zeroqn\";",
        "repo = \"pi\";",
        "tag = \"pi-v",
        "bunVersion",
        "bunRevision",
        "pi-aot-",
        "bun-aot-canary-",
    ] {
        assert!(
            pin.contains(required),
            "the piAotRelease pin should carry {required}"
        );
    }
    // The pin mirrors that release's `tui/nix/manifest.nix`, which lists
    // x86_64-linux alone: a system the pin does not list has no `pi-aot` tarball
    // or `bun-aot` archive, so both derivations refuse rather than build a pair
    // the release does not ship, and the flake generates the bun check only for
    // a system the pin covers.
    assert!(
        pin.contains("      x86_64-linux = {")
            && pin.contains("piAot = {")
            && pin.contains("bunAot = {"),
        "the piAotRelease pin should carry both assets for x86_64-linux"
    );
    assert!(
        !pin.contains("      aarch64-linux = {"),
        "the piAotRelease pin should list only the systems upstream publishes an asset for"
    );
    assert!(
        FLAKE_NIX.contains(
            "pkgs.lib.optionalAttrs (builtins.hasAttr system pins.piAotRelease.systems) {"
        ),
        "the flake should generate the bun check only for a pinned system"
    );
    // Whatever built pi's source tree and its dependency lockfile is gone: the
    // host is a released ELF, so there is no dependency tree to pin.
    assert!(
        !PINS_NIX.contains("bunDepsHash") && !PINS_NIX.contains("aiNpmTarballHash"),
        "nix/pins.nix should not carry pi's source-build inputs any more"
    );

    for required in [
        "pins.piAotRelease",
        "piAot",
        "autoPatchelfHook",
        "makeWrapper $out/libexec/pi/pi $out/bin/pi",
        "--set-default PI_PACKAGE_DIR $out/share/pi",
        "nativeAddonRuntimeDir",
        "onnxruntimeShim",
        "LD_LIBRARY_PATH",
        "ONNXRUNTIME_LIB_PATH",
        "dontStrip = true",
    ] {
        assert!(
            PI_AOT_NIX.contains(required),
            "nix/pkgs/pi-aot.nix should mention {required}"
        );
    }
    for absent in ["bun install", "build:binary", "bunDepsHash"] {
        assert!(
            !PI_AOT_NIX.contains(absent),
            "nix/pkgs/pi-aot.nix should not mention {absent}: the host is a release artifact"
        );
    }

    for required in ["bunAot", "autoPatchelfHook", "dontStrip = true"] {
        assert!(
            BUN_AOT_NIX.contains(required),
            "nix/pkgs/bun-aot.nix should mention {required}"
        );
    }

    // The flake takes both from the pin, through the two packages, and the
    // image keeps consuming the same attributes as before.
    assert!(
        FLAKE_NIX.contains(
            "bun = import ./nix/pkgs/bun-aot.nix {\n            pkgs = zgPkgs;\n            inherit pins;\n          };"
        ) && FLAKE_NIX.contains("piCodingAgent = import ./nix/pkgs/pi-aot.nix {")
            && FLAKE_NIX.contains("pi-coding-agent = piCodingAgent;")
            // `pi` is the name a downstream flake installs the AOT host by, and
            // it is the same derivation: no second pi is built anywhere.
            && FLAKE_NIX.contains("pi = piCodingAgent;"),
        "the flake should package pi and bun from the pinned pi AOT release"
    );

    // The updater refreshes both assets of the release, verifies each against
    // the digest GitHub reports, and reads the built canary's own version.
    for required in [
        "piAotRelease",
        "pi-aot-",
        "bun-aot-",
        "digest",
        "nix build --no-link --print-out-paths .#bun",
        "--revision",
    ] {
        assert!(
            UPDATE_PI_AOT_SCRIPT.contains(required),
            "scripts/update-pi-aot.sh should mention {required}"
        );
    }
}

/// The image's `rpi` is zeroqn/pi's prebuilt Rust client, published on a
/// `tui-v<version>` release stream of its own (`tui/nix/manifest-tui.nix` there)
/// rather than as an asset of a `pi-v<version>` release. The client and the AOT
/// host are therefore two pins, and the wrapper is what pairs them: `rpi` has no
/// host flag, so `PI_TUI_HOST` naming the pinned host's `bin/pi` and its
/// `--mode rpc` is what makes a guest `rpi` start the host the pin describes
/// instead of whatever `pi` its `PATH` resolves first.
#[test]
fn the_tui_client_is_the_prebuilt_its_release_publishes_and_names_the_pinned_host() {
    const PI_TUI_NIX: &str = include_str!("../../../nix/pkgs/pi-tui.nix");
    const UPDATE_PI_TUI_SCRIPT: &str = include_str!("../../../scripts/update-pi-tui.sh");

    let pin = nix_top_level_attr_body(PINS_NIX, "piTuiRelease");
    for required in [
        "owner = \"zeroqn\";",
        "repo = \"pi\";",
        "tag = \"tui-v",
        "version = \"",
        "pi-tui-",
    ] {
        assert!(
            pin.contains(required),
            "the piTuiRelease pin should carry {required}"
        );
    }
    // The client's manifest lists x86_64-linux alone, and the pin mirrors it so
    // that a system without an entry refuses rather than installing a client the
    // release does not ship.
    assert!(
        pin.contains("      x86_64-linux = {") && pin.contains("piTui = {"),
        "the piTuiRelease pin should carry the client asset for x86_64-linux"
    );
    assert!(
        !pin.contains("      aarch64-linux = {"),
        "the piTuiRelease pin should list only the systems upstream publishes an asset for"
    );

    for required in [
        "pins.piTuiRelease",
        "piTui",
        "autoPatchelfHook",
        "makeWrapper",
        "PI_TUI_HOST",
        "--mode rpc",
        "piCodingAgent",
        "dontStrip = true",
    ] {
        assert!(
            PI_TUI_NIX.contains(required),
            "nix/pkgs/pi-tui.nix should mention {required}"
        );
    }
    // cang's `pi` is the AOT host, so the release tarball's own `pi` front-door
    // wrapper is not installed: `rpi` is the client's entry point and `pi` stays
    // the host's.
    for absent in ["$out/bin/pi", "unpacked/pi "] {
        assert!(
            !PI_TUI_NIX.contains(absent),
            "nix/pkgs/pi-tui.nix should not install {absent}: `pi` is the AOT host"
        );
    }

    // The flake packages the client from its pin, the image layer installs it,
    // and a check asserts the pairing on the systems the client pin lists.
    assert!(
        FLAKE_NIX.contains("piTui = import ./nix/pkgs/pi-tui.nix {")
            && FLAKE_NIX.contains("pi-tui = piTui;")
            // The client's binary name is what downstream flakes install it by.
            && FLAKE_NIX.contains("rpi = piTui;")
            // ... and both names are documented for that use.
            && README_ROOT.contains("cang.packages.${pkgs.system}.pi\n")
            && README_ROOT.contains("cang.packages.${pkgs.system}.rpi\n")
            && FLAKE_NIX.contains("piTui = packages.pi-tui;")
            && FLAKE_NIX.contains("builtins.hasAttr system pins.piTuiRelease.systems"),
        "the flake should package the pinned client and gate its check per system"
    );
    assert!(
        LAYERS.contains("    piTui\n"),
        "the agent layer should install the client beside the host"
    );
    assert!(
        IMAGE_CHECKS_NIX.contains("PI_TUI_HOST=${piCodingAgent}/bin/pi --mode rpc"),
        "the image check should assert the client's wrapper names the pinned host"
    );

    // The updater reads the client's own manifest, checks each download against
    // the manifest's hash and GitHub's asset digest, and rewrites that pin alone.
    for required in [
        "piTuiRelease",
        "manifest-tui.nix",
        "digest",
        "pi-tui-",
        "replace piTuiRelease block",
    ] {
        assert!(
            UPDATE_PI_TUI_SCRIPT.contains(required),
            "scripts/update-pi-tui.sh should mention {required}"
        );
    }
}

/// The guest image's `waypipe` is zeroqn/headless's prebuilt release asset - the
/// same artifact that repository's flake names `waypipe-bin` - and the flake
/// re-exports that package so a host can install the matching client. The image
/// must not quietly keep nixpkgs' waypipe: the guest server and the host client
/// have to speak one waypipe protocol.
#[test]
fn waypipe_is_the_headless_prebuilt_for_the_image_and_for_hosts() {
    const WAYPIPE_CANG_NIX: &str = include_str!("../../../nix/lib/waypipe-cang.nix");
    const WAYPIPE_PREBUILT_NIX: &str = include_str!("../../../nix/pkgs/waypipe-prebuilt.nix");
    const UPDATE_WAYPIPE_SCRIPT: &str = include_str!("../../../scripts/update-waypipe-prebuilt.sh");

    // The pin names zeroqn/headless's rolling prerelease and the upstream
    // revision its asset was built from (the tag does not carry either).
    for required in [
        "waypipePrebuiltRelease",
        "owner = \"zeroqn\"",
        "repo = \"headless\"",
        "revision = \"6cccb84b74f2e9e5e88a77d004a58c7a87f5b97e\"",
        "asset = \"waypipe-6cccb84b-x86_64-linux.tar.gz\"",
    ] {
        assert!(
            PINS_NIX.contains(required),
            "nix/pins.nix should carry {required}"
        );
    }

    // The prebuilt package reconstructs that asset with autoPatchelfHook, and the
    // selector prefers it while keeping nixpkgs' build only as the fallback for a
    // system zeroqn/headless publishes no asset for.
    for required in ["fetchurl", "autoPatchelfHook", "runtimeDependencies"] {
        assert!(
            WAYPIPE_PREBUILT_NIX.contains(required),
            "nix/pkgs/waypipe-prebuilt.nix should mention {required}"
        );
    }
    assert!(
        WAYPIPE_CANG_NIX.contains("waypipePrebuiltRelease")
            && WAYPIPE_CANG_NIX.contains("waypipe-prebuilt.nix")
            && WAYPIPE_CANG_NIX.contains("pkgs.waypipe"),
        "nix/lib/waypipe-cang.nix should prefer the prebuilt and fall back to nixpkgs' waypipe"
    );

    // The image ships the selector's package, never nixpkgs' `pkgs.waypipe`, and
    // the wrapper contracts run what it shipped.
    assert!(
        LAYERS.contains("      waypipe\n") && !LAYERS.contains("pkgs.waypipe"),
        "nix/image/layers.nix should ship the waypipe output instead of pkgs.waypipe"
    );
    assert!(
        CONTAINER_NIX.contains("waypipe")
            && IMAGE_CHECKS_NIX.contains("${waypipe}/bin/waypipe")
            && !IMAGE_CHECKS_NIX.contains("pkgs.waypipe"),
        "the image should thread waypipe through and the wrapper contracts should run it"
    );
    assert!(
        FLAKE_NIX.contains("waypipe = import ./nix/lib/waypipe-cang.nix")
            && FLAKE_NIX.contains("waypipe-bin = waypipe;"),
        "flake.nix should re-export the image's waypipe as .#waypipe-bin"
    );
    assert!(
        UPDATE_WAYPIPE_SCRIPT.contains("waypipePrebuiltRelease")
            && UPDATE_WAYPIPE_SCRIPT.contains("release-assets.json"),
        "the waypipe updater should refresh the pin from zeroqn/headless's release metadata"
    );
}

/// Ticket 08's host escape hatch is a knob and a `dlopen` interposer, not a
/// bundled mesa. A rename of the knob, the package-relative default directory,
/// the libva request suffix it matches, or the exported symbol would silently
/// disable the redirect for every host following the documented recipe, so pin
/// the code, the build export and the docs together.
#[test]
fn cang_va_driver_escape_hatch_is_named_forwarded_and_documented() {
    const VA_DRIVER_RS: &str = include_str!("../../../crates/cang/src/va_driver.rs");
    const CANG_BUILD_RS: &str = include_str!("../../../crates/cang/build.rs");
    const CANG_LIB_RS: &str = include_str!("../../../crates/cang/src/lib.rs");
    const README: &str = include_str!("../../../README.md");
    const BUILD_MD: &str = include_str!("../../../docs/build.md");

    for required in [
        r#"pub(crate) const VA_DRIVER_PATH_ENV: &str = "CANG_VA_DRIVER_PATH";"#,
        r#"const PACKAGE_DRIVER_DIR: &str = "lib/cang/dri";"#,
        r#"const DRIVER_SUFFIX: &str = "_drv_video.so";"#,
        r#"const VA_DRIVER_INIT_PREFIX: &str = "__vaDriverInit_1_";"#,
        "fn is_va_driver(handle: *mut c_void) -> bool {",
        r#"dlsym(-1isize as *mut c_void, c"dlopen".as_ptr())"#,
        "#[unsafe(no_mangle)]",
        "pub unsafe extern \"C\" fn dlopen(",
        "report_override_used",
        "warn_override_rejected",
    ] {
        assert!(
            VA_DRIVER_RS.contains(required),
            "va_driver.rs should keep the escape hatch's contract: missing {required}"
        );
    }
    for required in [
        "--export-dynamic-symbol=dlopen",
        "cargo:rustc-link-arg-bin=cang=",
    ] {
        assert!(
            CANG_BUILD_RS.contains(required),
            "build.rs missing {required}"
        );
    }
    assert!(
        CANG_LIB_RS.contains("va_driver::install();"),
        "the entrypoint must keep linking the interposer in"
    );

    for (label, source) in [("README.md", README), ("docs/build.md", BUILD_MD)] {
        for required in ["CANG_VA_DRIVER_PATH", "lib/cang/dri", "1 GiB"] {
            assert!(
                source.contains(required),
                "{label} should document the VA driver escape hatch: missing {required}"
            );
        }
    }
}

#[test]
fn cang_release_driver_pins_the_sri_ci_published() {
    // The release driver exists so a release cannot re-introduce the v0.15.1
    // miss: the asset SRI is taken from the CI run that built the same source,
    // never from a locally normalized asset (which patchelf version decided).
    // Mentioning patchelf in the header comment is the point; *running* it on
    // the asset is what the driver must never do.
    for line in CANG_RELEASE_SH.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        assert!(
            !line.contains("patchelf") && !line.contains("--set-interpreter"),
            "the release driver must not normalize the asset itself: {line}"
        );
    }
    for required in [
        "releases/download/$tag",
        "release_asset_sri alpha",
        "release_asset_sri \"v$version\"",
        "--hash \"$sri\"",
        "--pump-hash \"$pump_sri\"",
        "pinned_pump_sri",
        "relay_pump_asset_name",
        "is not the pinned v$version asset",
        "update-cang-prebuilt.sh",
        "Publish release binaries",
        "wait_run",
        "git tag \"v$version\"",
        "nix build .#cang-prebuilt",
        "CANG_RELEASE_SMOKE_OK",
        "libkrunfwRelease.tag",
    ] {
        assert!(
            CANG_RELEASE_SH.contains(required),
            "scripts/cang-release.sh missing {required}"
        );
    }
    for required in [
        "release version:",
        "scripts/cang-release.sh all {{version}}",
        "release-plan version:",
        "release-verify version:",
    ] {
        assert!(JUSTFILE.contains(required), "Justfile missing {required}");
    }
    assert!(
        DEVSHELL_NIX.contains("pkgs.just"),
        "the devshell has to provide just"
    );
    for required in [
        "`just release <version>`",
        "just release-plan <version>",
        "just release-verify <published-version>",
    ] {
        assert!(
            MAINTENANCE_MD.contains(required),
            "docs/maintenance.md missing {required}"
        );
    }
}

/// The cang prebuilt pin carries two release assets - the host `cang` ELF and the
/// workspace relay's host half `relay-pump` - and the updater writes both or
/// neither. Exercised against a copy of the pin so the check runs offline: the
/// payloads only have to be raw ELF magic with no concrete store reference, and
/// nothing in them is executed.
#[test]
fn update_cang_prebuilt_pins_both_assets_or_neither() {
    for required in [
        "cang-relay-pump-$asset_arch-unknown-linux-gnu",
        "cang-relay-pump-$release_tag-$asset_arch-unknown-linux-gnu",
        "--pump-hash",
        "--pump-asset-path",
        "--pins-file",
        "relayPumpAsset = ",
        "relayPumpHash = ",
        "one pin carries the cang ELF and its relay pump",
        "relay pump asset path does not exist",
    ] {
        assert!(
            UPDATE_CANG_PREBUILT_SH.contains(required),
            "missing {required}"
        );
    }

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir =
        std::env::temp_dir().join(format!("cang-update-cang-prebuilt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the updater temp dir");
    let pins = dir.join("pins.nix");
    std::fs::write(&pins, PINS_NIX).expect("write the pins copy");

    let asset = |name: &str, body: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write the fake asset");
        path
    };
    let raw_elf = |name: &str| {
        let mut bytes = vec![0x7f, b'E', b'L', b'F'];
        bytes.resize(4096, 0);
        asset(name, &bytes)
    };
    let cang_asset = raw_elf("cang-v9.9.9-x86_64-unknown-linux-gnu");
    let pump_asset = raw_elf("cang-relay-pump-v9.9.9-x86_64-unknown-linux-gnu");

    let run = |args: &[&std::ffi::OsStr]| {
        std::process::Command::new("bash")
            .arg(repo_root.join("scripts/update-cang-prebuilt.sh"))
            .args(args)
            .arg("--pins-file")
            .arg(&pins)
            .output()
            .expect("run the updater")
    };
    let as_os = |path: &std::path::Path| path.as_os_str().to_owned();

    // Paired success: one write carries the tag and both assets.
    let output = run(&[
        std::ffi::OsStr::new("--tag"),
        std::ffi::OsStr::new("v9.9.9"),
        std::ffi::OsStr::new("--asset-path"),
        &as_os(&cang_asset),
        std::ffi::OsStr::new("--pump-asset-path"),
        &as_os(&pump_asset),
    ]);
    assert!(
        output.status.success(),
        "the paired updater run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let updated = std::fs::read_to_string(&pins).expect("read the updated pins copy");
    assert!(
        updated.contains(r#"tag = "v9.9.9";"#),
        "the pin tag was not updated"
    );
    assert!(
        updated.contains(r#"asset = "cang-v9.9.9-x86_64-unknown-linux-gnu";"#),
        "the cang asset was not updated: {updated}"
    );
    assert!(
        updated.contains(r#"relayPumpAsset = "cang-relay-pump-v9.9.9-x86_64-unknown-linux-gnu";"#),
        "the relay pump asset was not written: {updated}"
    );
    assert!(
        updated.contains(r#"relayPumpHash = "sha256-"#),
        "the relay pump hash was not written: {updated}"
    );
    assert!(
        !updated.contains("cang-v0.23.1-x86_64-unknown-linux-gnu"),
        "the previous cang asset name should be gone"
    );

    // A missing pump leaves the pin exactly as it was.
    let before = std::fs::read(&pins).expect("read the pinned copy");
    let missing = dir.join("missing-relay-pump");
    let output = run(&[
        std::ffi::OsStr::new("--tag"),
        std::ffi::OsStr::new("v9.9.9"),
        std::ffi::OsStr::new("--asset-path"),
        &as_os(&cang_asset),
        std::ffi::OsStr::new("--pump-asset-path"),
        &as_os(&missing),
    ]);
    assert!(
        !output.status.success(),
        "a missing relay pump must fail the pin"
    );
    assert_eq!(
        std::fs::read(&pins).expect("read the pinned copy"),
        before,
        "a failed pin must not touch nix/pins.nix"
    );

    // A pump payload that is not a raw ELF is refused before any write.
    let not_elf = asset("not-an-elf", b"#!/bin/sh\nexec relay-pump \"$@\"\n");
    let output = run(&[
        std::ffi::OsStr::new("--tag"),
        std::ffi::OsStr::new("v9.9.9"),
        std::ffi::OsStr::new("--asset-path"),
        &as_os(&cang_asset),
        std::ffi::OsStr::new("--pump-asset-path"),
        &as_os(&not_elf),
    ]);
    assert!(
        !output.status.success(),
        "a wrapper-script pump must fail the pin"
    );
    assert_eq!(
        std::fs::read(&pins).expect("read the pinned copy"),
        before,
        "a refused relay pump must not touch nix/pins.nix"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// One Rust toolchain for everything: fenix's stable release, wired into the
/// packages (`rustPlatform`), the dev shell and the guest image, with the dev
/// shell refusing to start when something else answers for `rustc`.
#[test]
fn one_pinned_fenix_rust_toolchain_serves_builds_the_devshell_and_the_image() {
    // The input, and the substituter that makes it a download rather than a
    // build. `follows nixpkgs` would change fenix's derivations and turn every
    // one of them into a cache miss, so the input must stand on its own.
    for required in [
        r#"fenix.url = "github:nix-community/fenix";"#,
        "https://nix-community.cachix.org",
        "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs=",
        "extra-substituters",
        "extra-trusted-public-keys",
        "systems = import ./nix/lib/systems.nix {\n        inherit fenix nixpkgs pins;",
    ] {
        assert!(FLAKE_NIX.contains(required), "flake.nix missing {required}");
    }
    assert!(
        !FLAKE_NIX.contains(".follows = \"nixpkgs\""),
        "fenix must keep its own nixpkgs so its cached derivations match"
    );
    assert!(
        FLAKE_LOCK.contains(r#""fenix": {"#)
            && FLAKE_LOCK.contains(r#""repo": "fenix""#)
            && FLAKE_LOCK.contains(r#""owner": "nix-community""#)
            && FLAKE_LOCK.contains(r#""rev": ""#),
        "flake.lock has to pin the fenix input by revision"
    );
    assert!(
        FLAKE_LOCK.contains(r#""rust-analyzer-src""#),
        "fenix's own inputs are locked with it"
    );

    // One module owns the toolchain, and it builds a `rustPlatform` out of it.
    for required in [
        "fenix.stable.withComponents",
        r#""cargo""#,
        r#""rustc""#,
        r#""rustfmt""#,
        r#""clippy""#,
        "rustSrc = fenix.stable.rust-src;",
        "pkgs.makeRustPlatform",
        "rustc = toolchain;",
        "cargo = toolchain;",
    ] {
        assert!(
            RUST_TOOLCHAIN_NIX.contains(required),
            "nix/lib/rust-toolchain.nix missing {required}"
        );
    }
    assert!(
        SYSTEMS_NIX.contains("fenix = fenix.packages.${system};")
            && SYSTEMS_NIX.contains("rustToolchain = import ./rust-toolchain.nix"),
        "nix/lib/systems.nix should hand every output the same toolchain"
    );

    // The host build compiles with it.
    assert!(
        CANG_RUST_NIX.contains("rustPackage = rustToolchain.rustPlatform.buildRustPackage"),
        "the cang package has to build with the pinned toolchain"
    );

    // The dev shell puts it first and fails when anything else answers for it,
    // which is what makes `nix develop --command cargo ...` in CI meaningful.
    for required in [
        "export PATH=${rustToolchain.toolchain}/bin:$PATH",
        "cang_devshell_require_tool rustc -vV",
        "cang_devshell_require_tool cargo -V",
        "cang_devshell_require_tool rustfmt -V",
        "cang_devshell_require_tool clippy-driver -V",
        "refusing to start with a",
        "exit 1",
        "RUSTC points at",
        // Cargo's output stays out of the checkout: `path:$PWD` builds copy the
        // whole tree into the store, so an in-tree `target/` would be copied too.
        "CARGO_TARGET_DIR",
        "$HOME/disp/cang-build/target/",
        "git rev-parse --show-toplevel",
    ] {
        assert!(
            DEVSHELL_NIX.contains(required),
            "the devshell toolchain check is missing {required}"
        );
    }

    // The guest image installs the same toolchain and points RUST_SRC_PATH at
    // its rust-src, rather than at nixpkgs' 1.99.1.
    for required in [
        "rustToolchain.toolchain",
        "rustToolchain.rustSrc",
        "rustToolchainImageLayer",
        r#"CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=${layers.clangWildWrapper}/bin/clang_wild_wrapper"#,
    ] {
        assert!(
            LAYERS.contains(required) || IMAGE_CONFIG_NIX.contains(required),
            "the image's rust layer is missing {required}"
        );
    }
    assert!(
        !LAYERS.contains("pkgs.rustPlatform.rustLibSrc") && !LAYERS.contains("pkgs.rustc"),
        "the image must take rustc and rust-src from the pinned toolchain"
    );

    // The image's Rust linker is wild (nixpkgs-unstable), not mold, and its
    // cargo-deny is the same newer one the lint gate runs. The wrapper is shared
    // with the dev shell, so both link the same way. Its `-fuse-ld` has to
    // follow the caller's arguments: rustc appends `-fuse-ld=lld` of its own and
    // clang honours the last one, so a wrapper that led with `-fuse-ld` would
    // silently leave every Rust link on the toolchain's `rust-lld`.
    assert!(
        CLANG_WILD_WRAPPER_NIX
            .contains(r#"exec ${pkgs.clang}/bin/clang "$@" -fuse-ld=${wild}/bin/wild"#),
        "clang_wild_wrapper should drive the wild linker, after the caller's arguments"
    );
    for source in [LAYERS, DEVSHELL_NIX] {
        assert!(
            source.contains("clang-wild-wrapper.nix"),
            "the image and the dev shell have to share clang_wild_wrapper"
        );
    }
    assert!(
        DEVSHELL_NIX.contains("clang_wild_wrapper") && DEVSHELL_NIX.contains("_LINKER"),
        "the dev shell has to preset CARGO_TARGET_<TRIPLE>_LINKER to wild"
    );
    assert!(
        !LAYERS.contains("pkgs.mold")
            && !LAYERS.contains("fuse-ld=mold")
            && !DEVSHELL_NIX.contains("pkgs.mold"),
        "mold must be gone from the image"
    );
    assert!(
        LAYERS.contains("\n    cargoDeny\n") && LAYERS.contains("\n    wild\n"),
        "the image should carry the unstable cargo-deny and wild"
    );
    assert!(
        DEVSHELL_NIX.contains("    cargoDeny\n"),
        "the dev shell's lint gate should use the unstable cargo-deny"
    );
    // bun is the canary that compiled the AOT host, so it comes from the same
    // unstable set pi is patched against (pi's wrapper exposes an ONNX Runtime
    // shim linked against that glibc); it is exported for downstream hosts and
    // the image checks read the same package, so an image cannot ship a bun the
    // pin does not name unnoticed.
    assert!(
        FLAKE_NIX.contains(
            "bun = import ./nix/pkgs/bun-aot.nix {\n            pkgs = zgPkgs;\n            inherit pins;\n          };"
        ),
        "the image's bun has to be the canary paired with the AOT host"
    );
    assert!(
        FLAKE_NIX.contains("\n          bun = bun;\n"),
        "the canary bun has to be exported for downstream hosts"
    );
    assert!(
        FLAKE_NIX.contains("bun = packages.bun;"),
        "the image checks have to read the same bun the image ships"
    );
    assert!(FLAKE_NIX.contains("cargoDeny = zgPkgs.cargo-deny;"));
    // `wild-unwrapped`, not `wild`: nixpkgs' `wild` is the same binary behind a
    // bintools wrapper whose flag expansion costs about a second per link, and
    // the image and the dev shell both have to link with the real one.
    assert!(
        FLAKE_NIX.contains("wild = zgPkgs.wild-unwrapped;")
            && FLAKE_NIX.contains("wild = unstablePkgs.wild-unwrapped;"),
        "the guest and the dev shell have to link with wild-unwrapped"
    );
}

/// The `/nix` generation-switch live smoke is the only thing that proves a
/// workspace survives an image move, so it must keep scoring the three
/// properties that make the switch safe: the generation is a btrfs subvolume
/// (hence snapshot-able, and `upper`/`work` on one filesystem), the store
/// verifies on both sides of the move, and the guest's merge leaves no drift.
#[test]
fn nix_generation_smoke_scores_the_snapshot_switch() {
    for required in [
        "--previous-image",
        "--image",
        "generation_inode",
        "verify_bad",
        "staged_image",
        "live_rows",
        "registered-but-absent=0 present-but-unregistered=0",
        "same digest",
        "source_verify_rc",
        "staged_previous",
        "boot-fresh",
        "boot-seeded",
        "boot-steady",
    ] {
        assert!(
            NIX_GENERATION_SMOKE.contains(required),
            "nix-generation-smoke.sh does not score {required}"
        );
    }
    for forbidden in ["nix store gc", "rm -rf /nix/store", "--ignore-liveness"] {
        assert!(
            !NIX_GENERATION_SMOKE.contains(forbidden),
            "the generation smoke must not mutate stores destructively: {forbidden}"
        );
    }
    assert!(
        MAINTENANCE_MD.contains("tools/nix-generation-smoke"),
        "docs/maintenance.md should list the generation smoke among the re-pin smokes"
    );
    assert!(
        BUILD_MD.contains("A layer-spanning share needs verified inode identity"),
        "docs/build.md should explain why the share's inode identity is verified"
    );
}

#[test]
fn cang_binaries_link_the_official_mimalloc_global_allocator() {
    // The launcher and the in-guest bootstrap allocate through mimalloc
    // themselves (README "Task allocator") instead of relying on a host or
    // image `LD_PRELOAD`. Dropping the dependency or the attribute would still
    // build, so it is pinned here - including that the allocator comes from
    // Microsoft's own tree at the release the image preloads is pinned to,
    // rather than from a crates.io wrapper.
    const CANG_MANIFEST: &str = include_str!("../../../crates/cang/Cargo.toml");
    const CANG_LIB: &str = include_str!("../../../crates/cang/src/lib.rs");
    const GUEST_MANIFEST: &str = include_str!("../../../crates/cang-guest-init/Cargo.toml");
    const GUEST_LIB: &str = include_str!("../../../crates/cang-guest-init/src/lib.rs");
    const README: &str = include_str!("../../../README.md");
    const CANG_RUST_NIX: &str = include_str!("../../../nix/pkgs/cang-rust.nix");

    for required in [
        "mimalloc = { git = \"https://github.com/microsoft/mimalloc\", tag = \"v3.7.1\"",
        "\"secure\"",
    ] {
        assert!(
            CARGO_TOML.contains(required),
            "the workspace must declare the official mimalloc crate: {required}"
        );
    }
    for (label, manifest, source) in [
        ("crates/cang", CANG_MANIFEST, CANG_LIB),
        ("crates/cang-guest-init", GUEST_MANIFEST, GUEST_LIB),
    ] {
        assert!(
            manifest.contains("mimalloc.workspace = true"),
            "{label} must depend on the workspace mimalloc"
        );
        assert!(
            source.contains("#[global_allocator]"),
            "{label} must declare the global allocator"
        );
        assert!(
            source.contains("mimalloc::MiMalloc = mimalloc::MiMalloc"),
            "{label} must install the official mimalloc allocator"
        );
        assert!(
            !source.contains("rustfs_mimalloc"),
            "{label} must not install the crates.io rustfs wrapper"
        );
    }
    assert!(
        README.contains("`mimalloc` crate"),
        "README.md should record that cang's own binaries link mimalloc"
    );
    // `cargo vendor` unpacks a git source into one directory per crate, so the C
    // sources `mimalloc-sys` compiles are not beside the vendored crate: the Nix
    // build names the same release's tree. The crate's own `version()` assertion
    // is what proves the two agree.
    for required in ["MIMALLOC_SRC_DIR", "tag = \"v3.7.1\";"] {
        assert!(
            CANG_RUST_NIX.contains(required),
            "nix/pkgs/cang-rust.nix must name mimalloc's C sources: {required}"
        );
    }
}

/// The guide the daemon serves and the guide a human reads are one text: the
/// docs copy is `assets/registry-guide.md` verbatim, so the served copy cannot
/// drift from the published one (map ticket 08).
#[test]
fn service_discovery_doc_publishes_the_served_guide_verbatim() {
    assert!(
        SERVICE_DISCOVERY_MD.contains(REGISTRY_GUIDE_MD.trim_end()),
        "docs/service-discovery.md must contain crates/cang/assets/registry-guide.md verbatim; \
         the daemon serves that asset at GET /v1/guide"
    );
}

/// The registry's own seccomp policy has to reach the package: the VM-worker
/// default traps `accept4`, so a daemon that cannot find this file fails closed
/// at the first accept.
#[test]
fn both_package_recipes_install_the_registry_seccomp_policy() {
    for (name, source) in [
        ("cang-rust.nix", CANG_RUST_NIX),
        ("cang-prebuilt.nix", CANG_PREBUILT_NIX),
    ] {
        assert!(
            source.contains("share/cang/seccomp/registry.json"),
            "{name} must install the registry seccomp policy beside the other two"
        );
    }
}

/// The two variables the guide tells a guest to read are the two cang sets.
#[test]
fn the_guide_variables_are_the_ones_cang_sets() {
    for (variable, constant) in [
        ("CANG_REGISTRY_ADDR", "GUEST_REGISTRY_ADDR_ENV"),
        ("CANG_REGISTRY_TOKEN", "GUEST_REGISTRY_TOKEN_ENV"),
    ] {
        assert!(
            EXECUTOR_RS.contains(&format!("{constant}: &str = \"{variable}\"")),
            "model.rs must define {constant} as {variable}"
        );
        assert!(
            REGISTRY_GUIDE_MD.contains(&format!("${variable}")),
            "the served guide must tell a client to read ${variable}"
        );
    }
}

/// A TSI guest has no IP stack surface, and the docs say so where a user will
/// meet it. The token the code keys on and the mode's limits are pinned here so
/// the prose cannot drift from the guest's behaviour.
#[test]
fn the_tsi_limits_are_documented_and_match_the_guest_code() {
    assert!(
        GUEST_LOOPBACK_RS.contains("token == \"tsi_hijack\""),
        "the guest must detect TSI exactly as libkrun's init does"
    );
    assert!(
        GUEST_ENTRY_RS.contains("ensure_loopback_ipv4_in_network_mode"),
        "the guest entry must ask the helper about the network mode"
    );
    for (name, source) in [
        ("docs/networking.md", NETWORKING_MD),
        ("docs/diagnostics.md", DIAGNOSTICS_MD),
    ] {
        assert!(
            source.contains("tsi_hijack"),
            "{name} must name the token the guest keys on"
        );
    }
    assert!(
        NETWORKING_MD.contains("What a TSI guest does not have"),
        "docs/networking.md must carry the section listing the mode's limits"
    );
    assert!(
        NETWORKING_MD.contains("ENODEV"),
        "the mode's outbound TCP limit is a measurement, not a guess: say ENODEV"
    );
}

/// The registry's guest side is one outbound request, which TSI cannot carry -
/// the one page a user reads before wiring a service must say so.
#[test]
fn service_discovery_says_which_network_mode_it_needs() {
    assert!(SERVICE_DISCOVERY_MD.contains("## Network mode"));
    assert!(
        SERVICE_DISCOVERY_MD.contains("--tsi") && SERVICE_DISCOVERY_MD.contains("ENODEV"),
        "docs/service-discovery.md must name the mode that cannot reach the registry"
    );
}

/// The registry's live gate has to stay armed. A release that ships a changed
/// registry surface without running `tools/registry-cang-smoke` is the failure
/// this pins against: the unit suite cannot see the address a guest dials.
#[test]
fn the_release_driver_arms_the_registry_smoke() {
    let release = include_str!("../../../scripts/cang-release.sh");
    assert!(
        release.contains("tools/registry-cang-smoke/registry-smoke.sh"),
        "scripts/cang-release.sh must run the registry smoke"
    );
    for path in [
        "crates/cang/src/runtime/registry",
        "crates/cang/assets/registry-guide.md",
        "crates/cang/assets/seccomp/registry.json",
        "tools/registry-cang-smoke",
    ] {
        assert!(
            release.contains(path),
            "the registry smoke's trigger list must include {path}"
        );
    }
    assert!(
        release.contains("CANG_RELEASE_SKIP_REGISTRY_SMOKE"),
        "a smoke that cannot be acknowledged is a smoke that gets deleted"
    );
    // The tool owns its own record: an arms table in its README, so a later
    // session can tell which arms gate which behaviour without reading the script.
    let readme = include_str!("../../../tools/registry-cang-smoke/README.md");
    for arm in [
        "host-serve-running",
        "host-serve-owns-port",
        "host-token-accepted",
        "guest-address-is-advertised",
        "guest-does-not-see-foreign",
        "guest-lease-expires",
        "off-withholds-address",
    ] {
        assert!(
            readme.contains(arm),
            "the smoke README must list the {arm} arm"
        );
    }
}

/// The relay's console port name is one word in two crates that cannot see each
/// other: the host declares it (`WORKSPACE_RELAY_PORT_NAME`, handed to the pump
/// and to the guest's environment) and the pump's device announces it as the
/// port's name. A drift between them is not a compile error - the guest would
/// simply never find a port by that name - so the literal is pinned here.
#[test]
fn the_relay_port_name_is_one_word_in_both_halves() {
    let host = include_str!("../../../crates/cang/src/runtime/launch/config/model.rs");
    let pump = include_str!("../../../crates/cang-relay-pump/src/vhu_console.rs");
    let guest_env =
        include_str!("../../../crates/cang-guest-init/src/guest_init/components/env.rs");
    assert!(
        host.contains(
            "pub(crate) const WORKSPACE_RELAY_PORT_NAME: &str = \"cang-workspace-relay\";"
        ),
        "the host must declare the relay's console port name"
    );
    assert!(
        pump.contains("pub const PORT_NAME: &str = \"cang-workspace-relay\";"),
        "the pump's device must announce the same port name"
    );
    // The guest reads the name from the environment, so only the variable's own
    // spelling is pinned: the value is whatever the host passed.
    assert!(
        guest_env.contains("CANG_WORKSPACE_RELAY_PORT_NAME"),
        "the guest contract must name the port by name, not by vsock port number"
    );
}

/// The pump is a separate binary, so cang's command line and the pump's clap
/// surface can drift until a live launch says `unexpected argument`. Both halves
/// carry a test over the same list; this one pins that cang passes the name at
/// all, which is what the device needs to announce the port.
#[test]
fn cang_passes_the_relay_port_name_to_the_pump() {
    let relay = include_str!("../../../crates/cang/src/runtime/session/workspace_relay.rs");
    assert!(
        relay.contains(".arg(\"--port-name\")"),
        "cang must hand the console port name to the pump"
    );
    let pump = include_str!("../../../crates/cang-relay-pump/src/main.rs");
    assert!(
        pump.contains("#[arg(long, default_value = vhu_console::PORT_NAME)]"),
        "the pump must accept --port-name and default it to the device's constant"
    );
}
