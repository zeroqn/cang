//! Opt-in guest swap overflow disk (`--swap-disk SIZE`).
//!
//! The host side owns only the carrier: one private, preallocated raw file in
//! the task state directory, attached read-write through the ordinary libkrun
//! block-device path. The virtio-blk block id is the exact serial `cang-swap`,
//! so the guest can find the device from `/sys/block/vd*/serial` without any
//! environment variable. Nothing here changes cang's default guest policy: no
//! flag means no swap disk.
//!
//! The file is created by the keep-id namespace child, so its owner is the id
//! the VM worker runs as (the worker has to open it read-write under its
//! Landlock disk rule). It is mode 0600 and unlinked when the launch releases
//! its guard; the helper also unlinks it after the VM worker exits, so a
//! detached launch is still cleaned up when its guest ends. No sparse fallback:
//! allocation is `fallocate(0)` and the result is checked for full block
//! allocation. CoW and compression are disabled (`FS_NOCOW_FL` set,
//! `FS_COMPR_FL` clear) before `fallocate` so CoW filesystems such as btrfs do
//! not fragment or rewrite extents on random guest swap writes.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::runtime::launch::config::DiskAttachment;
use crate::runtime::maintenance::disk_resize::parse_size_bytes_for_label;
use crate::runtime::maintenance::namespace;

/// The virtio-blk block id, which libkrun exposes as the block device's serial.
pub(crate) const SWAP_DISK_ID: &str = "cang-swap";
/// The file name inside the launch's private task state directory.
pub(crate) const SWAP_DISK_FILE_NAME: &str = "swap.raw";
/// The `cang internal` subcommand that creates the file inside the keep-id
/// namespace.
pub(crate) const INTERNAL_ARG: &str = "swap-disk-op";
pub(crate) const SIZE_LABEL: &str = "swap disk size";

/// mkswap needs at least 10 pages, so the smallest usable swap disk is 1 MiB.
pub(crate) const MIN_SWAP_BYTES: u64 = 1024 * 1024;
/// The file length must be a whole number of guest pages, and the raw block
/// device must be a whole number of 512-byte sectors.
pub(crate) const SWAP_ALIGNMENT_BYTES: u64 = 4096;

/// `FS_NOCOW_FL` and `FS_COMPR_FL` from `<linux/fs.h>` (file flags, not btrfs's
/// internal inode flag bits).
const FS_NOCOW_FL: libc::c_int = 0x0000_0080;
const FS_COMPR_FL: libc::c_int = 0x0000_0004;

const TMPFS_MAGIC: u64 = 0x0102_1994;
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// Parse and validate the `--swap-disk SIZE` CLI argument.
pub(crate) fn parse_cli_size(value: &str) -> Result<u64> {
    let size_bytes = parse_size_bytes_for_label(value, SIZE_LABEL)?;
    validate_size_bytes(size_bytes)?;
    Ok(size_bytes)
}

/// Validate a byte size already parsed from the CLI grammar.
pub(crate) fn validate_size_bytes(size_bytes: u64) -> Result<()> {
    if size_bytes < MIN_SWAP_BYTES {
        bail!("{SIZE_LABEL} must be at least {MIN_SWAP_BYTES} bytes (1 MiB), got {size_bytes}");
    }
    if !size_bytes.is_multiple_of(SWAP_ALIGNMENT_BYTES) {
        bail!(
            "{SIZE_LABEL} must be a multiple of {SWAP_ALIGNMENT_BYTES} bytes (4 KiB), got {size_bytes}"
        );
    }
    if i64::try_from(size_bytes).is_err() {
        bail!("{SIZE_LABEL} is too large to preallocate in one host file");
    }
    Ok(())
}

/// The largest swap disk the default automatic policy derives (`16 GiB`).
pub(crate) const MAX_AUTO_SWAP_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Automatic allocation uses at most one fourth of the filesystem's free bytes.
const AUTO_FREE_SPACE_DIVISOR: u64 = 4;

