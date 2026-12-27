//! The farm image: what it is keyed by, where it lives, and how one is built.
//!
//! # Identity, cache and reuse
//!
//! The image is keyed by the *image identity* (the OCI digest, in the same
//! path-safe `sha256-<hex>` form the image cache entry and the `/nix` overlay
//! generation use), so a cached image is reused across launches and a different
//! digest builds its own. It lives beside the `/nix` lower:
//!
//! ```text
//! <state>/cang/microvm/images/btrfs-snapshots/root-images/<digest_key>.raw
//! ```
//!
//! Building it is `mkfs.btrfs --rootdir --reflink --shrink` ([`mkfs_args`]), the
//! same recipe the `/nix` lower uses: the image is populated without being
//! mounted and the file data is cloned rather than copied, and `mkfs.btrfs` is
//! judged by exit status alone (it prints one harmless `ERROR: zoned: unable to
//! stat` line for every non-zoned target and still exits 0).
//!
//! `--rootdir` populates an *existing* tree, so the farm is staged first: one
//! `cp -a --reflink=auto` of the selected top-level entries into
//! `<identity>.staging-<pid>/` beside the image ([`staging_copy_args`]), then
//! `mkfs.btrfs` over that directory, then the staging tree is removed.
//!
//! # Why the copy, and its removal, run inside the storage namespace
//!
//! The image's rootfs belongs to the keep-id namespace's own uids. Measured on this
//! host (one image generation, 22 top-level entries, 17 MB):
//!
//! - The copy *can* run from the host process: the cached rootfs is world-readable
//!   and `cp -a --reflink=auto` completes with no error at all. It then silently
//!   drops every uid/gid, because a non-root `cp` may not `chown` - every staged
//!   entry comes out as the invoking user.
//! - Inside cang's keep-id namespace the same copy keeps the tree exactly: the staged
//!   `/bin` is still owned by the storage's uid, and `mkfs.btrfs --rootdir` records
//!   it (`mode 100640 uid 5 gid 6` in the image for a source file staged as
//!   `5:6 640`, read back with `btrfs inspect-internal dump-tree`).
//!
//! So the copy runs inside the namespace, and so does the removal: the staged tree
//! keeps those uids, and a plain `rm -rf` from the host refuses every directory
//! they own (`EACCES` on the first one). That is why
//! [`RootImageBuilder::remove_staging`] exists rather than the caller unlinking a
//! tree it cannot unlink - and why only the builder can do it.
//!
//! A rebuild is atomic and never lands under a name a live guest may be reading:
//! the image is built as `<identity>.raw.tmp`, validated, then `rename`d over the
//! stale name, exactly as the `/nix` lower does, and [`ImageLock`] is held shared
//! for the launch's life and exclusive around a rebuild.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};

use crate::guest::{LABEL, MOUNTED_ENTRIES};
use crate::mode::{OPT_OUT_FLAG, RootMode};
use crate::validate::validate_image;

/// The cache directory's own name: a sibling of the digest-keyed image cache
/// entries and of the `/nix` lower.
pub const DIR_NAME: &str = "root-images";
/// What [`ImageLock`] calls the image it holds, in its messages.
const LOCK_SUBJECT: &str = "block root";
const RAW_SUFFIX: &str = "raw";
const STATE_SUFFIX: &str = "state";
const STAGING_SUFFIX: &str = "staging";
const ROOTFS_DIR: &str = "rootfs";
const STATE_IDENTITY_KEY: &str = "identity";
const STATE_LABEL_KEY: &str = "label";
const STATE_ENTRIES_KEY: &str = "entries";
const STATE_BUILT_AT_KEY: &str = "built_at";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootImageStatus {
    Built,
    Reused,
}

impl RootImageStatus {
    /// The value a launch's profile row carries for this image.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Reused => "reused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootImageDisk {
    pub path: PathBuf,
    pub label: String,
    /// The image identity the file is keyed by (the OCI digest, path-safe).
    pub identity: String,
    /// How many top-level entries were farmed into it.
    pub entries: usize,
    pub status: RootImageStatus,
}

