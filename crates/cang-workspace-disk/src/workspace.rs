//! The workspace disk: `/workspace` as a btrfs filesystem on a block device.
//!
//! `--workspace-disk` replaces the host-directory virtio-fs share with a btrfs
//! tree the guest mounts itself: sources, `target/` and the cargo home all live
//! inside it, so what a build writes never crosses FUSE. The image is created
//! on first use at the requested size, validated on reuse, and a path that holds
//! anything other than btrfs is refused rather than reformatted.

use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::raw_btrfs::{
    RawDiskSpec, RawImageCommandRunner, extend_file, inspect_existing_regular_file,
};

pub const ID: &str = "cang-workspace";
pub const LABEL: &str = "CANG_WORKSPACE";
/// The guest contract: which disk to mount where, and which cargo home to bind.
pub const ID_ENV: &str = "CANG_WORKSPACE_DISK_ID";
pub const LABEL_ENV: &str = "CANG_WORKSPACE_DISK_LABEL";
/// The default creation size, large enough for a debug and a release `target/`
/// beside an unpacked registry, and grown by the same paths a resize uses.
pub const DEFAULT_SIZE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub const DEFAULT_SIZE_HINT: &str = "64G";
/// The image file cang keeps inside the directory a workspace disk lives in.
///
/// The directory is the unit every entry point names, and cang creates and owns it
/// from its keep-id user namespace: the caller cannot unlink inside it, so a
/// `rm -rf` of the tree above it stops at that directory and the image survives
/// (`docs/wayfinder/workspace-disk-protection`).
pub const IMAGE_FILE_NAME: &str = "workspace.raw";
/// The mode the directory is created with.
///
/// Readable and traversable, but not writable, by anyone but its owner: `rm` of an
/// entry inside needs the write bit, which the caller no longer has, while `stat`,
/// `ls` and `blkid` keep working, so every read-out cang prints can stay a plain
/// read. `0700` would protect exactly as well and hide all of it - the trade is
/// measured in `docs/wayfinder/workspace-disk-protection/notes/04`: `0750` is `0700`
/// for any caller whose gid is not the mapping's, and an unreadable image makes
/// `blkid` answer "empty" for a healthy one.
const UNIT_DIR_MODE: u32 = 0o755;

/// The mode the image is created with, set explicitly so the caller's `umask`
/// cannot change what the file behaves like: a `077` umask would otherwise leave it
/// `0600`, and `blkid` would then report no filesystem for a good image.
const IMAGE_FILE_MODE: u32 = 0o644;
/// A `RawDiskSpec` for the diagnostics only: the workspace disk has no state-root
/// file name (its path is user-supplied), and its size comes from the flag.
const SPEC: RawDiskSpec = RawDiskSpec {
    file_name: "",
    id: ID,
    label: LABEL,
    size_bytes: DEFAULT_SIZE_BYTES,
    size_hint: DEFAULT_SIZE_HINT,
    diagnostic_name: "cang workspace disk",
};

/// The image's own path, resolved as far as the filesystem lets it be.
///
/// Only identity uses this: the image lease keys on it, and the relay's mount
/// refuses a disk it would hide by comparing it with the launch directory. Two
/// spellings of one image have to agree there, and `Path::starts_with` compares
/// components - it does not resolve `..`, so `work.raw` read as
/// `<launch-dir>/../work.raw` would otherwise claim to be inside a directory it
/// sits beside (`docs/usage.md` spells exactly that: `cang ../work.raw`).
///
/// The path cang opens is the one the user wrote, never this: a symlink spelling
/// must still be refused as a symlink, and a missing image is still created at
/// the spelling given. A missing image does have an identity - its parent
/// directory decides it - and both sides agree before and after creation.
/// The image inside the directory a workspace disk is anchored at.
pub fn image_path(unit: &Path) -> PathBuf {
    unit.join(IMAGE_FILE_NAME)
}

pub fn canonical_disk_path(disk: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(disk) {
        return canonical;
    }
    let absolute = if disk.is_absolute() {
        disk.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(disk))
            .unwrap_or_else(|_| disk.to_path_buf())
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent)
            .map(|parent| parent.join(name))
            // The parent is missing too (a first launch into a directory cang is
            // about to create): then the spelling alone decides, and `..` is
            // resolved as the kernel would, via the filesystem that would exist.
            .unwrap_or_else(|_| resolve_lexically(&absolute)),
        _ => absolute,
    }
}

/// Resolve `.` and `..` components without touching the filesystem. A `..` at
/// the root stays at the root, the way the kernel resolves it.
fn resolve_lexically(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            component => resolved.push(component.as_os_str()),
        }
    }
    resolved
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceDiskStatus {
    Created,
    Reused,
}

