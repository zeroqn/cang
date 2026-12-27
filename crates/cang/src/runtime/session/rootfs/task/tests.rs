use super::*;
use crate::DEFAULT_IMAGE;
use crate::runtime::session::profile::RootfsMaterializationRecorder;
use crate::runtime::session::rootfs::image_source::{
    ImageSourceCacheProfile, ImageSourceCacheStatus, ImageSourceClient, OciProcessConfig,
    ResolvedImage,
};
use kiri_image::store::{Image as KiriImage, RunConfig};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[derive(Debug, Clone, PartialEq, Eq)]
enum BtrfsCall {
    Create(PathBuf),
    Snapshot {
        source: PathBuf,
        destination: PathBuf,
    },
    Delete(PathBuf),
}

#[derive(Debug)]
struct FakeBtrfsRootfsCommands {
    calls: RefCell<Vec<BtrfsCall>>,
    snapshot_errors: RefCell<VecDeque<&'static str>>,
    delete_errors: RefCell<VecDeque<&'static str>>,
}

impl FakeBtrfsRootfsCommands {
    fn new() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            snapshot_errors: RefCell::new(VecDeque::new()),
            delete_errors: RefCell::new(VecDeque::new()),
        }
    }

    fn fail_snapshot(self, message: &'static str) -> Self {
        self.snapshot_errors.borrow_mut().push_back(message);
        self
    }

    fn fail_delete(self, message: &'static str) -> Self {
        self.delete_errors.borrow_mut().push_back(message);
        self
    }

    fn calls(&self) -> Vec<BtrfsCall> {
        self.calls.borrow().clone()
    }
}

impl BtrfsRootfsCommands for FakeBtrfsRootfsCommands {
    fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        self.calls
            .borrow_mut()
            .push(BtrfsCall::Create(subvolume.to_path_buf()));
        if let Some(parent) = subvolume.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::create_dir_all(subvolume)?;
        Ok(())
    }

    fn snapshot_btrfs_subvolume(&self, source: &Path, destination: &Path) -> Result<()> {
        self.calls.borrow_mut().push(BtrfsCall::Snapshot {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
        });
        if let Some(message) = self.snapshot_errors.borrow_mut().pop_front() {
            anyhow::bail!(message);
        }
        copy_rootfs_tree(source, destination)
    }

    fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        self.calls
            .borrow_mut()
            .push(BtrfsCall::Delete(subvolume.to_path_buf()));
        if let Some(message) = self.delete_errors.borrow_mut().pop_front() {
            anyhow::bail!(message);
        }
        if subvolume.exists() {
            fs::remove_dir_all(subvolume).with_context(|| {
                format!("failed to remove fake subvolume '{}'", subvolume.display())
            })?;
        }
        Ok(())
    }
}

fn write_rootfs_marker(rootfs: &Path) {
    let store = rootfs.join("nix/store/aaaa-cang-fixture/bin");
    fs::create_dir_all(&store).unwrap();
    let guest_init = store.join("cang-guest-init");
    fs::write(&guest_init, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&guest_init, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(rootfs.join("etc")).unwrap();
    fs::write(rootfs.join("etc/marker"), b"fixture\n").unwrap();
}

fn fake_kiri_image(digest: &str) -> KiriImage {
    KiriImage {
        name: "localhost/cang:latest".to_owned(),
        digest: digest.to_owned(),
        index_digest: None,
        config_digest: digest.to_owned(),
        layers: Vec::new(),
        size: 0,
        platform: "linux/amd64".to_owned(),
        created: String::new(),
        pulled_at: 0,
        config: RunConfig {
            env: vec!["PATH=/nix/store/fish/bin".to_owned()],
            entrypoint: Vec::new(),
            cmd: Vec::new(),
            working_dir: "/".to_owned(),
            user: String::new(),
        },
        mirror: None,
    }
}

#[derive(Debug)]
struct FakeImageSource {
    digest: String,
    fail: bool,
    extracts: Cell<u32>,
}

impl ImageSourceClient for FakeImageSource {
    fn version(&self) -> Result<String> {
        Ok("fake-source".to_owned())
    }

    fn resolve(
        &self,
        _selection: &ImageSelection,
        _image_cache_root: &Path,
    ) -> Result<ResolvedImage> {
        Ok(ResolvedImage {
            reference: DEFAULT_IMAGE.to_owned(),
            digest: Some(self.digest.clone()),
            kiri_image: Some(fake_kiri_image(&self.digest)),
        })
    }

    fn extract_layers(
        &self,
        _image: &ResolvedImage,
        _image_cache_root: &Path,
        destination: &Path,
    ) -> Result<OciProcessConfig> {
        self.extracts.set(self.extracts.get() + 1);
        if self.fail {
            anyhow::bail!("extract failed");
        }
        write_rootfs_marker(destination);
        Ok(OciProcessConfig {
            env: vec!["PATH=/nix/store/fish/bin".to_owned()],
            cmd: Vec::new(),
            entrypoint: Vec::new(),
            working_dir: None,
        })
    }
}

#[derive(Debug, Default)]
struct RecordingRootfsProfile {
    labels: Vec<&'static str>,
}

impl RecordingRootfsProfile {
    fn labels(&self) -> Vec<&'static str> {
        self.labels.clone()
    }
}

