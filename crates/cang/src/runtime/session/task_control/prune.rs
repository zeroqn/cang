//! `cang tasks prune orphan`: remove task state directories that `cang ps` does
//! not report as running.
//!
//! Two shapes are eligible:
//! - a directory with an `active-task` record whose recorded VM process is
//!   already `Stale` or `PidReused` (the same predicate `cang kill` and the
//!   workspace launch gate use to treat a task as gone);
//! - a directory with no `active-task` record whose modification time is older
//!   than `--min-age-secs`, with no process fd/cwd/root reference or mount point
//!   inside it. The age and liveness guards protect a launch between rootfs
//!   preparation and `write_active_task`.
//!
//! Removal runs in cang's keep-id user namespace so btrfs snapshot deletion and
//! subordinate-id-owned files in the task rootfs tree succeed without root on
//! the host.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::runtime::maintenance::namespace;
use crate::runtime::session::rootfs::task::{HostBtrfsRootfsCommands, cleanup_task_rootfs_dir};

use super::{
    ActiveTaskStatus, PROC_ROOT, ProcessInspector, ProcfsInspector, active_record_path,
    is_non_workspace_state_dir, read_active_task_record,
};

pub(crate) const DEFAULT_ORPHAN_MIN_AGE_SECS: u64 = 600;
pub(crate) const PRUNE_INTERNAL_ARG: &str = "prune-task-dir";

/// Run the child half of orphan pruning inside the keep-id namespace.
pub(crate) fn run_prune_internal(args: Vec<OsString>) -> Result<()> {
    let mut iter = args.into_iter();
    let Some(path) = iter.next() else {
        bail!("expected internal {PRUNE_INTERNAL_ARG} <tasks-dir/task-dir>, got no arguments");
    };
    if iter.next().is_some() {
        bail!("expected internal {PRUNE_INTERNAL_ARG} <tasks-dir/task-dir>, got extra arguments");
    }
    let path = validate_internal_prune_path(Path::new(&path))?;
    cleanup_task_rootfs_dir(&path, &HostBtrfsRootfsCommands)
}

/// Refuse anything except a real (non-symlink) directory directly inside a
/// real `tasks` directory.
fn validate_internal_prune_path(path: &Path) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot stat candidate task directory '{}'", path.display()))?;
    if !metadata.file_type().is_dir() {
        bail!(
            "refusing to remove '{}' through internal {PRUNE_INTERNAL_ARG}: not a non-symlink directory",
            path.display()
        );
    }
    let parent = path.parent().ok_or_else(|| {
        anyhow!(
            "candidate task directory '{}' has no parent",
            path.display()
        )
    })?;
    if parent.file_name() != Some(OsStr::new("tasks")) {
        bail!(
            "refusing to remove '{}': parent '{}' is not a 'tasks' directory",
            path.display(),
            parent.display()
        );
    }
    let parent_meta = fs::symlink_metadata(parent).with_context(|| {
        format!(
            "cannot stat candidate tasks directory '{}'",
            parent.display()
        )
    })?;
    if !parent_meta.file_type().is_dir() {
        bail!(
            "refusing to remove '{}': parent '{}' is not a non-symlink directory",
            path.display(),
            parent.display()
        );
    }
    Ok(path.to_path_buf())
}

pub(crate) fn prune_orphan_tasks(
    app_dir: &Path,
    dry_run: bool,
    min_age: Duration,
) -> Result<String> {
    prune_orphan_tasks_with(
        app_dir,
        dry_run,
        min_age,
        SystemTime::now(),
        &ProcfsInspector,
        Path::new(PROC_ROOT),
        &remove_orphan_task_dir_in_namespace,
    )
}