/// How much of the image must be free before auto-grow stops: the tree grows once
/// the free space the guest recorded is under a tenth of the image.
///
/// The guest writes that number into the tree's own bookkeeping
/// (`/workspace/.cang/free-bytes`) right after it mounts the disk, and the host
/// reads it back through one maintenance VM (`maintenance::workspace_grow`) at the
/// next launch or `cang workspace serve`.
pub const AUTO_GROW_FREE_PERCENT: u64 = 10;
/// What a grow step adds beyond twice the space in use, so one grow covers a
/// build that is about to double its output rather than a grow per compile.
pub const AUTO_GROW_STEP_SPARE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// The headroom rule: the host must have twice the bytes the step would add.
pub const AUTO_GROW_HOST_HEADROOM_FACTOR: u64 = 2;

/// What the auto-grow decided about one existing image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoGrowDecision {
    /// Enough free space, or nothing worth growing to: leave the image alone.
    Leave,
    /// Grow the host file to this many bytes; the guest expands the btrfs filesystem
    /// to the new device size when it mounts the disk.
    Grow { target_size_bytes: u64 },
    /// The step is wanted but the host cannot pay for it: report and leave the image
    /// alone, because a host disk filled by an image is a worse answer than a full
    /// workspace.
    Refuse {
        target_size_bytes: u64,
        needed_bytes: u64,
        host_free_bytes: u64,
    },
}

/// The auto-grow rule, as a function of what the guest saw and what the host has.
///
/// `free_bytes` is the number the guest wrote into its tree; `size_bytes` is the
/// image's current length, which is the denominator a user's "10 % free" means.
pub fn plan_auto_grow(size_bytes: u64, free_bytes: u64, host_free_bytes: u64) -> AutoGrowDecision {
    if free_bytes.saturating_mul(100) >= size_bytes.saturating_mul(AUTO_GROW_FREE_PERCENT) {
        return AutoGrowDecision::Leave;
    }
    let used_bytes = size_bytes.saturating_sub(free_bytes);
    // Twice what is in use, plus a fixed spare, so the next grow is not one compile
    // away. Always above the current size: `used > 0.9 * size` under the rule above.
    let target_size_bytes = used_bytes
        .saturating_mul(2)
        .saturating_add(AUTO_GROW_STEP_SPARE_BYTES);
    if target_size_bytes <= size_bytes {
        return AutoGrowDecision::Leave;
    }
    let needed_bytes = target_size_bytes - size_bytes;
    let required_host_bytes = needed_bytes.saturating_mul(AUTO_GROW_HOST_HEADROOM_FACTOR);
    if host_free_bytes < required_host_bytes {
        return AutoGrowDecision::Refuse {
            target_size_bytes,
            needed_bytes,
            host_free_bytes,
        };
    }
    AutoGrowDecision::Grow { target_size_bytes }
}

/// Grow an existing workspace image to at least `target_size_bytes`, accepting one
/// that is already there.
///
/// Only the host half runs here: the sparse file is extended, and the guest expands
/// the btrfs filesystem to the new device size when it next mounts the disk. A
/// missing image is refused - the launch creates images, a resize never does.
pub fn grow_existing_at_least_with_runner(
    unit: &Path,
    target_size_bytes: u64,
    runner: &impl RawImageCommandRunner,
) -> Result<WorkspaceDisk> {
    let image = image_path(unit);
    unit_dir(unit, false)?;
    let Some(current_len) = inspect_existing_regular_file(&image, &SPEC)? else {
        bail!(
            "no cang workspace disk at '{}': a launch creates '{}', and `cang disk resize \
             --workspace-disk` only grows one that exists - launch cang with that \
             --workspace-disk path first",
            unit.display(),
            image.display()
        );
    };
    if target_size_bytes < current_len {
        bail!(
            "requested workspace disk size {} bytes must not be smaller than its current size \
             {} bytes for '{}'; cang workspace images only grow",
            target_size_bytes,
            current_len,
            unit.display()
        );
    }
    // The workspace's own validation, not the state-root disks': there is no
    // creation-size floor to enforce here.
    validate_existing(unit, &image, current_len, None, runner)?;
    if target_size_bytes > current_len {
        extend_file(&image, target_size_bytes, &SPEC)?;
    }
    Ok(WorkspaceDisk {
        unit: unit.to_path_buf(),
        path: image,
        size_bytes: target_size_bytes.max(current_len),
        status: WorkspaceDiskStatus::Reused,
        backing: Backing::Image,
    })
}

/// What the workspace disk actually is: an image cang made and may grow, or a
/// block device the host owns and cang must never create, format or grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    Image,
    Device,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDisk {
    /// The path the caller named: a directory holding the image, or a block device.
    pub unit: PathBuf,
    /// The btrfs image inside `unit` - the only path the guest is given. Equal to
    /// `unit` when the workspace disk is a block device.
    pub path: PathBuf,
    pub size_bytes: u64,
    pub status: WorkspaceDiskStatus,
    pub backing: Backing,
}

impl WorkspaceDisk {
    /// A device belongs to the host: cang attaches it, and refuses to size it.
    pub fn is_device(&self) -> bool {
        self.backing == Backing::Device
    }
}

/// What the caller asked for when preparing the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkspaceRequest {
    /// Only meaningful for an image cang creates; refused with a device.
    pub size_bytes: Option<u64>,
    /// Format a block device cang found with no filesystem on it.
    pub format: bool,
}