/// One launch's root image, with the hold that stops it being rebuilt underneath
/// a live guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootImage {
    disk: RootImageDisk,
    _lock: ImageLock,
}

impl RootImage {
    pub fn disk(&self) -> &RootImageDisk {
        &self.disk
    }
}

/// The launch's hold on one image, released when the launch ends.
///
/// A rebuild renames a fresh image over the old name, and the two sides of that
/// only stay consistent while nobody is reading the file it replaces: with two
/// launches sharing one state root - two smoke arms, two agent sessions, a
/// benchmark beside a manual run - the second launch's rebuild ran while the
/// first VM had the image attached, and the guest's btrfs then read blocks that
/// belonged to the other image (`csum failed`, `SIGBUS` on page-in, chromium
/// dying before it can log). Every launch therefore holds the image *shared* for
/// as long as the VM can read it, and only a rebuild takes it *exclusive*.
///
/// The lock is the file lock std's [`std::fs::File`] carries (advisory,
/// whole-file, taken without blocking and released when the last handle is
/// dropped), which is the same discipline the `/nix` lower's hold uses.
#[derive(Clone)]
pub struct ImageLock {
    file: std::sync::Arc<std::fs::File>,
}

impl ImageLock {
    fn acquire_for(path: &Path, exclusive: bool, subject: &str) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed to open the {subject} lock '{}'", path.display()))?;
        let held = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match held {
            Ok(()) => Ok(Self {
                file: std::sync::Arc::new(file),
            }),
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "another cang launch is using the {subject} image '{}' (state root '{}'): concurrent launches must not rebuild an image a live VM is reading - give each one its own [state] location",
                path.display(),
                path.parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
            Err(std::fs::TryLockError::Error(err)) => Err(err).with_context(|| {
                format!("failed to lock the {subject} image '{}'", path.display())
            }),
        }
    }
}

impl std::fmt::Debug for ImageLock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ImageLock")
    }
}

impl PartialEq for ImageLock {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.file, &other.file)
    }
}

impl Eq for ImageLock {}

/// The image builder, split out so the decisions (identity, staging, reuse,
/// rename, state) can be tested without running `cp` or `mkfs.btrfs`.
///
/// The crate decides *what* an image is and *when* one is built; running `cp`
/// and `mkfs.btrfs` inside cang's keep-id namespace is the host's, because
/// only the caller knows where its own tools come from.
pub trait RootImageBuilder {
    /// Stage `entries` of `source_rootfs` into `staging` and write a btrfs image
    /// holding that tree at `tmp_image`.
    fn build_image(
        &self,
        source_rootfs: &Path,
        entries: &[String],
        staging: &Path,
        tmp_image: &Path,
        label: &str,
    ) -> Result<()>;

    /// Remove a staging tree, before a build and after one.
    ///
    /// The builder removes it rather than the caller because the staged tree keeps
    /// the image's own ownership: from the host process the removal fails with
    /// `EACCES` on the first directory one of those uids owns (measured: a plain
    /// `rm -rf` of a staged `/share/fish/functions` refuses every file in it). The
    /// caller only decides *when* it is removed, so a test can assert that.
    ///
    /// A failure is never fatal ([`clear_staging`] discards it, because cleaning
    /// up after a build must not fail a launch), so the builder is the one that
    /// reports what it could not remove.
    fn remove_staging(&self, staging: &Path) -> Result<()>;
}

