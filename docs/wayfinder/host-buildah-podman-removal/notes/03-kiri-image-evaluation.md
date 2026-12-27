# `kiri-image` evaluation

**Date:** 2026-12-27
**Ticket:** What does `kiri-image` cover, and what would adopting it cost?
**Upstream pin:** `libracoder/kiri` commit
`3d37e029730b0d939c4f1ccd3620c447530bab40` (2026-12-27, `main`), shallow clone
inspected in scratch. This is a source/API review, not a cang build or live
pull/import test.

## 1. What the crate is

`crates/kiri-image` is a library crate (`#![deny(unsafe_code)]`) for host-side
OCI images. Public modules are declared in `crates/kiri-image/src/lib.rs`:
`archive`, `b64`, `cancel`, `compress`, `config`, `goflate`, `diffid`,
`jsonfile`, `layout`, `mirror`, `oci`, `reference`, `registry`, `roots`,
`storage`, `store`, `tags`.

It is a workspace member of `kiri` with `publish = false` and version `0.0.0`
(`Cargo.toml:6-11`). The repository is Apache-2.0. On Linux the crate uses
pure-Rust TLS/storage dependencies plus `libc`; macOS and Windows have their
own trust-store dependencies (`Cargo.toml`).

Main dependencies: `flate2` (zlib-rs), `kiri-proto` (no dependencies),
`kiri-zstd`, `redb 5`, `serde`/`serde_json`, `sha2 0.11`, `tar 0.4`, `ureq 3`
with `rustls-no-provider`, `rustls 0.23` with `ring`, `rustls-native-certs`,
`webpki-root-certs`, `ruzstd 0.9`, and `libc`. It does not depend on Kiri's
daemon, tokio, tonic, or `kiri-vmm`.

## 2. Capability versus the ticket 01 parity inventory

| Required host behaviour | `kiri-image` coverage | Evidence / gap |
|---|---|---|
| Parse/normalize image references | Covered | `reference.rs`; `pub use Reference`. |
| Registry pull, auth, mirrors, insecure registries, platform selection | Covered | `registry.rs:1058` `Client::new`, `:1279` `pull`, `:1294` `pull_with`, `:2294` `push`; `config.rs:197` `RegistryConfig`; `mirror.rs`; `roots.rs`. |
| Pull progress/cancellation and blob dedupe | Covered | `Progress`, `Cancel`, content-addressed `Store`; `store.rs`. |
| Content-addressed blob store with locking | Covered, with Kiri-specific state | `store.rs:410` `Store::open(root)`; layout `blobs/sha256`, `images.db` (redb), `images.lock`, `tmp/`, `layer-tars/`; `imagedb.rs`. |
| Digest verification / diff IDs | Covered | `store.rs:585` `blob_path`, `:611` `verified_blob_path`, `:819` `layer_tar`; `diffid.rs` `diff_id`, `check_image`, `checked_diff_ids`. |
| zstd and gzip layer media types | Covered | `kiri-zstd`; `compress.rs` (`ZstdFrames`, `is_plain_tar`, `outgoing`); `diffid.rs`. |
| Docker archive import (`dockerTools.buildLayeredImage`) | Source covers Docker `manifest.json` archives | `archive.rs:32` `load`, `load_with_platform`, `load_platforms`; header explicitly names Docker's format and buildx. Needs an actual `.#container` import test in ticket 06. |
| OCI layout import/export | Covered | `layout.rs:48` `import`, `export`, `import_name`; accepts OCI layout or Docker archive; streams and verifies blobs. |
| Save/export for host tooling | Covered | `archive::save`, `save_with_pack`, `layout::export`. |
| OCI process config (`env`, `cmd`, `entrypoint`, `working_dir`, `user`) | Covered into `RunConfig` | `store.rs:60` `RunConfig`; `oci.rs:236`; `archive::from_config`. Cang currently uses env/cmd/entrypoint/workdir, not `user`. |
| Image ID/local digest fields | Not Buildah-equivalent | Store records manifest/config/layer digests and names, not Buildah `FromImageID` or local builder rows. Ticket 06/07 must define what replaces `image_id` and `image_local_digest`. |
| Rootfs extraction, whiteouts, xattrs, ownership | **Not covered** | `kiri-image` stores blobs and writes uncompressed layer tars (`store.rs:819` `layer_tar`); it does not unpack a filesystem. Extraction is in the binary crate `crates/kiri-init/src/linux/layers.rs:887-1012` (`untar`, `untar_in`). |
| Kiri userns-aware extraction details | **Not exposed as a crate** | `layers.rs` handles OCI whiteouts, PAX xattrs, hardlinks, devices, and userns detection, but `crates/kiri-init/src/main.rs` is a binary (`mod linux`), not a library. |
| btrfs snapshot/cache/ownership rewrite | **Not covered** | Cang's `task`, `root_image`, and `nix_lower` behaviour remains cang-owned. |
| Host `/nix` overlay | **Not covered** | Cang's `nix_overlay.rs` remains cang-owned. |
| Registry config source | Covered through process-global hooks | `registry.rs:499-503` `CONFIG_SOURCE` (`OnceLock`) and `set_config_source`; `Client::new` reads it; `Client::with_config` overrides config. Proxy has a separate `PROXY_SOURCE` (`:482-486`). Cang must initialize these once and map its own config/auth. |
| Credentials | Covered | `registry.rs:250` `Credentials`, `:435` `from_header`, `Client::with_credentials` at `:1225`. Cang must supply its own credential lookup; `kiri-image` does not know Buildah's config. |
| Store root selection | Explicit root is available | `Store::open(root)` (`store.rs:410`); `default_root` reads `KIRI_DATA_DIR` or Kiri's `~/.local/share/kiri` (`:389-408`). Cang should pass its own state root and never use `default_root`. |