/// How a launch chooses its guest swap overflow disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapDiskPolicy {
    /// Default: derive `ram / 2` capped at `MAX_AUTO_SWAP_BYTES`, bounded by free
    /// space, and fall back to zram-only swap with a warning on failure.
    Auto,
    /// `--swap-disk off`: attach no swap disk.
    Off,
    /// `--swap-disk SIZE`: attach this exact size and fail closed on error.
    Explicit(u64),
}

/// Parse `--swap-disk`: `off`, `auto`, or an explicit preallocated size.
pub(crate) fn parse_cli_policy(value: &str) -> Result<SwapDiskPolicy> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(SwapDiskPolicy::Off),
        "auto" => Ok(SwapDiskPolicy::Auto),
        _ => parse_cli_size(value).map(SwapDiskPolicy::Explicit),
    }
}

/// Size for the automatic policy from guest RAM and filesystem free bytes.
pub(crate) fn derived_auto_size_bytes(ram_bytes: u64, available_bytes: u64) -> Option<u64> {
    let desired = (ram_bytes / 2).min(MAX_AUTO_SWAP_BYTES);
    let budget = (available_bytes / AUTO_FREE_SPACE_DIVISOR) & !(SWAP_ALIGNMENT_BYTES - 1);
    let size = desired.min(budget);
    if size < MIN_SWAP_BYTES {
        return None;
    }
    Some(size)
}

/// The name of a memory-backed filesystem that must not host the swap file,
/// or `None` for a disk-backed one.
fn memory_backed_filesystem(magic: u64) -> Option<&'static str> {
    match magic {
        TMPFS_MAGIC => Some("tmpfs"),
        RAMFS_MAGIC => Some("ramfs"),
        _ => None,
    }
}

fn reject_memory_backed_filesystem(path: &Path) -> Result<()> {
    let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a NUL-terminated byte string that outlives the call,
    // and `stat` is a valid, writable `statfs` buffer.
    let rc = unsafe { libc::statfs(bytes.as_ptr() as *const libc::c_char, &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error()).with_context(|| {
            format!(
                "failed to inspect the filesystem for the swap disk directory '{}'",
                path.display()
            )
        });
    }
    if let Some(kind) = memory_backed_filesystem(stat.f_type as u64) {
        bail!(
            "--swap-disk refuses '{}' because it is on {kind}: a guest swap disk backed by host memory would not relieve host RAM; point cang's state location at a disk-backed filesystem",
            path.display()
        );
    }
    Ok(())
}

fn read_fs_flags(file: &fs::File, path: &Path) -> Result<libc::c_int> {
    let mut flags: libc::c_int = 0;
    // SAFETY: `file` is a live descriptor and `flags` is a writable `int`,
    // which is what the kernel reads and writes for `FS_IOC_*FLAGS`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
    if rc != 0 {
        return Err(io::Error::last_os_error()).with_context(|| {
            format!(
                "failed to read file flags on swap disk '{}' (filesystem must support FS_IOC_GETFLAGS to disable CoW and compression)",
                path.display()
            )
        });
    }
    Ok(flags)
}

/// Set `FS_NOCOW_FL` and clear `FS_COMPR_FL` before `fallocate` so preallocated
/// extents start out non-CoW and uncompressed. Required, not best-effort: a
/// filesystem that silently drops these bits on a swap carrier would fragment
/// and amplify random swap overwrites.
fn disable_cow_and_compression(file: &fs::File, path: &Path) -> Result<()> {
    let flags = read_fs_flags(file, path)?;
    let mut desired = (flags | FS_NOCOW_FL) & !FS_COMPR_FL;
    if desired != flags {
        // SAFETY: `file` is a live descriptor and `desired` is a readable
        // `int` pointer valid for the duration of the ioctl.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_SETFLAGS, &mut desired) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!(
                    "failed to disable CoW and compression on swap disk '{}' via FS_IOC_SETFLAGS",
                    path.display()
                )
            });
        }
    }
    let after = read_fs_flags(file, path)?;
    if after & FS_NOCOW_FL == 0 || after & FS_COMPR_FL != 0 {
        bail!(
            "swap disk '{}' does not have CoW and compression disabled after FS_IOC_SETFLAGS (flags {after:#x})",
            path.display()
        );
    }
    Ok(())
}