/// Create the workspace image at `path` when it is absent, or validate the one
/// already there.
///
/// `requested_size_bytes` is the *creation* size, and only a lower bound on reuse
/// when the caller asked for one explicitly: an image first created at 32 GiB
/// stays usable without having to pass the flag again every launch.
pub fn prepare_with_runner(
    unit: &Path,
    request: WorkspaceRequest,
    runner: &impl RawImageCommandRunner,
) -> Result<WorkspaceDisk> {
    let WorkspaceRequest {
        size_bytes: requested_size_bytes,
        format,
    } = request;
    if let Some(0) = requested_size_bytes {
        bail!("cang workspace disk size must be greater than zero");
    }

    if let Some(device_bytes) = block_device_size(unit)? {
        return prepare_device(unit, device_bytes, request, runner);
    }
    if format {
        bail!(
            "--workspace-format applies only to a block device, and '{}' is not one; the \
             directory --workspace-disk names holds a file cang formats as btrfs on creation",
            unit.display()
        );
    }
    let size_bytes = requested_size_bytes.unwrap_or(DEFAULT_SIZE_BYTES);
    let image = image_path(unit);

    // The directory first: a regular file or a symlink at this path is refused with
    // a reason, and probing `<path>/workspace.raw` before that would answer
    // "Not a directory" instead.
    prepare_unit_dir(unit)?;
    if let Some(existing_len) = inspect_existing_regular_file(&image, &SPEC)? {
        return validate_existing(unit, &image, existing_len, requested_size_bytes, runner);
    }

    let file = File::create_new(&image)
        .with_context(|| format!("failed to create cang workspace disk '{}'", image.display()))?;
    file.set_len(size_bytes).with_context(|| {
        format!(
            "failed to set cang workspace disk '{}' to {} bytes",
            image.display(),
            size_bytes
        )
    })?;
    drop(file);
    fs::set_permissions(&image, fs::Permissions::from_mode(IMAGE_FILE_MODE)).with_context(
        || {
            format!(
                "failed to set the mode of cang workspace disk '{}' to {:o}",
                image.display(),
                IMAGE_FILE_MODE
            )
        },
    )?;

    if let Err(err) = runner.mkfs_btrfs(&image, LABEL, &SPEC) {
        // A failed format removes the image and leaves the directory behind, empty -
        // and an empty directory is removable by the caller, because `rmdir` needs
        // only write on its parent. That window is deliberate and costs nothing: an
        // empty directory holds no image, and the next launch fills it (see
        // `prepare_unit_dir`). Nothing keeps a keeper file for it.
        let _ = fs::remove_file(&image);
        return Err(err).with_context(|| {
            format!(
                "failed to format new cang workspace disk '{}' as btrfs",
                image.display()
            )
        });
    }

    Ok(WorkspaceDisk {
        unit: unit.to_path_buf(),
        path: image,
        size_bytes,
        status: WorkspaceDiskStatus::Created,
        backing: Backing::Image,
    })
}

/// Validate a `--workspace-disk` path's unit before a launch creates any other
/// state beside it: a symlink, a regular file, or a directory owned by another id
/// is refused with the same message `prepare` gives, without creating state.
pub fn validate_launch_unit(unit: &Path) -> Result<()> {
    if block_device_size(unit)?.is_some() {
        return Ok(());
    }
    // The host process (uid 1000) cannot judge a directory owned by the
    // subordinate id cang's namespace created it as (outer 165536 / inner 0);
    // only the shape is checked here. The namespace child validates ownership
    // against its own uid map when it opens the disk.
    match fs::symlink_metadata(unit) {
        Ok(metadata) => validate_unit_shape(unit, &metadata),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to inspect '{}'", unit.display())),
    }
}

fn validate_unit_shape(unit: &Path, metadata: &fs::Metadata) -> Result<()> {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        bail!(
            "workspace disk path '{}' is a symlink; pass the directory the image lives in, not a link to one",
            unit.display()
        );
    }
    if !file_type.is_dir() {
        let directory = unit.with_extension("");
        bail!(
            "'{}' is a workspace image file, and cang keeps the image inside a directory it owns, so deleting the tree around it cannot delete the image. Move it with:\n  mkdir {}\n  mv {} {}\n  cang unshare -- chown -R 0:0 {}\nthen launch with 'cang {}'",
            unit.display(),
            directory.display(),
            unit.display(),
            directory.join(IMAGE_FILE_NAME).display(),
            directory.display(),
            directory.display()
        );
    }
    Ok(())
}

/// Create the directory the image lives in, or accept the one that is there.
///
/// Three things are refused, and each for a reason the caller can act on: a symlink
/// (it would put the image wherever the link points), a regular file (the old,
/// unprotected spelling - the refusal prints the move), and a directory owned by an
/// id other than the one this process writes as (the image inside it would be no
/// safer than a file in the caller's home directory).
fn prepare_unit_dir(unit: &Path) -> Result<()> {
    unit_dir(unit, true)
}