fn prune_orphan_tasks_with(
    app_dir: &Path,
    dry_run: bool,
    min_age: Duration,
    now: SystemTime,
    inspector: &impl ProcessInspector,
    proc_root: &Path,
    cleaner: &dyn Fn(&Path) -> Result<()>,
) -> Result<String> {
    let mut lines = Vec::new();
    let mut candidates = Vec::new();
    let mut skipped = 0usize;
    let mut failures = 0usize;

    if app_dir.is_dir() {
        for workspace_entry in fs::read_dir(app_dir)
            .with_context(|| format!("cannot read cang state directory '{}'", app_dir.display()))?
        {
            let workspace_entry = workspace_entry?;
            let file_type = workspace_entry.file_type()?;
            let name = workspace_entry.file_name();
            if !file_type.is_dir() || is_non_workspace_state_dir(Some(&name)) {
                continue;
            }
            let tasks_dir = workspace_entry.path().join("tasks");
            let Ok(tasks_meta) = fs::symlink_metadata(&tasks_dir) else {
                continue;
            };
            if !tasks_meta.file_type().is_dir() {
                continue;
            }

            let mut task_entries = fs::read_dir(&tasks_dir)
                .with_context(|| format!("cannot read tasks directory '{}'", tasks_dir.display()))?
                .collect::<std::io::Result<Vec<_>>>()?;
            task_entries.sort_by_key(|entry| entry.file_name());

            for entry in task_entries {
                let task_dir = entry.path();
                if !entry.file_type()?.is_dir() {
                    lines.push(format!(
                        "SKIP {} (not a non-symlink directory)",
                        task_dir.display()
                    ));
                    skipped += 1;
                    continue;
                }
                match classify_orphan(&task_dir, min_age, now, inspector, proc_root) {
                    Ok(OrphanClass::Prune(reason)) => {
                        candidates.push((task_dir, reason));
                    }
                    Ok(OrphanClass::Skip(reason)) => {
                        lines.push(format!("SKIP {} ({reason})", task_dir.display()));
                        skipped += 1;
                    }
                    Err(err) => {
                        lines.push(format!("SKIP {} ({err:#})", task_dir.display()));
                        skipped += 1;
                    }
                }
            }
        }
    }

    let mut removed = 0usize;
    for (task_dir, reason) in candidates {
        if dry_run {
            lines.push(format!("WOULD PRUNE {} ({reason})", task_dir.display()));
            continue;
        }
        match cleaner(&task_dir) {
            Ok(()) => {
                lines.push(format!("PRUNED {} ({reason})", task_dir.display()));
                removed += 1;
            }
            Err(err) => {
                failures += 1;
                lines.push(format!("FAILED {} ({err:#})", task_dir.display()));
            }
        }
    }

    let summary = if dry_run {
        let would = lines
            .iter()
            .filter(|l| l.starts_with("WOULD PRUNE "))
            .count();
        format!(
            "Would prune {would} orphan task director{}; skipped {skipped}.\n",
            if would == 1 { "y" } else { "ies" }
        )
    } else {
        format!(
            "Pruned {removed} orphan task director{}; skipped {skipped}; failed {failures}.\n",
            if removed == 1 { "y" } else { "ies" }
        )
    };
    let report = if lines.is_empty() {
        summary
    } else {
        format!("{}\n{summary}", lines.join("\n"))
    };
    if failures > 0 {
        return Err(anyhow!(report));
    }
    Ok(report)
}

