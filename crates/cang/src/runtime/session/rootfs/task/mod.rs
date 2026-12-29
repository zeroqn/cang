use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::runtime::host_tools::{RuntimeTool, runtime_tool_program};
use crate::runtime::launch::plan::ImageSelection;
use crate::runtime::maintenance::namespace;
use crate::runtime::session::profile::{
    DisabledRootfsMaterializationRecorder, RootfsMaterializationRecorder,
};
use crate::runtime::session::rootfs::image_source::{
    self, HostImageSource, ImageSourceCacheProfile, ImageSourceClient, OciProcessConfig,
};
use crate::task_rootfs::TaskRootfsBackend;

const TASKS_DIR: &str = "tasks";
const BTRFS_ROOTFS_DIR: &str = "rootfs-btrfs-snapshot";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskRootfsHandle {
    task_id: String,
    task_dir: PathBuf,
    rootfs_path: PathBuf,
    backend: TaskRootfsBackend,
    selected_image_reference: String,
    image_digest: Option<String>,
    process_config: OciProcessConfig,
    cache_profile: ImageSourceCacheProfile,
    preserve_debug: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CleanupResult {
    Removed,
    Preserved(PathBuf),
}

pub(crate) struct TaskRootfsLease<C: BtrfsRootfsCommands> {
    handle: Option<TaskRootfsHandle>,
    commands: C,
}

impl<C: BtrfsRootfsCommands> TaskRootfsLease<C> {
    pub(crate) fn new(handle: TaskRootfsHandle, commands: C) -> Self {
        Self {
            handle: Some(handle),
            commands,
        }
    }

    pub(crate) fn handle(&self) -> &TaskRootfsHandle {
        self.handle
            .as_ref()
            .expect("task rootfs lease must hold handle until cleanup or preserve")
    }

    pub(crate) fn cleanup(mut self) -> Result<CleanupResult> {
        let handle = self
            .handle
            .take()
            .expect("task rootfs lease must hold handle until cleanup");
        handle.cleanup_state(&self.commands)
    }

    pub(crate) fn preserve(mut self) -> CleanupResult {
        let handle = self
            .handle
            .take()
            .expect("task rootfs lease must hold handle until cleanup or preserve");
        CleanupResult::Preserved(handle.rootfs_path)
    }
}

impl<C: BtrfsRootfsCommands> Drop for TaskRootfsLease<C> {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        if handle.preserve_debug {
            return;
        }
        if let Err(err) = cleanup_task_dir(&handle.task_dir, &self.commands) {
            eprintln!(
                "cang: best-effort task rootfs cleanup failed for '{}': {err:#}",
                handle.task_dir.display()
            );
        }
    }
}

impl TaskRootfsHandle {
    #[cfg(test)]
    pub(crate) fn new_for_test(spec: TaskRootfsHandleTestSpec) -> Self {
        Self {
            task_id: spec.task_id,
            task_dir: spec.task_dir,
            rootfs_path: spec.rootfs_path,
            backend: spec.backend,
            selected_image_reference: spec.selected_image_reference,
            image_digest: spec.image_digest,
            process_config: spec.process_config,
            cache_profile: spec.cache_profile,
            preserve_debug: spec.preserve_debug,
        }
    }

    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub(crate) fn task_dir(&self) -> &Path {
        &self.task_dir
    }

    pub(crate) fn rootfs_path(&self) -> &Path {
        &self.rootfs_path
    }

    pub(crate) fn backend(&self) -> TaskRootfsBackend {
        self.backend
    }

    pub(crate) fn selected_image_reference(&self) -> &str {
        &self.selected_image_reference
    }

    pub(crate) fn image_digest(&self) -> Option<&str> {
        self.image_digest.as_deref()
    }

    pub(crate) fn process_config(&self) -> &OciProcessConfig {
        &self.process_config
    }

    pub(crate) fn cache_profile(&self) -> &ImageSourceCacheProfile {
        &self.cache_profile
    }

    pub(crate) fn cleanup_state(
        self,
        commands: &impl BtrfsRootfsCommands,
    ) -> Result<CleanupResult> {
        if self.preserve_debug {
            return Ok(CleanupResult::Preserved(self.rootfs_path));
        }
        cleanup_task_dir(&self.task_dir, commands)?;
        Ok(CleanupResult::Removed)
    }