/// `create` is what a launch may do and what a resize, `nix gc`, or `disk trim` may
/// not: those validate a disk that exists, so a missing directory is left for their
/// own "no cang workspace disk at ..." message.
fn unit_dir(unit: &Path, create: bool) -> Result<()> {
    let metadata = match fs::symlink_metadata(unit) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(());
            }
            fs::DirBuilder::new()
                .recursive(true)
                .mode(UNIT_DIR_MODE)
                .create(unit)
                .with_context(|| format!("failed to create '{}'", unit.display()))?;
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect '{}'", unit.display()));
        }
    };
    validate_unit_shape(unit, &metadata)?;
    require_unit_owner(unit, &metadata)
}

fn require_unit_owner(unit: &Path, metadata: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let owner = metadata.uid();
    let this_process = current_uid();
    if owner == this_process {
        return Ok(());
    }
    bail!(
        "workspace disk directory '{}' is owned by uid {} and cang is writing as uid {}; hand it \
         over with `cang unshare -- chown -R 0:0 {}` and launch again, or name a directory that \
         does not exist yet and cang will create it",
        unit.display(),
        owner,
        this_process,
        unit.display()
    )
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// The device's size when `path` is a block device, for a command that must refuse
/// to size it (`cang disk resize --workspace-disk`).
pub fn block_device_size_for_cli(path: &Path) -> Result<Option<u64>> {
    block_device_size(path)
}

/// The workspace disk's size, for a caller that only needs to reason about it
/// before a launch: a device's own size, the image's length, or the size a missing
/// image would be created at. `None` when the path is a directory with no image in
/// it yet and the caller named no size.
pub fn size_for(unit: &Path, requested: Option<u64>) -> Result<Option<u64>> {
    if let Some(device_bytes) = block_device_size(unit)? {
        return Ok(Some(device_bytes));
    }
    match fs::symlink_metadata(image_path(unit)) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Some(metadata.len())),
        Ok(_) => Ok(None),
        // Only "there is no image here" answers with the creation size. `ENOENT` is
        // a directory with no image yet (and the ordinary pre-launch state);
        // `ENOTDIR` is a regular file where a directory belongs, which is the old
        // spelling and is refused by `prepare`. Anything else - `EACCES` above all -
        // is reported as itself: a caller that cannot reach an image must never be
        // told it is missing (probe 4's trap).
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            Ok(requested)
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "failed to inspect the cang workspace disk at '{}'",
                unit.display()
            )
        }),
    }
}

/// A block device's size in bytes, or `None` when the path is not one.
///
/// A device is not a file: `metadata.len()` says nothing, and its size has to come
/// from `BLKGETSIZE64`. Anything else that is neither a file nor absent is refused
/// here rather than later, because every step below assumes one of those two.
fn block_device_size(path: &Path) -> Result<Option<u64>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(None),
    };
    if !metadata.file_type().is_block_device() {
        return Ok(None);
    }
    let file = File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            anyhow::anyhow!(
                "cannot open block device '{}': {err}; a device is opened read-write by the \
                 user running cang, so that user must own it or be in the group that does \
                 (chown, or `gpasswd -a $USER disk` then log in again)",
                path.display()
            )
        } else {
            anyhow::anyhow!("failed to open block device '{}': {err}", path.display())
        }
    })?;
    // BLKGETSIZE64: the device's size in bytes, which is what a btrfs filesystem on
    // it must fit inside.
    let mut size: u64 = 0;
    // SAFETY: the request code and the out-pointer are what this ioctl takes, and
    // `size` outlives the call.
    let rc = unsafe {
        libc::ioctl(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            BLKGETSIZE64,
            &mut size as *mut u64,
        )
    };
    if rc != 0 {
        bail!(
            "failed to read the size of block device '{}'; is it a real block device?",
            path.display()
        );
    }
    Ok(Some(size))
}

/// `_IOR(0x12, 114, size_t)` from `linux/fs.h`, i.e.
/// `_IOC(_IOC_READ, 0x12, 114, 8)` = `0x80081272`: the whole device in bytes.
const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;

/// Prepare a host block device: reuse it when it already holds btrfs, format it only
/// when asked and only when it holds nothing, and refuse everything else by name.
///
/// The rules exist because this is somebody else's disk: cang never creates one,
/// never resizes one (that is the host's job), and never reformats one that already
/// carries a filesystem it did not put there.
fn prepare_device(
    path: &Path,
    device_bytes: u64,
    request: WorkspaceRequest,
    runner: &impl RawImageCommandRunner,
) -> Result<WorkspaceDisk> {
    if request.size_bytes.is_some() {
        bail!(
            "a block device has the size its owner gave it, so --workspace-size does not \
             apply to '{}' (it is {}); pass --workspace-disk with a directory to get an \
             image cang creates and grows, or change the device's size on the host",
            path.display(),
            human_bytes(device_bytes)
        );
    }
    let fs_type = runner.probe_fs_type(path, &SPEC)?;
    let status = match plan_device(&fs_type, request.format, path)? {
        DeviceAction::Reuse => WorkspaceDiskStatus::Reused,
        DeviceAction::Format => {
            runner.mkfs_btrfs(path, LABEL, &SPEC).with_context(|| {
                format!(
                    "failed to format block device '{}' with btrfs",
                    path.display()
                )
            })?;
            WorkspaceDiskStatus::Created
        }
    };
    Ok(WorkspaceDisk {
        unit: path.to_path_buf(),
        path: path.to_path_buf(),
        size_bytes: device_bytes,
        status,
        backing: Backing::Device,
    })
}