enum OrphanClass {
    Prune(&'static str),
    Skip(&'static str),
}

fn classify_orphan(
    task_dir: &Path,
    min_age: Duration,
    now: SystemTime,
    inspector: &impl ProcessInspector,
    proc_root: &Path,
) -> Result<OrphanClass> {
    let record_path = active_record_path(task_dir);
    match fs::symlink_metadata(&record_path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Ok(OrphanClass::Skip("active-task entry is not a regular file"));
            }
            let Ok(record) = read_active_task_record(&record_path) else {
                return Ok(OrphanClass::Skip("active-task record cannot be parsed"));
            };
            match inspector.status(&record.process) {
                ActiveTaskStatus::Running => {
                    Ok(OrphanClass::Skip("recorded VM process is running"))
                }
                ActiveTaskStatus::Unreadable => {
                    Ok(OrphanClass::Skip("recorded process identity is unreadable"))
                }
                ActiveTaskStatus::Stale => {
                    Ok(OrphanClass::Prune("recorded VM process exited (stale)"))
                }
                ActiveTaskStatus::PidReused => Ok(OrphanClass::Prune(
                    "recorded VM pid reused by another process",
                )),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let modified = fs::symlink_metadata(task_dir)?.modified()?;
            let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
            if age < min_age {
                return Ok(OrphanClass::Skip(
                    "no active-task record and recently modified",
                ));
            }
            if task_dir_in_use(task_dir, proc_root) {
                return Ok(OrphanClass::Skip(
                    "no active-task record but referenced by a process fd/cwd/root or mount",
                ));
            }
            Ok(OrphanClass::Prune("no active-task record"))
        }
        Err(err) => Err(err).context("cannot stat active-task record"),
    }
}

fn task_dir_in_use(task_dir: &Path, proc_root: &Path) -> bool {
    let Ok(canonical) = fs::canonicalize(task_dir) else {
        return true;
    };

    if let Ok(mountinfo) = fs::read_to_string(proc_root.join("self/mountinfo")) {
        for line in mountinfo.lines() {
            if let Some(point) = line.split_whitespace().nth(4) {
                let decoded = unescape_mount_field(point.as_bytes());
                let point_path = Path::new(OsStr::from_bytes(&decoded));
                if point_path.starts_with(&canonical) || point_path.starts_with(task_dir) {
                    return true;
                }
            }
        }
    }

    let Ok(procs) = fs::read_dir(proc_root) else {
        return false;
    };
    for pid_entry in procs.flatten() {
        if pid_entry
            .file_name()
            .to_str()
            .is_none_or(|s| s.parse::<u32>().is_err())
        {
            continue;
        }
        let pid_dir = pid_entry.path();
        for link_name in ["cwd", "root"] {
            if let Ok(target) = fs::read_link(pid_dir.join(link_name))
                && (target.starts_with(&canonical) || target.starts_with(task_dir))
            {
                return true;
            }
        }
        if let Ok(fds) = fs::read_dir(pid_dir.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(target) = fs::read_link(fd.path())
                    && (target.starts_with(&canonical) || target.starts_with(task_dir))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn unescape_mount_field(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && let Ok(text) = std::str::from_utf8(&bytes[i + 1..i + 4])
            && let Ok(value) = u8::from_str_radix(text, 8)
            && matches!(value, 0x20 | 0x09 | 0x0a | b'\\')
        {
            out.push(value);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn remove_orphan_task_dir_in_namespace(task_dir: &Path) -> Result<()> {
    let exe =
        std::env::current_exe().context("cannot resolve the cang executable for task cleanup")?;
    let mut command = Command::new(exe);
    command
        .arg("internal")
        .arg(PRUNE_INTERNAL_ARG)
        .arg(task_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    namespace::wrap(&mut command)
        .context("cang cannot prune orphan tasks without a usable keep-id user namespace")?;
    let output = command.output().with_context(|| {
        format!(
            "cannot run task cleanup helper for '{}'",
            task_dir.display()
        )
    })?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = detail.trim();
    if detail.is_empty() {
        bail!(
            "task cleanup helper exited with {} for '{}'",
            output.status,
            task_dir.display()
        );
    }
    bail!("{}", detail.trim_start_matches("cang internal: "));
}

#[cfg(test)]
mod tests {
    use super::super::ACTIVE_RECORD_FILE;
    use super::*;
    use crate::runtime::session::task_control::{
        ActiveTaskRecord, ProcessIdentity, current_process_identity, write_active_task_record,
    };

    struct FakeInspector;

    impl ProcessInspector for FakeInspector {
        fn status(&self, identity: &ProcessIdentity) -> ActiveTaskStatus {
            match identity.pid {
                101 => ActiveTaskStatus::Running,
                102 => ActiveTaskStatus::Stale,
                103 => ActiveTaskStatus::PidReused,
                _ => ActiveTaskStatus::Unreadable,
            }
        }
    }

    fn write_record(task_dir: &Path, pid: u32) {
        fs::create_dir_all(task_dir).expect("task dir");
        let record = ActiveTaskRecord {
            task_id: task_dir
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned(),
            workspace_slug: "ws".to_owned(),
            workspace_dir: task_dir.parent().unwrap().to_path_buf(),
            task_dir: task_dir.to_path_buf(),
            image_reference: "example/image".to_owned(),
            image_digest: None,
            started_at_unix_secs: 1,
            process: ProcessIdentity {
                pid,
                pgid: pid,
                sid: pid,
                proc_start_time_ticks: 1,
                boot_id: "boot".to_owned(),
            },
            waypipe: None,
            exec: None,
            managed: None,
        };
        write_active_task_record(&record).expect("write record");
    }

    fn fake_cleaner(path: &Path) -> Result<()> {
        fs::remove_dir_all(path)?;
        Ok(())
    }

    #[test]
    fn no_record_requires_minimum_age_and_is_pruned_when_old() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_dir = temp.path().join("cang");
        let old_dir = app_dir.join("ws/tasks/task-old");
        let fresh_dir = app_dir.join("ws/tasks/task-fresh");
        fs::create_dir_all(&old_dir).expect("old dir");
        fs::create_dir_all(&fresh_dir).expect("fresh dir");
        let now = SystemTime::now();
        fs::File::open(&old_dir)
            .expect("open old dir")
            .set_modified(now - Duration::from_secs(1200))
            .expect("set old mtime");
        fs::File::open(&fresh_dir)
            .expect("open fresh dir")
            .set_modified(now)
            .expect("set fresh mtime");

        let report = prune_orphan_tasks_with(
            &app_dir,
            false,
            Duration::from_secs(600),
            now,
            &FakeInspector,
            &temp.path().join("empty-proc"),
            &fake_cleaner,
        )
        .expect("prune");

        assert!(!old_dir.exists(), "old orphan directory removed");
        assert!(fresh_dir.exists(), "recent no-record directory kept");
        assert!(report.contains("PRUNED"), "report: {report}");
        assert!(report.contains("recently modified"), "report: {report}");
    }

    #[test]
    fn dry_run_keeps_candidates_on_disk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_dir = temp.path().join("cang");
        let dir = app_dir.join("ws/tasks/orphan");
        fs::create_dir_all(&dir).expect("dir");
        write_record(&dir, 102);

        let report = prune_orphan_tasks_with(
            &app_dir,
            true,
            Duration::from_secs(600),
            SystemTime::now(),
            &FakeInspector,
            &temp.path().join("empty-proc"),
            &fake_cleaner,
        )
        .expect("dry run");

        assert!(dir.exists());
        assert!(report.contains("WOULD PRUNE"), "report: {report}");
    }

    #[test]
    fn record_statuses_match_ps_and_kill_semantics() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_dir = temp.path().join("cang");
        let tasks = app_dir.join("ws/tasks");
        for (name, pid) in [
            ("running", 101),
            ("stale", 102),
            ("reused", 103),
            ("unreadable", 104),
        ] {
            write_record(&tasks.join(name), pid);
        }
        fs::create_dir_all(tasks.join("garbage-record")).expect("garbage dir");
        fs::write(
            tasks.join("garbage-record").join(ACTIVE_RECORD_FILE),
            "not a record",
        )
        .expect("garbage record");

        prune_orphan_tasks_with(
            &app_dir,
            false,
            Duration::from_secs(600),
            SystemTime::now(),
            &FakeInspector,
            &temp.path().join("empty-proc"),
            &fake_cleaner,
        )
        .expect("prune");

        assert!(tasks.join("running").exists(), "running task never pruned");
        assert!(tasks.join("unreadable").exists(), "unreadable process kept");
        assert!(
            tasks.join("garbage-record").exists(),
            "unparseable record kept for inspection"
        );
        assert!(!tasks.join("stale").exists());
        assert!(!tasks.join("reused").exists());
    }

    #[test]
    fn live_current_process_record_is_never_pruned_by_real_procfs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_dir = temp.path().join("cang");
        let dir = app_dir.join("ws/tasks/self-task");
        fs::create_dir_all(&dir).expect("dir");
        let record = ActiveTaskRecord {
            task_id: "self-task".to_owned(),
            workspace_slug: "ws".to_owned(),
            workspace_dir: app_dir.join("ws"),
            task_dir: dir.clone(),
            image_reference: "example/image".to_owned(),
            image_digest: None,
            started_at_unix_secs: 1,
            process: current_process_identity().expect("identity"),
            waypipe: None,
            exec: None,
            managed: None,
        };
        write_active_task_record(&record).expect("record");

        prune_orphan_tasks_with(
            &app_dir,
            false,
            Duration::ZERO,
            SystemTime::now(),
            &ProcfsInspector,
            Path::new(PROC_ROOT),
            &fake_cleaner,
        )
        .expect("prune");

        assert!(dir.exists());
    }

    #[test]
    fn symlinks_and_process_references_are_left_alone() {
        let temp = tempfile::tempdir().expect("tempdir");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("keep"), b"keep").expect("marker");
        let app_dir = temp.path().join("cang");
        let tasks = app_dir.join("ws/tasks");
        fs::create_dir_all(&tasks).expect("tasks");
        std::os::unix::fs::symlink(&outside, tasks.join("link-task")).expect("symlink");

        let in_use = tasks.join("in-use-task");
        fs::create_dir_all(&in_use).expect("in-use dir");
        let fake_proc = temp.path().join("proc");
        fs::create_dir_all(fake_proc.join("4242/fd")).expect("fake proc");
        std::os::unix::fs::symlink(in_use.join("swap.raw"), fake_proc.join("4242/fd/7"))
            .expect("fd link");

        let report = prune_orphan_tasks_with(
            &app_dir,
            false,
            Duration::ZERO,
            SystemTime::now(),
            &FakeInspector,
            &fake_proc,
            &fake_cleaner,
        )
        .expect("prune");

        assert!(outside.join("keep").exists(), "symlink target untouched");
        assert!(in_use.exists(), "task dir with open fd kept");
        assert!(report.contains("not a non-symlink directory"));
        assert!(report.contains("referenced by a process"));
    }

    #[test]
    fn internal_validation_refuses_non_task_children_and_symlinks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ordinary = temp.path().join("ordinary");
        fs::create_dir_all(&ordinary).expect("ordinary");
        assert!(validate_internal_prune_path(&ordinary).is_err());

        let tasks_dir = temp.path().join("tasks");
        let child = tasks_dir.join("child");
        fs::create_dir_all(&child).expect("child");
        assert!(validate_internal_prune_path(&child).is_ok());

        let link = tasks_dir.join("link");
        std::os::unix::fs::symlink(&ordinary, &link).expect("link");
        assert!(validate_internal_prune_path(&link).is_err());

        assert!(run_prune_internal(Vec::new()).is_err());
    }
}