## 3. Layer extraction cost

`kiri-image` can produce the uncompressed tar for a compressed layer and verify
its diff ID through `Store::layer_tar(digest, diff_id, unpack)` (`store.rs:819`).
Cang still needs a directory extractor that matches the required behaviour:

- OCI whiteout translation (`.wh.name` and opaque directories) into the form
  the host overlay/btrfs path needs;
- regular files, symlinks, hardlinks, directory metadata, mtimes;
- PAX xattrs, file capabilities, and the `trusted.*`/`user.*` choice in a
  user namespace;
- device/fifo handling and the userns rule;
- ownership rewrite (uid/gid 0 -> 1) and `/nix/store` gid 30000/mode 1775
  from ticket 01.

`kiri-init`'s `untar_in` is the closest reference implementation. It is
Apache-2.0 and could be ported with attribution, or upstream could expose it as
a library. Porting it is not a one-line dependency: it depends on Kiri's
`inroot`, `sys`, `tarnum`, and `kiri_proto` helpers, and its tests use Kiri's
scratch fixtures. A small in-tree extractor using the workspace `tar` crate
would also need those tests. Ticket 02 must first prove the keep-id namespace
supports the required whiteout/xattr/overlay operations.

## 4. Operational and maintenance costs

- **Not published:** pinning a commit in the `kiri` monorepo or vendoring is
  required. Cargo can path/git-depend on `kiri-image`, but it also pulls
  `kiri-proto` and `kiri-zstd` from the same workspace. API stability is not a
  published-crate contract; version is `0.0.0`.
- **Source size:** the crate is substantial (`registry.rs` 335 KB, `imagedb.rs`
  212 KB, `store.rs` 179 KB, `archive.rs` 101 KB; 330+ in-file tests by
  `#[test]` count). That is more code than a minimal cang-only client, but it
  carries registry, archive, locking, and error-handling coverage.
- **Global config hooks:** `CONFIG_SOURCE` and `PROXY_SOURCE` are process
  `OnceLock`s. A second initialization is ignored. Cang must set them before
  any `Client::new` and avoid conflicts with other users of the crate in the
  same process. `Client::with_config`/`with_credentials` are explicit
  alternatives for client construction.
- **State format:** the store uses `redb` (`images.db`) and a lock file; cang's
  existing cache is digest-keyed directories with a `metadata` file and btrfs
  snapshots. Cang can use a separate `Store` root and keep its own btrfs cache
  metadata, or migrate cache layout. Ticket 06 decides.
- **No engine:** `kiri-image` is the host image client only. It does not solve
  extraction, ownership, snapshots, `/nix`, or guest container tooling.
- **License/notice:** Apache-2.0. If source is ported, keep the notice and
  attribute Kiri; if used as a git/path dependency, preserve the license file
  in the distribution.

## 5. Comparison with a small in-tree client

| Criterion | `kiri-image` | Small in-tree client |
|---|---|---|
| Registry auth/TLS/mirrors/insecure/proxy | Implemented and tested upstream | Must build and test; nontrivial protocol and trust-store work |
| Archive import/export | Docker + OCI layout, streaming, verified | Must implement or shell out; no shell-out desired |
| Blob store/locking/atomic ingest | redb + locks + verification | Must build; risk of partial/corrupt state |
| Layer extraction | Missing either way | Missing either way |
| Dependency/API stability | Unpublished `0.0.0`, larger surface | Cang-owned, smaller surface |
| Pin/vendor overhead | One pinned workspace subtree/crate | None beyond existing deps |
| Fit with cang cache/btrfs | Needs adapter around `Store` | Can fit cache layout directly |

The evaluation supports a **hybrid** recommendation: adopt `kiri-image` for
registry references, pull/push, blob verification, and archive/OCI-layout
import, and own the layer extraction, ownership, cache, and btrfs/overlay path
in cang. If ticket 06 values a smaller dependency surface more than registry
coverage, a small in-tree client is the alternative, but it must reimplement
the registry/auth and verified-archive behaviour above.

## 6. What this evaluation does not establish

- No cang build against the pinned commit was run; dependency resolution and
  compile time are unmeasured.
- No live pull from GHCR or private registry, no mirror/insecure test, and no
  `.#container` archive import was run.
- No extraction parity test was run; ticket 02 is the gate for namespace and
  filesystem behaviour.
- No license-notice distribution review was done beyond identifying Apache-2.0.