/// What to do with a device that holds `fs_type`, given whether formatting was
/// asked for. Split out so the policy is testable without a block device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAction {
    Reuse,
    Format,
}

pub fn plan_device(fs_type: &str, format: bool, path: &Path) -> Result<DeviceAction> {
    match (fs_type, format) {
        ("btrfs", _) => Ok(DeviceAction::Reuse),
        ("", false) => bail!(
            "block device '{}' is empty; pass --workspace-format to format it with btrfs, or \
             format it yourself and point --workspace-disk at it again",
            path.display()
        ),
        ("", true) => Ok(DeviceAction::Format),
        (_, false) => bail!(
            "block device '{}' holds filesystem type '{}', expected btrfs; cang never \
             reformats a host device it did not create - format it yourself, or point \
             --workspace-disk at another disk",
            path.display(),
            fs_type
        ),
        (_, true) => bail!(
            "block device '{}' already holds filesystem type '{}'; --workspace-format only \
             formats a device with no filesystem on it, and cang will not overwrite one",
            path.display(),
            fs_type
        ),
    }
}

/// Validate an image that must already exist, for a command that must never create
/// or reformat one (`cang nix gc --workspace-disk`, `cang disk trim --workspace-disk`).
pub fn validate_existing_with_runner(
    unit: &Path,
    runner: &impl RawImageCommandRunner,
) -> Result<WorkspaceDisk> {
    if let Some(device_bytes) = block_device_size(unit)? {
        return prepare_device(unit, device_bytes, WorkspaceRequest::default(), runner);
    }
    let image = image_path(unit);
    unit_dir(unit, false)?;
    let Some(existing_len) = inspect_existing_regular_file(&image, &SPEC)? else {
        bail!(
            "no cang workspace disk at '{}': --workspace-disk names a directory a launch \
             created '{}' in, and this command does not create one",
            unit.display(),
            image.display()
        );
    };
    validate_existing(unit, &image, existing_len, None, runner)
}

fn validate_existing(
    unit: &Path,
    path: &Path,
    existing_len: u64,
    requested_size_bytes: Option<u64>,
    runner: &impl RawImageCommandRunner,
) -> Result<WorkspaceDisk> {
    if requested_size_bytes.is_some_and(|requested| existing_len < requested) {
        bail!(
            "existing cang workspace disk '{}' is {} bytes, below the requested {} bytes; \
             grow it with `cang disk resize --workspace-disk {} {}` or pass a smaller \
             --workspace-size",
            path.display(),
            existing_len,
            requested_size_bytes.unwrap_or(existing_len),
            unit.display(),
            size_hint_for(requested_size_bytes.unwrap_or(existing_len))
        );
    }
    let fs_type = runner.probe_fs_type(path, &SPEC)?;
    if fs_type != "btrfs" {
        bail!(
            "existing cang workspace disk '{}' has filesystem type '{}', expected btrfs; \
             refusing to reformat it - point --workspace-disk at another directory, or reclaim \
             this one with `cang unshare -- rm -rf {}`",
            path.display(),
            if fs_type.is_empty() {
                "unknown"
            } else {
                &fs_type
            },
            unit.display()
        );
    }
    Ok(WorkspaceDisk {
        unit: unit.to_path_buf(),
        path: path.to_path_buf(),
        size_bytes: existing_len,
        status: WorkspaceDiskStatus::Reused,
        backing: Backing::Image,
    })
}

pub fn env_pairs(_disk: &WorkspaceDisk) -> [(String, String); 2] {
    [
        (ID_ENV.to_owned(), ID.to_owned()),
        (LABEL_ENV.to_owned(), LABEL.to_owned()),
    ]
}

fn human_bytes(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} bytes")
    }
}