/// Entry point for a launch's guest root.
///
/// `mode` is the launch's own decision (`--no-block-root` or `[root] block =
/// false` turn it off); [`RootMode::VirtioFs`] means the launch keeps the
/// host-composed virtio-fs root and builds nothing, so the answer is
/// `Ok(None)`. Every other failure is a refusal: a launch that wanted a block
/// root does not get a share root instead.
///
/// `source_rootfs` is the image's own materialised rootfs, and `identity` the
/// digest key of the image cache entry it came from: the farm's source and its
/// cache path therefore come from the image the launch already materialised - no
/// second materialisation.
pub fn prepare_root_with(
    mode: RootMode,
    source_rootfs: &Path,
    identity: &str,
    builder: &impl RootImageBuilder,
) -> Result<Option<RootImage>> {
    if !mode.is_block() {
        return Ok(None);
    }
    if !source_rootfs.is_dir() {
        return Err(refusal(format!(
            "the image's rootfs '{}' is missing, so there is no farm to build",
            source_rootfs.display()
        )));
    }
    let entries = farm_entries(source_rootfs).map_err(|err| refusal(format!("{err:#}")))?;
    if entries.is_empty() {
        return Err(refusal(format!(
            "the image's rootfs '{}' holds nothing to farm (only the mounted entries, or no entries at all)",
            source_rootfs.display()
        )));
    }
    let identity = image_identity(identity).map_err(|err| refusal(format!("{err:#}")))?;
    let (disk, lock) = ensure_image_with_builder(source_rootfs, identity, &entries, builder)
        .map_err(|err| refusal(format!("{err:#}")))?;
    // The image about to be attached is validated, not the image that was once
    // built: a cached file that was damaged since is refused by name here rather
    // than mounted inside the guest, past the pivot, with an error that names
    // neither the file nor the problem.
    validate_image(&disk.path).map_err(|err| refusal(format!("{err:#}")))?;
    Ok(Some(RootImage { disk, _lock: lock }))
}

/// The cache path's own name for the identity, or a refusal.
///
/// A digest key is host-controlled text used as a file name, so it is accepted
/// only as a plain single path segment.
fn image_identity(digest_key: &str) -> Result<&str> {
    let single_segment = !digest_key.is_empty()
        && digest_key != "."
        && digest_key != ".."
        && !digest_key.contains('/')
        && !digest_key.contains('\\')
        && !digest_key.contains('\0');
    if !single_segment {
        bail!("image identity '{digest_key}' is not a single path segment");
    }
    Ok(digest_key)
}

/// Ensure `<root-images>/<identity>.raw` exists, reusing a complete pair of image
/// and state file and rebuilding anything else.
pub fn ensure_image_with_builder(
    source_rootfs: &Path,
    identity: &str,
    entries: &[String],
    builder: &impl RootImageBuilder,
) -> Result<(RootImageDisk, ImageLock)> {
    let dir = root_images_dir(source_rootfs)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create '{}'", dir.display()))?;
    let image = dir.join(format!("{identity}.{RAW_SUFFIX}"));
    let state = dir.join(format!("{identity}.{STATE_SUFFIX}"));
    let lock_path = dir.join(format!("{identity}.{RAW_SUFFIX}.lock"));

    // Shared when the image is already usable, so any number of launches can
    // attach it at once; exclusive around a rebuild, so a rebuild never runs
    // while another launch is reading the file it replaces.
    if complete(&image, &state, identity) {
        let lock = ImageLock::acquire_for(&lock_path, false, LOCK_SUBJECT)?;
        if complete(&image, &state, identity) {
            return Ok((
                RootImageDisk {
                    path: image,
                    label: LABEL.to_owned(),
                    identity: identity.to_owned(),
                    entries: entries.len(),
                    status: RootImageStatus::Reused,
                },
                lock,
            ));
        }
    }

    let exclusive = ImageLock::acquire_for(&lock_path, true, LOCK_SUBJECT)?;

    let tmp = dir.join(format!("{identity}.{RAW_SUFFIX}.tmp"));
    let staging = dir.join(format!(
        "{identity}.{STAGING_SUFFIX}-{}",
        std::process::id()
    ));
    remove_if_present(&tmp)?;
    // A staging tree a killed build left behind is cleared first; a tree that
    // cannot be cleared only costs a re-copy, never the launch.
    clear_staging(builder, &staging);
    let built = builder.build_image(source_rootfs, entries, &staging, &tmp, LABEL);
    // The staging tree is never kept, on either path: it is a copy of the farm,
    // not state anything reads later.
    clear_staging(builder, &staging);
    if let Err(err) = built {
        remove_if_present(&tmp).ok();
        return Err(err).with_context(|| {
            format!(
                "failed to build the guest root image '{}' from '{}'",
                image.display(),
                source_rootfs.display()
            )
        });
    }
    let bytes = std::fs::metadata(&tmp)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if bytes == 0 {
        remove_if_present(&tmp).ok();
        bail!(
            "mkfs.btrfs reported success but produced no guest root image at '{}'",
            tmp.display()
        );
    }
    // Validated *before* it is installed: an image that fails this must never
    // land under the name every later launch reuses.
    if let Err(err) = validate_image(&tmp) {
        remove_if_present(&tmp).ok();
        return Err(err).with_context(|| {
            format!(
                "the guest root image built at '{}' is not usable",
                tmp.display()
            )
        });
    }
    // Renaming over a stale image is atomic on one filesystem, so a launch that
    // fails halfway never leaves a half-written image under the reused name.
    std::fs::rename(&tmp, &image).with_context(|| {
        format!(
            "failed to install the guest root image '{}'",
            image.display()
        )
    })?;
    write_state(&state, identity, entries.len())?;

    Ok((
        RootImageDisk {
            path: image,
            label: LABEL.to_owned(),
            identity: identity.to_owned(),
            entries: entries.len(),
            status: RootImageStatus::Built,
        },
        // The freshly built image stays held for the launch: this lock carries
        // the exclusive hold taken above, so it is handed over.
        exclusive,
    ))
}