/// Allocate `path` as a private, fully preallocated raw file of `size_bytes`.
///
/// This is the child half of [`prepare`] (and directly exercised by unit
/// tests); it runs as the id that will own the file. An existing path is never
/// replaced or truncated, and a failed allocation removes only the file this
/// call created.
pub(crate) fn allocate_file(path: &Path, size_bytes: u64) -> Result<()> {
    validate_size_bytes(size_bytes)?;
    if let Some(parent) = path.parent() {
        reject_memory_backed_filesystem(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to create the swap disk '{}'", path.display()))?;

    let result = (|| -> Result<()> {
        // Make the mode exact even under an unusual umask; only the owning
        // worker id should be able to read the guest's swap pages.
        let rc = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("failed to set mode 0600 on '{}'", path.display()));
        }

        // Must run before fallocate so the preallocated extents themselves
        // are created without CoW and without compression.
        disable_cow_and_compression(&file, path)?;

        // fallocate(0) both sets the length and allocates the blocks. There is
        // deliberately no `set_len`/sparse fallback when it fails.
        let len = size_bytes as libc::off_t;
        loop {
            // SAFETY: `file` owns a valid descriptor and `len` is a checked
            // non-negative off_t.
            let rc = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, len) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            bail!(
                "failed to preallocate {size_bytes} bytes for the swap disk '{}' with fallocate: {err}; cang does not fall back to a sparse file",
                path.display()
            );
        }

        let metadata = file
            .metadata()
            .with_context(|| format!("failed to stat the swap disk '{}'", path.display()))?;
        if !metadata.is_file() || metadata.len() != size_bytes {
            bail!(
                "the swap disk '{}' has length {} after preallocation, expected {size_bytes}",
                path.display(),
                metadata.len()
            );
        }
        let allocated = metadata.blocks().saturating_mul(512);
        if allocated < size_bytes {
            bail!(
                "the swap disk '{}' is sparse after fallocate ({allocated} of {size_bytes} bytes allocated); cang does not use a sparse swap disk",
                path.display()
            );
        }
        Ok(())
    })();

    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

/// The host-side description of an allocated swap disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SwapDisk {
    pub(crate) path: PathBuf,
    pub(crate) size_bytes: u64,
}

impl SwapDisk {
    pub(crate) fn attachment(&self) -> DiskAttachment {
        DiskAttachment {
            id: SWAP_DISK_ID.to_owned(),
            path: self.path.clone(),
            read_only: false,
        }
    }
}

/// Owns the ephemeral swap file for the life of one launch.
///
/// Dropping it unlinks the path. For an attached launch that is after the VM
/// worker exits; for a detached launch it is after the worker has already
/// opened the block device, so the open descriptor keeps the guest's swap
/// visible while the host path is gone (and the helper also removes it after
/// the VM exits).
#[derive(Debug)]
pub(crate) struct SwapDiskGuard {
    disk: SwapDisk,
}

impl SwapDiskGuard {
    pub(crate) fn disk(&self) -> &SwapDisk {
        &self.disk
    }

    pub(crate) fn attachment(&self) -> DiskAttachment {
        self.disk.attachment()
    }
}

impl Drop for SwapDiskGuard {
    fn drop(&mut self) {
        match fs::remove_file(&self.disk.path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(
                path = %self.disk.path.display(),
                "failed to remove ephemeral swap disk: {err}"
            ),
        }
    }
}

fn op_args(path: &Path, size_bytes: u64) -> Vec<OsString> {
    vec![
        OsString::from("internal"),
        OsString::from(INTERNAL_ARG),
        path.as_os_str().to_owned(),
        OsString::from(size_bytes.to_string()),
    ]
}

fn op_command(path: &Path, size_bytes: u64) -> Result<Command> {
    let exe = std::env::current_exe()
        .context("failed to resolve the cang executable for the swap disk operation")?;
    let mut command = Command::new(exe);
    command.args(op_args(path, size_bytes));
    namespace::wrap(&mut command)
        .context("cang cannot allocate its swap disk without a usable keep-id user namespace")?;
    Ok(command)
}