impl RootfsMaterializationRecorder for RecordingRootfsProfile {
    fn measure_result<T, F>(&mut self, label: &'static str, f: F) -> Result<T>
    where
        F: FnOnce() -> Result<T>,
    {
        self.labels.push(label);
        f()
    }
}

#[test]
fn manager_materializes_btrfs_task_rootfs_handle_from_source() {
    let temp = tempfile::tempdir().expect("tempdir should exist");
    let state_root = temp.path().join("state");
    let task_id = "task-1";
    let rootfs_path = state_root
        .join(TASKS_DIR)
        .join(task_id)
        .join(BTRFS_ROOTFS_DIR);
    let source = FakeImageSource {
        digest: "sha256:feedface".to_owned(),
        fail: false,
        extracts: Cell::new(0),
    };
    let btrfs = FakeBtrfsRootfsCommands::new();
    let manager = TaskRootfsManager::new(state_root.clone(), temp.path().join("image-cache"));

    let handle = manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            task_id,
            false,
            &source,
            &btrfs,
            &mut RecordingRootfsProfile::default(),
        )
        .expect("handle should materialize");

    assert_eq!(handle.task_id(), task_id);
    assert_eq!(handle.task_dir(), state_root.join(TASKS_DIR).join(task_id));
    assert_eq!(handle.rootfs_path(), rootfs_path);
    assert_eq!(handle.backend(), TaskRootfsBackend::BtrfsSnapshot);
    assert_eq!(handle.selected_image_reference(), DEFAULT_IMAGE);
    assert_eq!(handle.image_digest(), Some("sha256:feedface"));
    assert_eq!(
        handle.process_config().env,
        vec!["PATH=/nix/store/fish/bin".to_owned()]
    );
    assert_eq!(
        handle.cache_profile().status,
        ImageSourceCacheStatus::MissPopulated
    );
    assert_eq!(btrfs.calls()[0], BtrfsCall::Create(rootfs_path.clone()));
    assert!(
        btrfs
            .calls()
            .iter()
            .any(|call| matches!(call, BtrfsCall::Snapshot { .. }))
    );
}

#[test]
fn manager_records_source_neutral_materialization_profile_labels() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_root = temp.path().join("state");
    let manager = TaskRootfsManager::new(state_root, temp.path().join("image-cache"));
    let source = FakeImageSource {
        digest: "sha256:feedface".to_owned(),
        fail: false,
        extracts: Cell::new(0),
    };
    let btrfs = FakeBtrfsRootfsCommands::new();
    let mut profile = RecordingRootfsProfile::default();

    manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::Explicit {
                reference: DEFAULT_IMAGE.to_owned(),
            },
            "task-profile",
            false,
            &source,
            &btrfs,
            &mut profile,
        )
        .expect("handle should materialize");

    assert!(
        profile
            .labels()
            .contains(&"task_rootfs_materialization:image_source_version")
    );
    assert!(
        profile
            .labels()
            .contains(&"task_rootfs_materialization:image_materializer")
    );
    assert!(
        profile
            .labels()
            .contains(&"task_rootfs_materialization:reset_task_dir")
    );
    assert!(
        !profile
            .labels()
            .iter()
            .any(|label| label.contains("buildah"))
    );
}