    pub(crate) fn preserve_debug_hint(&self) -> String {
        format!(
            "btrfs snapshot task rootfs is preserved; delete it with `cang unshare -- btrfs subvolume delete '{}'` before deleting '{}'. If deletion is denied, inspect the mount with `findmnt -T '{}' -o TARGET,SOURCE,FSTYPE,OPTIONS` and enable the btrfs `user_subvol_rm_allowed` mount option for rootless subvolume cleanup.",
            self.rootfs_path.display(),
            self.task_dir.display(),
            self.rootfs_path.display()
        )
    }
}

#[cfg(test)]
pub(crate) struct TaskRootfsHandleTestSpec {
    pub(crate) task_id: String,
    pub(crate) task_dir: PathBuf,
    pub(crate) rootfs_path: PathBuf,
    pub(crate) backend: TaskRootfsBackend,
    pub(crate) selected_image_reference: String,
    pub(crate) image_digest: Option<String>,
    pub(crate) process_config: OciProcessConfig,
    pub(crate) cache_profile: ImageSourceCacheProfile,
    pub(crate) preserve_debug: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct TaskRootfsManager {
    state_root: PathBuf,
    image_cache_root: PathBuf,
}

impl TaskRootfsManager {
    pub(crate) fn new(state_root: PathBuf, image_cache_root: PathBuf) -> Self {
        Self {
            state_root,
            image_cache_root,
        }
    }

    pub(crate) fn materialize_btrfs_from_source(
        &self,
        selection: &ImageSelection,
        task_id: &str,
        preserve_debug: bool,
        btrfs: &impl BtrfsRootfsCommands,
    ) -> Result<TaskRootfsHandle> {
        let mut profile = DisabledRootfsMaterializationRecorder;
        self.materialize_btrfs_from_source_profiled(
            selection,
            task_id,
            preserve_debug,
            &HostImageSource,
            btrfs,
            &mut profile,
        )
    }

    pub(in crate::runtime::session) fn materialize_btrfs_from_source_profiled(
        &self,
        selection: &ImageSelection,
        task_id: &str,
        preserve_debug: bool,
        source: &impl ImageSourceClient,
        btrfs: &impl BtrfsRootfsCommands,
        profile: &mut impl RootfsMaterializationRecorder,
    ) -> Result<TaskRootfsHandle> {
        let task_dir = self.state_root.join(TASKS_DIR).join(task_id);
        profile.measure_result("task_rootfs_materialization:reset_task_dir", || {
            reset_task_dir(&task_dir, btrfs)
        })?;
        let rootfs_path = task_dir.join(BTRFS_ROOTFS_DIR);

        let source_rootfs = image_source::materialize_btrfs_source_rootfs_profiled(
            selection,
            &rootfs_path,
            &self.image_cache_root,
            source,
            btrfs,
            profile,
            None,
        )
        .map_err(|err| {
            cleanup_after_materialization_failure(&task_dir, btrfs, preserve_debug, err)
        })?;

        Ok(TaskRootfsHandle {
            task_id: task_id.to_owned(),
            task_dir,
            rootfs_path: source_rootfs.rootfs_path,
            backend: TaskRootfsBackend::BtrfsSnapshot,
            selected_image_reference: source_rootfs.selected_reference,
            image_digest: source_rootfs.image_digest,
            process_config: source_rootfs.process_config,
            cache_profile: source_rootfs.cache_profile,
            preserve_debug,
        })
    }
}

pub(crate) trait BtrfsRootfsCommands {
    fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()>;
    fn snapshot_btrfs_subvolume(&self, source: &Path, destination: &Path) -> Result<()>;
    fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()>;
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostBtrfsRootfsCommands;

impl BtrfsRootfsCommands for HostBtrfsRootfsCommands {
    fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        if let Some(parent) = subvolume.parent() {
            create_traversable_dir_all(parent)?;
        }
        run_btrfs_subvolume_in_namespace("create", &[subvolume])
    }

    fn snapshot_btrfs_subvolume(&self, source: &Path, destination: &Path) -> Result<()> {
        run_btrfs_subvolume_in_namespace("snapshot", &[source, destination])
    }

    fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        run_btrfs_subvolume_in_namespace("delete", &[subvolume])
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct UnsharedBtrfsRootfsCommands;

impl BtrfsRootfsCommands for UnsharedBtrfsRootfsCommands {
    fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        if let Some(parent) = subvolume.parent() {
            create_traversable_dir_all(parent)?;
        }
        run_btrfs_subvolume("create", &[subvolume])
    }