/// `<...>/btrfs-snapshots/root-images`, from the image's own `.../rootfs`.
fn root_images_dir(rootfs: &Path) -> Result<PathBuf> {
    if rootfs.file_name() != Some(std::ffi::OsStr::new(ROOTFS_DIR)) {
        bail!(
            "image rootfs '{}' is not a '{}' directory",
            rootfs.display(),
            ROOTFS_DIR
        );
    }
    let entry = rootfs.parent().ok_or_else(|| {
        anyhow!(
            "image rootfs '{}' has no digest-keyed cache entry directory",
            rootfs.display()
        )
    })?;
    let snapshots = entry.parent().ok_or_else(|| {
        anyhow!(
            "image cache entry '{}' has no btrfs-snapshots directory",
            entry.display()
        )
    })?;
    Ok(snapshots.join(DIR_NAME))
}

/// An image is reusable when the file is there and the state file next to it
/// names the same identity: an image from another digest is rebuilt.
fn complete(image: &Path, state: &Path, identity: &str) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(image) else {
        return false;
    };
    if !metadata.file_type().is_file() || metadata.len() == 0 {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(state) else {
        return false;
    };
    text.lines()
        .filter_map(|line| line.split_once('='))
        .any(|(key, value)| key == STATE_IDENTITY_KEY && value == identity)
}

fn write_state(path: &Path, identity: &str, entries: usize) -> Result<()> {
    let built_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let text = format!(
        "{STATE_IDENTITY_KEY}={identity}\n{STATE_LABEL_KEY}={LABEL}\n{STATE_ENTRIES_KEY}={entries}\n{STATE_BUILT_AT_KEY}={built_at}\n"
    );
    std::fs::write(path, text).with_context(|| format!("failed to write '{}'", path.display()))
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to remove '{}'", path.display())),
    }
}

/// Clear a staging tree before and after a build, and never fail the launch over
/// it: the tree is a copy of the farm, so a tree that survives only costs the
/// next build a re-copy.
///
/// The failure itself is the builder's to report - it is the side that knows why
/// its own `rm` did not run.
fn clear_staging(builder: &impl RootImageBuilder, staging: &Path) {
    let _ = builder.remove_staging(staging);
}

/// The farm: every top-level entry of `rootfs` except the entries that stay
/// mounts, sorted so two listings of one tree stage in the same order.
fn farm_entries(rootfs: &Path) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(rootfs)
        .with_context(|| format!("failed to list '{}'", rootfs.display()))?
    {
        let entry = entry.with_context(|| {
            format!(
                "failed to read an entry of the image rootfs '{}'",
                rootfs.display()
            )
        })?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            anyhow!(
                "image rootfs entry '{}' is not valid UTF-8",
                entry.path().display()
            )
        })?;
        if MOUNTED_ENTRIES.contains(&name) {
            continue;
        }
        entries.push(name.to_owned());
    }
    entries.sort();
    Ok(entries)
}