fn allocate_in_namespace(path: &Path, size_bytes: u64) -> Result<()> {
    let output = op_command(path, size_bytes)?.output().with_context(|| {
        format!(
            "failed to run the swap disk allocator for '{}'",
            path.display()
        )
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        bail!(
            "failed to allocate the swap disk '{}': the swap disk helper exited with {}",
            path.display(),
            output.status
        );
    }
    bail!(
        "failed to allocate the swap disk '{}': {detail}",
        path.display()
    )
}

/// Allocate the ephemeral swap disk for one launch inside its task state
/// directory.
pub(crate) fn prepare(task_state_dir: &Path, size_bytes: u64) -> Result<SwapDiskGuard> {
    validate_size_bytes(size_bytes)?;
    if !task_state_dir.is_dir() {
        bail!(
            "swap disk task state directory '{}' is not a directory",
            task_state_dir.display()
        );
    }
    reject_memory_backed_filesystem(task_state_dir)?;
    let path = task_state_dir.join(SWAP_DISK_FILE_NAME);
    // The child owns allocation failures and only removes a file it created;
    // never unlink an existing path here.
    allocate_in_namespace(&path, size_bytes)?;
    // Verify from the parent too, before handing the path to libkrun. The
    // parent can stat the file even when the worker id owns it.
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) => {
            let _ = fs::remove_file(&path);
            return Err(err).with_context(|| {
                format!(
                    "failed to inspect the allocated swap disk '{}'",
                    path.display()
                )
            });
        }
    };
    let allocated = metadata.blocks().saturating_mul(512);
    if !metadata.is_file() || metadata.len() != size_bytes || allocated < size_bytes {
        let _ = fs::remove_file(&path);
        bail!(
            "the swap disk '{}' was not allocated as a full {size_bytes}-byte file (length {}, allocated {allocated}); cang does not use a sparse swap disk",
            path.display(),
            metadata.len()
        );
    }
    Ok(SwapDiskGuard {
        disk: SwapDisk { path, size_bytes },
    })
}