fn size_hint_for(size_bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    if size_bytes.is_multiple_of(GIB) {
        format!("{}G", size_bytes / GIB)
    } else {
        format!("{size_bytes}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw_btrfs::test_support::FakeRunner;
    use std::fs;

    fn request(size_bytes: u64) -> WorkspaceRequest {
        WorkspaceRequest {
            size_bytes: Some(size_bytes),
            format: false,
        }
    }

    #[test]
    fn a_device_with_btrfs_is_reused_without_being_touched() {
        let path = Path::new("/dev/loop9");
        for format in [false, true] {
            assert_eq!(
                plan_device("btrfs", format, path).expect("btrfs is reused"),
                DeviceAction::Reuse,
                "--workspace-format on a device that already holds btrfs must not reformat it"
            );
        }
    }

    #[test]
    fn a_device_holding_another_filesystem_is_refused_by_name() {
        let path = Path::new("/dev/sdz");
        let err = plan_device("ext4", false, path).expect_err("ext4 on a device");
        let message = format!("{err:#}");
        assert!(
            message.contains("holds filesystem type 'ext4'"),
            "{message}"
        );
        assert!(
            message.contains("never reformats a host device"),
            "{message}"
        );

        let err = plan_device("ext4", true, path).expect_err("ext4 with --workspace-format");
        let message = format!("{err:#}");
        assert!(
            message.contains("already holds filesystem type 'ext4'"),
            "{message}"
        );
    }

    #[test]
    fn an_empty_device_is_formatted_only_when_asked() {
        let path = Path::new("/dev/loop9");
        let err = plan_device("", false, path).expect_err("an empty device needs the flag");
        assert!(
            format!("{err:#}").contains("pass --workspace-format"),
            "{err:#}"
        );
        assert_eq!(
            plan_device("", true, path).expect("empty device with the flag"),
            DeviceAction::Format
        );
    }

    #[test]
    fn creates_the_directory_and_the_image_inside_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let unit = temp.path().join("work");
        let runner = FakeRunner::default();

        let disk =
            prepare_with_runner(&unit, request(1024), &runner).expect("image should be created");

        assert_eq!(disk.status, WorkspaceDiskStatus::Created);
        assert_eq!(disk.size_bytes, 1024);
        assert_eq!(
            disk.unit, unit,
            "the directory the caller named is the unit"
        );
        assert_eq!(disk.path, unit.join(IMAGE_FILE_NAME));
        assert_eq!(fs::metadata(&disk.path).expect("metadata").len(), 1024);
        assert!(unit.is_dir(), "cang created the directory it owns");
        assert_eq!(runner.mkfs_call_count(), 1);
        let calls = runner.mkfs_calls.borrow();
        assert_eq!(calls[0].1, LABEL);
        assert_eq!(calls[0].2, SPEC.diagnostic_name);
    }

    #[test]
    fn reuses_an_existing_btrfs_image_without_formatting() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, _image) = sized_unit(temp.path(), "work", 4096);
        let runner = FakeRunner::with_probe("btrfs");

        let disk =
            prepare_with_runner(&unit, request(1024), &runner).expect("image should be reused");

        assert_eq!(disk.status, WorkspaceDiskStatus::Reused);
        assert_eq!(disk.size_bytes, 4096);
        assert_eq!(runner.mkfs_call_count(), 0);
    }

    #[test]
    fn an_existing_image_below_the_default_is_usable_without_the_size_flag() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, _image) = sized_unit(temp.path(), "work", 4096);
        let runner = FakeRunner::with_probe("btrfs");

        let disk = prepare_with_runner(&unit, WorkspaceRequest::default(), &runner)
            .expect("image should be reused");

        assert_eq!(disk.status, WorkspaceDiskStatus::Reused);
        assert_eq!(disk.size_bytes, 4096);
        assert_eq!(runner.mkfs_call_count(), 0);
    }

    #[test]
    fn refuses_an_existing_image_that_is_not_btrfs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, _image) = sized_unit(temp.path(), "work", 4096);
        let runner = FakeRunner::with_probe("ext4");

        let err =
            prepare_with_runner(&unit, request(1024), &runner).expect_err("ext4 must be refused");

        let message = format!("{err:#}");
        assert!(message.contains("expected btrfs"), "{message}");
        // And the way out: reclaim the directory cang owns, with the namespace tool
        // that can reach it.
        assert!(message.contains("cang unshare -- rm -rf"), "{message}");
        assert!(message.contains(&unit.display().to_string()), "{message}");
        assert_eq!(runner.mkfs_call_count(), 0);
    }

    #[test]
    fn refuses_an_image_smaller_than_the_requested_size() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, _image) = sized_unit(temp.path(), "work", 1024);
        let runner = FakeRunner::with_probe("btrfs");

        let err = prepare_with_runner(&unit, request(4096), &runner).expect_err("too small");

        let message = format!("{err:#}");
        assert!(message.contains("below the requested"), "{message}");
        // The remedy the caller can actually run: the image is not theirs to
        // truncate any more, and `cang disk resize` names the directory they typed.
        assert!(
            message.contains("cang disk resize --workspace-disk")
                && message.contains(&unit.display().to_string()),
            "{message}"
        );
        assert_eq!(runner.mkfs_call_count(), 0);
    }

    #[test]
    fn an_empty_existing_directory_is_accepted_and_filled() {
        // The state a failed `mkfs` leaves behind: the directory, and nothing in it.
        // The next launch fills it rather than refusing.
        let temp = tempfile::tempdir().expect("tempdir");
        let unit = temp.path().join("work");
        fs::create_dir(&unit).expect("directory");

        let disk = prepare_with_runner(&unit, request(1024), &FakeRunner::default())
            .expect("an empty directory is where the image goes");

        assert_eq!(disk.status, WorkspaceDiskStatus::Created);
        assert!(unit.join(IMAGE_FILE_NAME).is_file());
    }

    #[test]
    fn refuses_a_regular_file_with_the_move_recipe() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("work.raw");
        fs::write(&file, vec![0u8; 4096]).expect("image");

        let err = prepare_with_runner(&file, request(1024), &FakeRunner::default())
            .expect_err("an image file is refused");

        let message = format!("{err:#}");
        assert!(message.contains("is a workspace image file"), "{message}");
        assert!(message.contains("mkdir"), "{message}");
        assert!(
            message.contains(&format!("work/{}", IMAGE_FILE_NAME)),
            "{message}"
        );
        assert!(
            message.contains("cang unshare -- chown -R 0:0"),
            "{message}"
        );
        assert_eq!(
            fs::metadata(&file).expect("untouched").len(),
            4096,
            "the refusal must not touch the image it was pointed at"
        );
    }

    #[test]
    fn refuses_a_symlink_to_a_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let real = temp.path().join("real");
        fs::create_dir(&real).expect("directory");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let err = prepare_with_runner(&link, request(1024), &FakeRunner::default())
            .expect_err("a symlink is refused");

        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    }

    #[test]
    fn a_size_read_out_never_calls_an_unreachable_image_missing() {
        // The trap probe 4 found: as the caller, an image you cannot reach answers
        // EACCES, and `test -e` would say "gone". `size_for` must surface that, and
        // answer the creation size only for the two ordinary "no image here" cases.
        let temp = tempfile::tempdir().expect("tempdir");
        let unit = temp.path().join("work");
        assert_eq!(size_for(&unit, Some(1024)).expect("missing"), Some(1024));
        assert_eq!(size_for(&unit, None).expect("missing"), None);

        let (unit, image) = sized_unit(temp.path(), "sized", 8192);
        assert_eq!(size_for(&unit, Some(1024)).expect("sized"), Some(8192));
        assert_eq!(
            size_for(&image, Some(1024)).expect("a file where a directory belongs"),
            Some(1024),
            "ENOTDIR is the old spelling, not a disk"
        );

        let blocked = temp.path().join("blocked");
        fs::create_dir(&blocked).expect("directory");
        fs::write(blocked.join(IMAGE_FILE_NAME), vec![0u8; 4096]).expect("image");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).expect("mode");
        let err = size_for(&blocked, Some(1024)).expect_err("unreachable must not read as missing");
        assert!(format!("{err:#}").contains("failed to inspect"), "{err:#}");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).expect("restore");
    }

    #[test]
    fn the_directory_and_the_image_get_the_modes_the_decisions_name() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let unit = temp.path().join("work");
        let disk = prepare_with_runner(&unit, request(1024), &FakeRunner::default())
            .expect("image should be created");

        let dir_mode = fs::metadata(&unit).expect("directory").permissions().mode() & 0o777;
        let image_mode = fs::metadata(&disk.path)
            .expect("image")
            .permissions()
            .mode()
            & 0o777;
        // 0755 keeps the caller able to read out the size and probe the filesystem;
        // 0644 is set explicitly so a stray umask cannot turn `blkid` into a liar.
        assert_eq!(dir_mode, UNIT_DIR_MODE);
        assert_eq!(image_mode, IMAGE_FILE_MODE);
        assert_eq!(UNIT_DIR_MODE, 0o755);
        assert_eq!(IMAGE_FILE_MODE, 0o644);
    }

    #[test]
    fn the_image_lives_at_a_fixed_name_inside_the_directory() {
        let unit = Path::new("/tmp/some/work");
        assert_eq!(image_path(unit), unit.join("workspace.raw"));
        assert_eq!(IMAGE_FILE_NAME, "workspace.raw");
    }

    #[test]
    fn a_failed_format_removes_the_new_image() {
        let temp = tempfile::tempdir().expect("tempdir");
        let unit = temp.path().join("work");
        let runner = FakeRunner::default();
        runner.push_mkfs_error("mkfs.btrfs is not installed");

        let err =
            prepare_with_runner(&unit, request(1024), &runner).expect_err("format should fail");

        assert!(format!("{err:#}").contains("mkfs.btrfs is not installed"));
        // The image is gone; the directory stays (the next launch fills it), which is
        // the one way a workspace disk directory is ever left empty.
        assert!(!unit.join(IMAGE_FILE_NAME).exists());
        assert!(unit.is_dir());
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    /// A workspace disk directory holding an image of `len` bytes.
    fn sized_unit(dir: &Path, name: &str, len: u64) -> (PathBuf, PathBuf) {
        let unit = dir.join(name);
        fs::create_dir(&unit).expect("unit");
        let path = unit.join(IMAGE_FILE_NAME);
        fs::write(&path, vec![0u8; 4096]).expect("image");
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("image open");
        file.set_len(len).expect("image size");
        (unit, path)
    }

    #[test]
    fn grow_extends_an_existing_image_without_reformatting() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, image) = sized_unit(temp.path(), "work", 8 * GIB);
        let runner = FakeRunner::with_probe("btrfs");

        let disk = grow_existing_at_least_with_runner(&unit, 32 * GIB, &runner)
            .expect("grow should happen");

        assert_eq!(disk.size_bytes, 32 * GIB);
        assert_eq!(disk.status, WorkspaceDiskStatus::Reused);
        assert_eq!(disk.unit, unit);
        assert_eq!(fs::metadata(&image).expect("metadata").len(), 32 * GIB);
        assert_eq!(runner.mkfs_call_count(), 0);
    }

    #[test]
    fn grow_accepts_an_image_already_at_the_target() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, _image) = sized_unit(temp.path(), "work", 32 * GIB);
        let runner = FakeRunner::with_probe("btrfs");

        let disk = grow_existing_at_least_with_runner(&unit, 32 * GIB, &runner)
            .expect("an already-reached size is a retry, not an error");

        assert_eq!(disk.size_bytes, 32 * GIB);
        assert_eq!(runner.mkfs_call_count(), 0);
    }

    #[test]
    fn grow_refuses_a_smaller_target_and_a_missing_image() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, _image) = sized_unit(temp.path(), "work", 8 * GIB);
        let runner = FakeRunner::with_probe("btrfs");

        let err = grow_existing_at_least_with_runner(&unit, 4 * GIB, &runner)
            .expect_err("shrink must fail");
        assert!(format!("{err:#}").contains("only grow"), "{err:#}");

        let missing = temp.path().join("absent");
        let err = grow_existing_at_least_with_runner(&missing, 8 * GIB, &runner)
            .expect_err("a missing image must not be created");
        assert!(
            format!("{err:#}").contains("no cang workspace disk at"),
            "{err:#}"
        );
        assert!(!missing.exists(), "a resize never creates the directory");
    }

    #[test]
    fn grow_refuses_an_image_that_is_not_btrfs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (unit, image) = sized_unit(temp.path(), "work", 8 * GIB);
        let runner = FakeRunner::with_probe("ext4");

        let err = grow_existing_at_least_with_runner(&unit, 16 * GIB, &runner)
            .expect_err("ext4 must be refused");

        assert!(format!("{err:#}").contains("expected btrfs"), "{err:#}");
        assert_eq!(fs::metadata(&image).expect("metadata").len(), 8 * GIB);
    }

    /// Under a tenth free, the step is twice what is in use plus a fixed spare, so
    /// the next grow is not one compile away.
    #[test]
    fn the_rule_grows_to_twice_the_used_space_plus_a_spare() {
        let size = 64 * GIB;
        let free = 2 * GIB; // 3.1 % free
        let used = size - free;

        assert_eq!(
            plan_auto_grow(size, free, u64::MAX),
            AutoGrowDecision::Grow {
                target_size_bytes: used * 2 + AUTO_GROW_STEP_SPARE_BYTES
            }
        );
    }

    #[test]
    fn the_rule_leaves_an_image_with_a_tenth_or_more_free() {
        // A size divisible by ten, so "exactly a tenth" is exact in u64 bytes
        // (64 GiB / 10 truncates to a value just under a tenth, which the rule
        // correctly reads as `Grow`).
        let size = 60 * GIB;

        assert_eq!(
            plan_auto_grow(size, size / 10, u64::MAX),
            AutoGrowDecision::Leave,
            "exactly a tenth free is enough"
        );
        assert_eq!(
            plan_auto_grow(size, 0, u64::MAX),
            AutoGrowDecision::Grow {
                target_size_bytes: size * 2 + AUTO_GROW_STEP_SPARE_BYTES
            }
        );
        assert_eq!(plan_auto_grow(0, 0, u64::MAX), AutoGrowDecision::Leave);
    }

    /// The host pays twice the step or the image does not grow: filling the host's
    /// own disk to rescue a workspace is not a trade cang makes silently.
    #[test]
    fn the_rule_refuses_when_the_host_cannot_pay_twice_the_step() {
        let size = 64 * GIB;
        let free = GIB;
        let target = (size - free) * 2 + AUTO_GROW_STEP_SPARE_BYTES;
        let needed = target - size;

        assert_eq!(
            plan_auto_grow(size, free, needed * 2 - 1),
            AutoGrowDecision::Refuse {
                target_size_bytes: target,
                needed_bytes: needed,
                host_free_bytes: needed * 2 - 1,
            }
        );
        assert_eq!(
            plan_auto_grow(size, free, needed * 2),
            AutoGrowDecision::Grow {
                target_size_bytes: target
            }
        );
    }

    #[test]
    fn validate_launch_unit_checks_shape_without_rejecting_a_cang_owned_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let unit = temp.path().join("work");
        fs::create_dir(&unit).expect("directory");
        validate_launch_unit(&unit)
            .expect("a directory is accepted; the namespace child checks the owner");

        let missing = temp.path().join("missing");
        validate_launch_unit(&missing).expect("a missing path is created by prepare");

        let file = temp.path().join("work.raw");
        fs::write(&file, b"x").expect("file");
        let err = validate_launch_unit(&file).expect_err("a regular file is refused");
        assert!(
            format!("{err:#}").contains("is a workspace image file"),
            "{err:#}"
        );

        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&unit, &link).expect("symlink");
        let err = validate_launch_unit(&link).expect_err("a symlink is refused");
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    }
}