/// `cp -a --reflink=auto -- <rootfs>/<entry>... <staging>`.
///
/// One invocation for every farmed entry: the operand list *is* the farm, so the
/// exclusion of the mounted entries is visible in the argv (and asserted on its
/// own). `--reflink=auto` clones the file data where the staging directory is on
/// the source's own filesystem and falls back to a copy where it is not.
pub fn staging_copy_args(source_rootfs: &Path, entries: &[String], staging: &Path) -> Vec<String> {
    let mut args = vec![
        "-a".to_owned(),
        "--reflink=auto".to_owned(),
        "--".to_owned(),
    ];
    for entry in entries {
        args.push(source_rootfs.join(entry).display().to_string());
    }
    args.push(staging.display().to_string());
    args
}

/// `mkfs.btrfs -q -L <label> --rootdir=<staging> --reflink --shrink <image>`.
///
/// Split out so the argument vector is asserted on its own: `--rootdir` takes the
/// source as one `=`-joined operand, and the image is the last positional. The
/// recipe is shared with the `/nix` lower's image, which is why it takes the
/// source and the label rather than reading either from this module.
pub fn mkfs_args(source_rootfs: &Path, tmp_image: &Path, label: &str) -> Vec<String> {
    vec![
        "-q".to_owned(),
        "-L".to_owned(),
        label.to_owned(),
        format!("--rootdir={}", source_rootfs.display()),
        "--reflink".to_owned(),
        "--shrink".to_owned(),
        tmp_image.display().to_string(),
    ]
}