#[test]
fn materialization_failure_cleans_task_dir_unless_preserved() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_root = temp.path().join("state");
    let manager = TaskRootfsManager::new(state_root.clone(), temp.path().join("image-cache"));
    let source = FakeImageSource {
        digest: "sha256:feedface".to_owned(),
        fail: true,
        extracts: Cell::new(0),
    };
    let btrfs = FakeBtrfsRootfsCommands::new();

    let err = manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            "task-fail",
            false,
            &source,
            &btrfs,
            &mut RecordingRootfsProfile::default(),
        )
        .expect_err("extraction failure must fail materialization");
    assert!(format!("{err:#}").contains("extract failed"));
    assert!(!state_root.join(TASKS_DIR).join("task-fail").exists());

    let err = manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            "task-preserve",
            true,
            &source,
            &btrfs,
            &mut RecordingRootfsProfile::default(),
        )
        .expect_err("preserved materialization still fails");
    assert!(format!("{err:#}").contains("preserved partial"));
    assert!(state_root.join(TASKS_DIR).join("task-preserve").is_dir());
}

#[test]
fn snapshot_failure_cleans_task_dir_and_handles_preserve_flag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_root = temp.path().join("state");
    let manager = TaskRootfsManager::new(state_root, temp.path().join("image-cache"));
    let source = FakeImageSource {
        digest: "sha256:feedface".to_owned(),
        fail: false,
        extracts: Cell::new(0),
    };
    let btrfs = FakeBtrfsRootfsCommands::new().fail_snapshot("snapshot failed");

    let err = manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            "task-snapshot",
            false,
            &source,
            &btrfs,
            &mut RecordingRootfsProfile::default(),
        )
        .expect_err("snapshot failure must fail materialization");
    assert!(format!("{err:#}").contains("snapshot failed"));
}

#[test]
fn cleanup_failure_hint_names_cang_unshare_and_not_buildah() {
    let temp = tempfile::tempdir().expect("tempdir");
    let task_dir = temp.path().join("task-hint");
    let commands = FakeBtrfsRootfsCommands::new().fail_delete("operation not permitted");
    fs::create_dir_all(task_dir.join(BTRFS_ROOTFS_DIR)).unwrap();
    let handle = TaskRootfsHandle::new_for_test(TaskRootfsHandleTestSpec {
        task_id: "task-hint".to_owned(),
        task_dir: task_dir.clone(),
        rootfs_path: task_dir.join(BTRFS_ROOTFS_DIR),
        backend: TaskRootfsBackend::BtrfsSnapshot,
        selected_image_reference: DEFAULT_IMAGE.to_owned(),
        image_digest: Some("sha256:feedface".to_owned()),
        process_config: OciProcessConfig::default(),
        cache_profile: ImageSourceCacheProfile::direct_uncached("test"),
        preserve_debug: false,
    });
    let hint = handle.preserve_debug_hint();
    assert!(hint.contains("cang unshare"));
    assert!(!hint.contains("buildah"));

    let err = cleanup_task_dir(&task_dir, &commands).expect_err("delete failure should surface");
    let rendered = format!("{err:#}");
    assert!(rendered.contains("cang unshare"));
    assert!(!rendered.contains("buildah"));
}

#[test]
fn fake_source_materializes_cache_entry_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_root = temp.path().join("state");
    let cache_root = temp.path().join("image-cache");
    let manager = TaskRootfsManager::new(state_root, cache_root.clone());
    let source = FakeImageSource {
        digest: "sha256:cafebabe".to_owned(),
        fail: false,
        extracts: Cell::new(0),
    };
    let btrfs = FakeBtrfsRootfsCommands::new();

    let first = manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            "task-one",
            false,
            &source,
            &btrfs,
            &mut RecordingRootfsProfile::default(),
        )
        .unwrap();
    assert_eq!(
        first.cache_profile().status,
        ImageSourceCacheStatus::MissPopulated
    );
    assert_eq!(source.extracts.get(), 1);
    assert!(
        cache_root
            .join("btrfs-snapshots/sha256-cafebabe/metadata")
            .is_file()
    );

    let second = manager
        .materialize_btrfs_from_source_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            "task-two",
            false,
            &source,
            &btrfs,
            &mut RecordingRootfsProfile::default(),
        )
        .unwrap();
    assert_eq!(second.cache_profile().status, ImageSourceCacheStatus::Hit);
    assert_eq!(source.extracts.get(), 1);
}