    fn snapshot_btrfs_subvolume(&self, source: &Path, destination: &Path) -> Result<()> {
        run_btrfs_subvolume("snapshot", &[source, destination])
    }

    fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        run_btrfs_subvolume("delete", &[subvolume])
    }
}

pub(crate) fn snapshot_mounted_rootfs(
    source: &Path,
    destination: &Path,
    commands: &impl BtrfsRootfsCommands,
) -> Result<()> {
    if let Some(parent) = destination.parent() {
        create_traversable_dir_all(parent)?;
    }
    match commands.snapshot_btrfs_subvolume(source, destination) {
        Ok(()) => {
            ensure_traversable_dir(destination)?;
            Ok(())
        }
        Err(snapshot_err) => {
            // A legacy cache entry can be a plain directory rather than a btrfs
            // subvolume; copy it in the keep-id namespace so it remains usable.
            let not_a_subvolume = format!("{snapshot_err:#}")
                .to_ascii_lowercase()
                .contains("not a btrfs subvolume");
            if not_a_subvolume && !destination.exists() && source.is_dir() {
                let args = vec![
                    "-a".to_owned(),
                    "--".to_owned(),
                    source.display().to_string(),
                    destination.display().to_string(),
                ];
                if namespace::run_program_checked("cp", &args).is_ok() {
                    ensure_traversable_dir(destination)?;
                    return Ok(());
                }
            }
            Err(snapshot_err).with_context(|| {
                format!(
                    "cang btrfs-snapshot task rootfs requires the source and task state on snapshot-compatible btrfs subvolumes; failed to snapshot '{}' to '{}' (run it inside cang's keep-id namespace with `cang unshare -- ...` if invoked manually)",
                    source.display(),
                    destination.display()
                )
            })
        }
    }
}

/// Creates `path` and any missing parents, making each directory created here
/// mode 0755 regardless of the caller's umask so other host processes (and
/// `find_cang_guest_init` in particular) can traverse the staging and rootfs
/// trees.
pub(crate) fn create_traversable_dir_all(path: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    bail!(
                        "cang directory path '{}' is not a directory",
                        current.display()
                    );
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                missing.push(current.clone());
                let Some(parent) = current.parent() else {
                    break;
                };
                if parent == current {
                    break;
                }
                current = parent.to_path_buf();
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect '{}'", current.display()));
            }
        }
    }
    for dir in missing.into_iter().rev() {
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to create '{}'", dir.display()));
            }
        }
        ensure_traversable_dir(&dir)?;
    }
    Ok(())
}

/// Makes an existing directory traversable by others (mode bits 0755) while
/// preserving special bits. A directory owned by a subordinate id cannot be
/// chmodded from the invoking uid; snapshots inherit 0755 from the extracted
/// rootfs, and the extraction child sets it inside the namespace.
pub(crate) fn ensure_traversable_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat '{}'", path.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Ok(());
    }
    let mode = meta.permissions().mode();
    if mode & 0o755 == 0o755 {
        return Ok(());
    }
    match fs::set_permissions(path, fs::Permissions::from_mode((mode & 0o7777) | 0o755)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::debug!(
                path = %path.display(),
                "skipping traversable-mode fix on a directory owned by another id"
            );
            Ok(())
        }
        Err(err) => Err(err)
            .with_context(|| format!("failed to make directory '{}' traversable", path.display())),
    }
}

pub(in crate::runtime::session) fn cleanup_task_rootfs_dir(
    task_dir: &Path,
    commands: &impl BtrfsRootfsCommands,
) -> Result<()> {
    cleanup_task_dir(task_dir, commands)
}

fn cleanup_after_materialization_failure(
    task_dir: &Path,
    commands: &impl BtrfsRootfsCommands,
    preserve_debug: bool,
    err: anyhow::Error,
) -> anyhow::Error {
    if preserve_debug {
        return err.context(format!(
            "preserved partial cang task rootfs state at '{}'",
            task_dir.display()
        ));
    }
    match cleanup_task_dir(task_dir, commands) {
        Ok(()) => err,
        Err(cleanup_err) => cleanup_err.context(format!(
            "failed to clean partial cang task rootfs after materialization error: {err:#}"
        )),
    }
}

fn reset_task_dir(task_dir: &Path, commands: &impl BtrfsRootfsCommands) -> Result<()> {
    if task_dir.exists() {
        cleanup_task_dir(task_dir, commands).with_context(|| {
            format!(
                "failed to reset stale cang task rootfs directory '{}'",
                task_dir.display()
            )
        })?;
    }
    Ok(())
}