/// The one refusal shape: what failed, and the way out.
fn refusal(detail: String) -> anyhow::Error {
    anyhow!(
        "cang could not compose the guest root on a read-only block image: {detail}; pass {OPT_OUT_FLAG} to boot the old virtio-fs root instead"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        ENTRY_BYTES, FakeBuilder, IDENTITY, InvalidImageBuilder, cache_rootfs, image_cache_dir,
    };
    use std::fs;

    /// `--no-block-root` is the whole opt-out: no image, no cache directory, and
    /// no refusal to explain away.
    #[test]
    fn the_opt_out_builds_nothing_and_refuses_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin", "etc"]);
        let builder = FakeBuilder::default();

        let image = prepare_root_with(RootMode::VirtioFs, &rootfs, IDENTITY, &builder)
            .expect("the opt-out is a decision, not a failure");

        assert!(image.is_none());
        assert_eq!(builder.call_count(), 0);
        assert!(
            !image_cache_dir(&temp).exists(),
            "the opt-out creates no cache directory either"
        );
    }

    #[test]
    fn a_complete_image_is_reused_without_running_the_builder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin", "etc"]);
        let builder = FakeBuilder::default();

        let first = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .expect("build")
            .expect("a block root");
        assert_eq!(first.disk().status, RootImageStatus::Built);
        assert_eq!(first.disk().entries, 2);
        assert_eq!(first.disk().label, LABEL);
        assert_eq!(first.disk().identity, IDENTITY);
        assert_eq!(
            first.disk().path,
            image_cache_dir(&temp).join("sha256-feedface.raw")
        );
        assert_eq!(builder.call_count(), 1);
        // The image is built from the image's own rootfs, into a temporary name.
        let call = builder.calls.borrow()[0].clone();
        assert_eq!(call.source, rootfs);
        assert_eq!(call.label, LABEL);
        assert_eq!(call.tmp, first.disk().path.with_extension("raw.tmp"));
        assert!(!call.tmp.exists(), "the temporary name never survives");
        assert!(
            !call.staging.exists(),
            "the staging tree is removed once the image is built"
        );
        assert_eq!(
            builder.removal_count(),
            2,
            "the staging tree is cleared before the build and again after it"
        );
        assert_eq!(
            builder.removals.borrow()[0],
            call.staging,
            "both removals name the same staging tree"
        );

        // The launch's hold ends with its VM.
        let built_path = first.disk().path.clone();
        drop(first);
        let second = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .expect("reuse")
            .expect("a block root");

        assert_eq!(second.disk().status, RootImageStatus::Reused);
        assert_eq!(second.disk().path, built_path);
        assert_eq!(second.disk().status.as_str(), "reused");
        assert_eq!(builder.call_count(), 1, "a complete pair is never rebuilt");
    }

    /// A rebuild goes through `<identity>.raw.tmp` and one `rename`, so a launch
    /// that fails halfway never leaves a half-written image under the reused name.
    #[test]
    fn a_rebuild_builds_into_a_temporary_name_and_renames_it_into_place() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin", "etc"]);
        let builder = FakeBuilder::default();
        let entries = farm_entries(&rootfs).expect("farm");

        let (disk, lock) =
            ensure_image_with_builder(&rootfs, IDENTITY, &entries, &builder).expect("build");

        let call = builder.calls.borrow()[0].clone();
        assert_eq!(call.tmp, disk.path.with_extension("raw.tmp"));
        assert_eq!(
            call.staging,
            image_cache_dir(&temp).join(format!(
                "sha256-feedface.{STAGING_SUFFIX}-{}",
                std::process::id()
            ))
        );
        assert!(
            disk.path.is_file(),
            "the image is installed under its own name"
        );
        assert!(!call.tmp.exists());
        let state = fs::read_to_string(image_cache_dir(&temp).join("sha256-feedface.state"))
            .expect("state file");
        assert!(
            state.contains("identity=sha256-feedface") && state.contains("entries=2"),
            "the state file records the identity and the farm it holds: {state}"
        );

        // The launch's hold ends with its VM, and only then may a rebuild take the
        // image exclusively.
        drop(lock);
        // A stale state file that names another identity is rebuilt, not reused.
        fs::write(
            image_cache_dir(&temp).join("sha256-feedface.state"),
            "identity=another-image\n",
        )
        .expect("stale state");
        let (rebuilt, _rebuilt_lock) =
            ensure_image_with_builder(&rootfs, IDENTITY, &entries, &builder).expect("rebuild");
        assert_eq!(rebuilt.status, RootImageStatus::Built);
        assert_eq!(builder.call_count(), 2);
        let state = fs::read_to_string(image_cache_dir(&temp).join("sha256-feedface.state"))
            .expect("rewritten state");
        assert!(
            state.contains("identity=sha256-feedface"),
            "the state file is rewritten for the rebuilt image: {state}"
        );
    }

    /// A build that fails leaves no partial image behind, and the refusal names
    /// the way out: this is the "no silent fallback" half of the decision.
    #[test]
    fn a_failed_build_leaves_no_temp_image_and_names_the_opt_out() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin", "etc"]);
        let builder = FakeBuilder::failing();

        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .map(|_| ())
            .expect_err("a failed build is a refusal");
        let message = format!("{err:#}");

        assert!(
            message.contains("failed to build the guest root image"),
            "{message}"
        );
        assert!(
            message.contains("cp failed with exit status: 1"),
            "the cause is carried through: {message}"
        );
        assert!(
            message.contains(OPT_OUT_FLAG),
            "the refusal names the way out: {message}"
        );
        assert_eq!(builder.call_count(), 1);
        assert_eq!(
            builder.removal_count(),
            2,
            "a failed build still clears its staging tree"
        );
        let leftovers: Vec<String> = fs::read_dir(image_cache_dir(&temp))
            .expect("the cache directory is still there")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed build leaves no partial image and no staging tree, found {leftovers:?}"
        );
    }

    /// An image that was written and does not validate is refused before it is
    /// installed: an unusable file must never land under the name every later
    /// launch reuses.
    #[test]
    fn an_image_that_does_not_validate_is_never_installed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin"]);

        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &InvalidImageBuilder)
            .map(|_| ())
            .expect_err("an unvalidatable image is a refusal");
        let message = format!("{err:#}");

        assert!(
            message.contains("the guest root image built at"),
            "{message}"
        );
        assert!(message.contains(OPT_OUT_FLAG), "{message}");
        assert!(
            !image_cache_dir(&temp).join("sha256-feedface.raw").exists(),
            "nothing is installed under the reusable name"
        );
    }

    /// The staging copy farms every top-level entry except the ones that stay
    /// mounts, in one `cp -a --reflink=auto` whose operands *are* the farm.
    #[test]
    fn the_staging_copy_excludes_the_entries_that_stay_mounts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin", "etc", "usr", "var"]);

        let entries = farm_entries(&rootfs).expect("farm");
        assert_eq!(entries, vec!["bin", "etc", "usr", "var"]);
        assert!(!entries.iter().any(|entry| entry == "nix"), "{entries:?}");
        assert!(
            !entries.iter().any(|entry| entry == "workspace"),
            "{entries:?}"
        );

        // The builder is handed exactly that list...
        let builder = FakeBuilder::default();
        prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .expect("build")
            .expect("a block root");
        assert_eq!(builder.calls.borrow()[0].entries, entries);

        // ...and the argv carries no operand for a mounted entry.
        let args = staging_copy_args(
            &rootfs,
            &entries,
            Path::new("/state/btrfs-snapshots/root-images/sha256-x.staging-7"),
        );
        assert_eq!(
            args,
            vec![
                "-a".to_owned(),
                "--reflink=auto".to_owned(),
                "--".to_owned(),
                rootfs.join("bin").display().to_string(),
                rootfs.join("etc").display().to_string(),
                rootfs.join("usr").display().to_string(),
                rootfs.join("var").display().to_string(),
                "/state/btrfs-snapshots/root-images/sha256-x.staging-7".to_owned(),
            ]
        );
        assert!(
            !args.iter().any(|arg| arg.ends_with("/nix")),
            "the store stays a mount: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.ends_with("/workspace")),
            "the workspace stays a mount: {args:?}"
        );
    }

    /// The image is populated with the same recipe as the `/nix` lower; only the
    /// source (the staging tree) and the label differ.
    #[test]
    fn the_mkfs_argument_vector_is_the_nix_lower_recipe() {
        assert_eq!(
            mkfs_args(
                Path::new("/state/btrfs-snapshots/root-images/sha256-x.staging-7"),
                Path::new("/state/btrfs-snapshots/root-images/sha256-x.raw.tmp"),
                LABEL
            ),
            vec![
                "-q".to_owned(),
                "-L".to_owned(),
                "CANG_ROOT".to_owned(),
                "--rootdir=/state/btrfs-snapshots/root-images/sha256-x.staging-7".to_owned(),
                "--reflink".to_owned(),
                "--shrink".to_owned(),
                "/state/btrfs-snapshots/root-images/sha256-x.raw.tmp".to_owned(),
            ]
        );
    }

    /// A cached image damaged since it was built is refused by name, not attached:
    /// the guest would otherwise fail somewhere past the pivot.
    #[test]
    fn a_damaged_cached_image_is_refused_by_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin", "etc"]);
        let dir = image_cache_dir(&temp);
        fs::create_dir_all(&dir).expect("cache directory");
        fs::write(dir.join("sha256-feedface.raw"), b"not a btrfs image").expect("damaged image");
        fs::write(
            dir.join("sha256-feedface.state"),
            "identity=sha256-feedface\n",
        )
        .expect("state file");
        let builder = FakeBuilder::default();

        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .map(|_| ())
            .expect_err("a damaged cached image is a refusal");
        let message = format!("{err:#}");

        assert!(
            message.contains("too small to hold a btrfs superblock"),
            "{message}"
        );
        assert!(message.contains(OPT_OUT_FLAG), "{message}");
        assert_eq!(
            builder.call_count(),
            0,
            "the refusal does not silently rebuild over the file it could not validate"
        );

        // The same refusal for a file whose size is right and whose magic is not.
        fs::write(dir.join("sha256-feedface.raw"), vec![0u8; ENTRY_BYTES])
            .expect("bad magic image");
        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .map(|_| ())
            .expect_err("a bad superblock magic is a refusal");
        assert!(
            format!("{err:#}").contains("is not a btrfs filesystem"),
            "{err:#}"
        );
    }

    /// A builder that reports success and writes nothing is a refusal, not an
    /// empty image under a reusable name.
    #[test]
    fn an_image_that_was_never_written_is_a_refusal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin"]);
        let builder = FakeBuilder::writing(0);

        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .map(|_| ())
            .expect_err("no image is a refusal");

        assert!(
            format!("{err:#}").contains("produced no guest root image"),
            "{err:#}"
        );
        assert!(
            !image_cache_dir(&temp).join("sha256-feedface.raw").exists(),
            "nothing is installed under the reusable name"
        );
    }

    /// A rootfs with nothing to farm (the degenerate image the arms exercise) is
    /// refused before anything is built.
    #[test]
    fn a_rootfs_with_nothing_to_farm_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &[]);
        let builder = FakeBuilder::default();

        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .map(|_| ())
            .expect_err("an empty farm is a refusal");

        assert!(
            format!("{err:#}").contains("holds nothing to farm"),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains(OPT_OUT_FLAG));
        assert_eq!(builder.call_count(), 0);
    }

    /// A missing source rootfs is a named refusal too, and names the flag.
    #[test]
    fn a_missing_source_rootfs_is_refused_by_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let entry = temp.path().join("btrfs-snapshots").join("sha256-feedface");
        fs::create_dir_all(&entry).expect("the cache entry exists");
        // The `/nix` lowerdir's parent - the rootfs - was never materialised.
        let rootfs = entry.join(ROOTFS_DIR);

        let builder = FakeBuilder::default();
        let err = prepare_root_with(RootMode::Block, &rootfs, IDENTITY, &builder)
            .map(|_| ())
            .expect_err("a missing rootfs is a refusal");

        let message = format!("{err:#}");
        assert!(
            message.contains("is missing, so there is no farm"),
            "{message}"
        );
        assert!(message.contains(OPT_OUT_FLAG), "{message}");
        assert_eq!(builder.call_count(), 0);
    }

    #[test]
    fn an_identity_that_is_not_a_single_path_segment_is_refused() {
        assert_eq!(image_identity("sha256-abc").expect("valid"), "sha256-abc");
        for key in ["", ".", "..", "../etc", "a/b", "a\\b"] {
            let err = image_identity(key).expect_err("not a single path segment");
            assert!(
                format!("{err:#}").contains("is not a single path segment"),
                "{key}: {err:#}"
            );
        }
    }

    /// Two launches on one state root must not rebuild an image a live VM is
    /// reading: the exclusive hold is refused while a shared one is held, and the
    /// message says where to look.
    #[test]
    fn a_rebuild_is_refused_while_another_launch_holds_the_image() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rootfs = cache_rootfs(&temp, &["bin"]);
        let builder = FakeBuilder::default();
        let entries = farm_entries(&rootfs).expect("farm");
        let (_disk, held) =
            ensure_image_with_builder(&rootfs, IDENTITY, &entries, &builder).expect("build");

        let lock_path = image_cache_dir(&temp).join("sha256-feedface.raw.lock");
        let err = ImageLock::acquire_for(&lock_path, true, LOCK_SUBJECT)
            .expect_err("a second exclusive hold is refused while the image is held");
        let message = format!("{err:#}");
        assert!(
            message.contains("another cang launch is using the block root image"),
            "{message}"
        );

        // The build's hold ends with its launch; what any number of launches may
        // then take is the shared hold...
        drop(held);
        let one = ImageLock::acquire_for(&lock_path, false, LOCK_SUBJECT).expect("a shared hold");
        let two = ImageLock::acquire_for(&lock_path, false, LOCK_SUBJECT)
            .expect("any number of launches read the same image");

        // ...and a rebuild is refused while one of them holds it, which is the
        // whole point of the two kinds.
        let err = ImageLock::acquire_for(&lock_path, true, LOCK_SUBJECT)
            .expect_err("a rebuild is refused while a launch reads the image");
        assert!(
            format!("{err:#}").contains("another cang launch is using the block root image"),
            "{err:#}"
        );
        drop(one);
        drop(two);
        ImageLock::acquire_for(&lock_path, true, LOCK_SUBJECT).expect("the rebuild may proceed");
    }
}