fn available_space_bytes(path: &Path) -> Result<u64> {
    let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a NUL-terminated byte string that outlives the call,
    // and `stat` is a valid, writable `statvfs` buffer.
    let rc = unsafe { libc::statvfs(bytes.as_ptr() as *const libc::c_char, &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error()).with_context(|| {
            format!(
                "failed to read free space for the swap disk directory '{}'",
                path.display()
            )
        });
    }
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Best-effort swap disk for the default launch: derives `ram / 2` (16 GiB cap)
/// within a quarter of the filesystem's free space, and falls back to zram-only
/// swap with a warning when no swap file can be allocated. Never fails a launch.
pub(crate) fn prepare_auto(task_state_dir: &Path, ram_bytes: u64) -> Option<SwapDiskGuard> {
    if let Err(err) = reject_memory_backed_filesystem(task_state_dir) {
        eprintln!("cang: automatic swap disk skipped: {err:#}; continuing with zram swap only");
        return None;
    }
    let available = match available_space_bytes(task_state_dir) {
        Ok(available) => available,
        Err(err) => {
            eprintln!("cang: automatic swap disk skipped: {err:#}; continuing with zram swap only");
            return None;
        }
    };
    let Some(size_bytes) = derived_auto_size_bytes(ram_bytes, available) else {
        eprintln!(
            "cang: automatic swap disk skipped: only {available} bytes free on the task state filesystem (too little for a >=1 MiB swap disk within the free-space budget); continuing with zram swap only"
        );
        return None;
    };
    match prepare(task_state_dir, size_bytes) {
        Ok(guard) => Some(guard),
        Err(err) => {
            eprintln!(
                "cang: automatic swap disk unavailable: {err:#}; continuing with zram swap only"
            );
            None
        }
    }
}

/// The internal child: allocate one swap file, here, as the id this process
/// already runs as inside the keep-id namespace.
pub(crate) fn run_internal(args: Vec<OsString>) -> Result<()> {
    let mut args = args.into_iter();
    let path = args.next().ok_or_else(|| {
        anyhow!("expected internal {INTERNAL_ARG} <path> <size-bytes>, got 0 argument(s)")
    })?;
    let size = args.next().ok_or_else(|| {
        anyhow!("expected internal {INTERNAL_ARG} <path> <size-bytes>, got 1 argument(s)")
    })?;
    if args.next().is_some() {
        bail!("expected internal {INTERNAL_ARG} <path> <size-bytes>, got extra arguments");
    }
    let path = PathBuf::from(path);
    let size_text = size.to_string_lossy();
    let size_bytes = size_text.parse::<u64>().map_err(|_| {
        anyhow!(
            "swap disk size '{size_text}' is not a byte count; the parent must pass the parsed u64"
        )
    })?;
    allocate_file(&path, size_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn cli_size_uses_the_shared_grammar_and_requires_page_alignment() {
        assert_eq!(parse_cli_size("16G").unwrap(), 16 * 1024 * 1024 * 1024);
        assert_eq!(parse_cli_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_cli_size("1M").unwrap(), 1024 * 1024);
        assert_eq!(parse_cli_size("2MiB").unwrap(), 2 * 1024 * 1024);
        for bad in [
            "",
            "0",
            "-1",
            "+1",
            "1.5G",
            "1GB",
            "4K",
            "4096",
            "1048577",
            "18446744073709551616",
            "8E",
        ] {
            assert!(
                parse_cli_size(bad).is_err(),
                "swap disk size {bad:?} must be refused"
            );
        }
    }

    #[test]
    fn size_validation_rejects_too_small_unaligned_and_off_t_overflow() {
        assert!(validate_size_bytes(1024 * 1024).is_ok());
        assert!(validate_size_bytes(1024 * 1024 * 4).is_ok());
        assert!(validate_size_bytes(1).is_err());
        assert!(validate_size_bytes(4096).is_err());
        assert!(validate_size_bytes(1024 * 1024 - 4096).is_err());
        assert!(validate_size_bytes(1024 * 1024 + 1).is_err());
        assert!(validate_size_bytes((i64::MAX as u64) + 1).is_err());
    }

    #[test]
    fn memory_backed_filesystems_are_refused_and_disk_backed_ones_are_not() {
        assert_eq!(memory_backed_filesystem(TMPFS_MAGIC), Some("tmpfs"));
        assert_eq!(memory_backed_filesystem(RAMFS_MAGIC), Some("ramfs"));
        assert_eq!(memory_backed_filesystem(0xEF53), None);
        assert_eq!(memory_backed_filesystem(0x9123_683E), None);
    }

    #[test]
    fn allocate_file_preallocates_a_private_non_sparse_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("swap.raw");
        let size = 2 * 1024 * 1024;
        allocate_file(&path, size).expect("swap file should allocate");

        let metadata = fs::symlink_metadata(&path).expect("swap metadata");
        assert!(metadata.is_file());
        assert_eq!(metadata.len(), size);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert!(
            metadata.blocks().saturating_mul(512) >= size,
            "fallocate must allocate all blocks, not produce a sparse file"
        );
        assert!(
            allocate_file(&path, size).is_err(),
            "O_EXCL must refuse reuse"
        );
        let metadata_after = fs::symlink_metadata(&path).expect("swap metadata after error");
        assert_eq!(
            metadata_after.len(),
            size,
            "a refused reuse must not truncate"
        );
    }

    #[test]
    fn allocate_file_cleans_up_its_own_failed_creation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("swap.raw");
        // The size is invalid before the path is created.
        assert!(allocate_file(&path, 4096).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn allocate_file_does_not_replace_a_symlink_or_existing_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target");
        fs::write(&target, b"keep").expect("target");
        let link = temp.path().join("swap.raw");
        symlink(&target, &link).expect("symlink");
        assert!(allocate_file(&link, 1024 * 1024).is_err());
        assert_eq!(fs::read(&target).expect("target bytes"), b"keep");
        assert!(
            fs::symlink_metadata(&link).is_ok(),
            "the symlink is untouched"
        );
    }

    #[test]
    fn attachment_uses_the_exact_cang_swap_serial_and_is_writable() {
        let disk = SwapDisk {
            path: PathBuf::from("/state/task/swap.raw"),
            size_bytes: 16 * 1024 * 1024 * 1024,
        };
        let attachment = disk.attachment();
        assert_eq!(attachment.id, "cang-swap");
        assert_eq!(attachment.path, PathBuf::from("/state/task/swap.raw"));
        assert!(!attachment.read_only);
    }

    #[test]
    fn allocated_swap_file_disables_cow_and_compression() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("swap.raw");
        allocate_file(&path, 1024 * 1024).expect("swap file");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("reopen swap file");
        let flags = read_fs_flags(&file, &path).expect("read flags");
        assert_ne!(flags & FS_NOCOW_FL, 0, "FS_NOCOW_FL must be set");
        assert_eq!(flags & FS_COMPR_FL, 0, "FS_COMPR_FL must be clear");
    }

    #[test]
    fn cli_policy_accepts_off_auto_and_explicit_sizes() {
        assert_eq!(parse_cli_policy("off").unwrap(), SwapDiskPolicy::Off);
        assert_eq!(parse_cli_policy("OFF").unwrap(), SwapDiskPolicy::Off);
        assert_eq!(parse_cli_policy(" auto ").unwrap(), SwapDiskPolicy::Auto);
        assert_eq!(
            parse_cli_policy("2G").unwrap(),
            SwapDiskPolicy::Explicit(2 * 1024 * 1024 * 1024)
        );
        assert!(parse_cli_policy("0").is_err());
    }

    #[test]
    fn derived_auto_size_is_half_ram_capped_at_16gib_and_bounded_by_free_space() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(
            derived_auto_size_bytes(2 * GIB, 100 * GIB),
            Some(GIB),
            "2 GiB guest RAM gets 1 GiB (matches the tested 2G+1G arm)"
        );
        assert_eq!(
            derived_auto_size_bytes(25 * GIB, 100 * GIB),
            Some(12 * GIB + 512 * 1024 * 1024)
        );
        assert_eq!(derived_auto_size_bytes(40 * GIB, 100 * GIB), Some(16 * GIB));
        assert_eq!(derived_auto_size_bytes(64 * GIB, 100 * GIB), Some(16 * GIB));
        assert_eq!(
            derived_auto_size_bytes(16 * GIB, 8 * GIB),
            Some(2 * GIB),
            "free-space budget of one quarter of 8 GiB clamps 8 GiB down to 2 GiB"
        );
        assert_eq!(derived_auto_size_bytes(2 * GIB, 3 * 1024 * 1024), None);
        assert_eq!(
            derived_auto_size_bytes(2 * GIB, 100 * GIB - 4095),
            Some(GIB),
            "desired size is already page-aligned and smaller than the budget"
        );
        assert_eq!(
            derived_auto_size_bytes(2 * GIB, 20 * 1024 * 1024 + 4095),
            Some(5 * 1024 * 1024),
            "clamped budget is rounded down to a 4 KiB multiple"
        );
    }

    #[test]
    fn guard_drop_removes_the_ephemeral_swap_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("swap.raw");
        allocate_file(&path, 1024 * 1024).expect("swap file");
        assert!(path.exists());
        let guard = SwapDiskGuard {
            disk: SwapDisk {
                path: path.clone(),
                size_bytes: 1024 * 1024,
            },
        };
        drop(guard);
        assert!(!path.exists(), "the guard unlinks the swap file on drop");
    }

    #[test]
    fn internal_op_args_name_the_allocator_and_parsed_size() {
        let args = op_args(Path::new("/state/task/swap.raw"), 1024 * 1024);
        assert_eq!(
            args,
            vec![
                OsString::from("internal"),
                OsString::from("swap-disk-op"),
                OsString::from("/state/task/swap.raw"),
                OsString::from("1048576"),
            ]
        );
    }
}