fn cleanup_task_dir(task_dir: &Path, commands: &impl BtrfsRootfsCommands) -> Result<()> {
    if !task_dir.exists() {
        return Ok(());
    }
    let btrfs_rootfs = task_dir.join(BTRFS_ROOTFS_DIR);
    if btrfs_rootfs.exists() {
        commands
            .delete_btrfs_subvolume(&btrfs_rootfs)
            .with_context(|| btrfs_subvolume_delete_failure_hint(&btrfs_rootfs, task_dir))
            .with_context(|| {
                format!(
                    "failed to delete btrfs snapshot task rootfs '{}'",
                    btrfs_rootfs.display()
                )
            })?;
    }
    remove_task_rootfs_tree(task_dir).with_context(|| {
        format!(
            "failed to remove cang task rootfs directory '{}'",
            task_dir.display()
        )
    })
}

fn run_btrfs_subvolume_in_namespace(action: &str, paths: &[&Path]) -> Result<()> {
    let mut args = vec!["subvolume".to_owned(), action.to_owned()];
    args.extend(paths.iter().map(|path| path.display().to_string()));
    let program: OsString = runtime_tool_program(RuntimeTool::Btrfs);
    namespace::run_program_checked(program, &args).with_context(|| {
        format!("failed to run btrfs subvolume {action} in cang's keep-id namespace")
    })
}

fn run_btrfs_subvolume(action: &str, paths: &[&Path]) -> Result<()> {
    let output = Command::new(runtime_tool_program(RuntimeTool::Btrfs))
        .arg("subvolume")
        .arg(action)
        .args(paths)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow!("btrfs is not installed or not available on PATH")
            }
            _ => err.into(),
        })
        .with_context(|| format!("failed to run btrfs subvolume {action}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("btrfs subvolume {action} failed: {}", stderr.trim());
    }
    Ok(())
}

fn btrfs_subvolume_delete_failure_hint(rootfs: &Path, task_dir: &Path) -> String {
    format!(
        "btrfs-snapshot cleanup uses `btrfs subvolume delete`, which is fast but requires root/CAP_SYS_ADMIN unless the host btrfs mount allows user-owned subvolume removal. For rootless cleanup, enable the btrfs `user_subvol_rm_allowed` mount option on the filesystem containing this task rootfs. Inspect the relevant mount with `findmnt -T '{}' -o TARGET,SOURCE,FSTYPE,OPTIONS`; add `user_subvol_rm_allowed` to the OPTIONS for the matching btrfs entry in /etc/fstab; then remount with `sudo mount -o remount,user_subvol_rm_allowed <mountpoint>`. After remounting, retry manual cleanup with `cang unshare -- btrfs subvolume delete '{}'` and then remove the task state dir '{}' if it remains",
        rootfs.display(),
        rootfs.display(),
        task_dir.display()
    )
}

fn remove_task_rootfs_tree(root: &Path) -> Result<()> {
    make_directories_owner_writable(root)?;
    fs::remove_dir_all(root)?;
    Ok(())
}

fn make_directories_owner_writable(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat '{}'", path.display()))?;
    if !metadata.is_dir() {
        return Ok(());
    }

    let mode = metadata.permissions().mode();
    if mode & 0o200 == 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700)).with_context(|| {
            format!(
                "failed to make cang task rootfs directory writable '{}'",
                path.display()
            )
        })?;
    }

    for entry in
        fs::read_dir(path).with_context(|| format!("failed to read '{}'", path.display()))?
    {
        make_directories_owner_writable(&entry?.path())?;
    }
    Ok(())
}

pub(crate) fn new_task_id(workspace_slug: &str) -> String {
    format!(
        "{}-{}-{}",
        workspace_slug,
        std::process::id(),
        monotonic_nanos()
    )
}

fn monotonic_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
fn copy_rootfs_tree(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)
        .with_context(|| format!("failed to stat '{}'", source.display()))?;
    if metadata.is_dir() {
        fs::create_dir_all(destination)
            .with_context(|| format!("failed to create '{}'", destination.display()))?;
        for entry in fs::read_dir(source)
            .with_context(|| format!("failed to read '{}'", source.display()))?
        {
            let entry = entry?;
            copy_rootfs_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        fs::set_permissions(
            destination,
            fs::Permissions::from_mode(metadata.permissions().mode()),
        )?;
    } else if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, destination)?;
        fs::set_permissions(
            destination,
            fs::Permissions::from_mode(metadata.permissions().mode()),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
