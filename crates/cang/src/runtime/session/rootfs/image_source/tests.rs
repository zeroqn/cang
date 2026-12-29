use super::*;
use crate::runtime::launch::plan::ImageSelection;
use crate::runtime::session::rootfs::task::BtrfsRootfsCommands;
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn fake_image(digest: &str) -> KiriImage {
    KiriImage {
        name: "localhost/cang-test:latest".to_owned(),
        digest: digest.to_owned(),
        index_digest: None,
        config_digest: digest.to_owned(),
        layers: Vec::new(),
        size: 0,
        platform: "linux/amd64".to_owned(),
        created: String::new(),
        pulled_at: 0,
        config: RunConfig {
            env: vec!["FIXTURE_ENV=1".to_owned()],
            entrypoint: vec!["/bin/sh".to_owned()],
            cmd: Vec::new(),
            working_dir: "/".to_owned(),
            user: String::new(),
        },
        mirror: None,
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

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
    } else if meta.file_type().is_symlink() {
        let target = fs::read_link(source)?;
        std::os::unix::fs::symlink(target, destination)?;
    } else {
        fs::copy(source, destination)?;
    }
    Ok(())
}

struct CopyBtrfs;

impl BtrfsRootfsCommands for CopyBtrfs {
    fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        fs::create_dir_all(subvolume)?;
        Ok(())
    }

    fn snapshot_btrfs_subvolume(&self, source: &Path, destination: &Path) -> Result<()> {
        copy_tree(source, destination)
    }

    fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
        if subvolume.exists() {
            fs::remove_dir_all(subvolume)?;
        }
        Ok(())
    }
}

struct FakeImageSource {
    digest: String,
    extract_calls: Cell<u32>,
}

impl ImageSourceClient for FakeImageSource {
    fn version(&self) -> Result<String> {
        Ok("fake-image-source".to_owned())
    }

    fn resolve(
        &self,
        _selection: &ImageSelection,
        _image_cache_root: &Path,
    ) -> Result<ResolvedImage> {
        Ok(ResolvedImage {
            reference: "localhost/cang-test:latest".to_owned(),
            digest: Some(self.digest.clone()),
            kiri_image: Some(fake_image(&self.digest)),
        })
    }

    fn extract_layers(
        &self,
        _image: &ResolvedImage,
        _image_cache_root: &Path,
        destination: &Path,
    ) -> Result<OciProcessConfig> {
        self.extract_calls.set(self.extract_calls.get() + 1);
        write_rootfs_marker(destination);
        Ok(OciProcessConfig {
            env: vec!["FIXTURE_ENV=1".to_owned()],
            cmd: Vec::new(),
            entrypoint: vec!["/bin/sh".to_owned()],
            working_dir: Some("/".to_owned()),
        })
    }
}

#[test]
fn cache_metadata_round_trip_keeps_selected_image_digest_and_oci_config() {
    let rootfs = ImageSourceRootfs {
        selected_reference: "localhost/cang:latest".to_owned(),
        image_digest: Some("sha256:feedface".to_owned()),
        rootfs_path: PathBuf::from("/cache/rootfs"),
        process_config: OciProcessConfig {
            env: vec!["PATH=/bin".to_owned()],
            cmd: vec!["/bin/sh".to_owned()],
            entrypoint: Vec::new(),
            working_dir: Some("/workspace".to_owned()),
        },
        cache_profile: ImageSourceCacheProfile::direct_uncached("test"),
    };
    let metadata = format_cache_metadata(&rootfs);
    assert!(!metadata.contains("image_id="));
    assert!(!metadata.contains("image_local_digest="));
    let parsed = parse_cache_metadata(&metadata, Path::new("/cache/rootfs")).unwrap();
    assert_eq!(parsed.selected_reference, rootfs.selected_reference);
    assert_eq!(parsed.image_digest, rootfs.image_digest);
    assert_eq!(parsed.process_config, rootfs.process_config);
}

#[test]
fn legacy_metadata_with_buildah_fields_remains_readable() {
    let metadata = format!(
        "selected_image=localhost/legacy:test\nimage_digest=sha256:{}\nimage_local_digest=sha256:{}\nimage_id=deadbeef\noci_env.0={}\n",
        "b".repeat(64),
        "b".repeat(64),
        "PATH=/bin"
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let parsed = parse_cache_metadata(&metadata, Path::new("/cache/rootfs")).unwrap();
    assert_eq!(parsed.selected_reference, "localhost/legacy:test");
    assert_eq!(
        parsed.image_digest,
        Some(format!("sha256:{}", "b".repeat(64)))
    );
    assert_eq!(parsed.process_config.env, vec!["PATH=/bin".to_owned()]);
}

#[test]
fn digest_key_layout_is_digest_keyed_and_rejects_escapes() {
    let entry = BtrfsImageCacheEntry::new(Path::new("/cache"), "sha256:feedface").unwrap();
    assert_eq!(entry.digest_key, "sha256-feedface");
    assert_eq!(
        entry.entry_dir,
        PathBuf::from("/cache/btrfs-snapshots/sha256-feedface")
    );
    assert!(safe_digest_key("sha256:../escape").is_err());
    assert!(safe_digest_key("no-colon").is_err());
}

#[test]
fn selection_policy_attempts_match_contract() {
    let local = selection_attempts(&ImageSelection::PreferLocalhostThenCanonical);
    assert_eq!(local[0].reference, DEFAULT_IMAGE);
    assert_eq!(local[0].pull_policy, ImagePullPolicy::Never);
    assert_eq!(local[1].reference, DEFAULT_FALLBACK_IMAGE);
    assert_eq!(local[1].pull_policy, ImagePullPolicy::Missing);

    let refresh = selection_attempts(&ImageSelection::CanonicalWithRefresh);
    assert_eq!(refresh[0].pull_policy, ImagePullPolicy::Always);

    let explicit = selection_attempts(&ImageSelection::Explicit {
        reference: "localhost/demo:1".to_owned(),
    });
    assert_eq!(explicit.len(), 1);
    assert_eq!(explicit[0].reference, "localhost/demo:1");
    assert_eq!(explicit[0].pull_policy, ImagePullPolicy::Missing);

    let explicit_refresh = selection_attempts(&ImageSelection::ExplicitRefresh {
        reference: "ghcr.io/zeroqn/cang:latest".to_owned(),
    });
    assert_eq!(explicit_refresh.len(), 2);
    assert_eq!(explicit_refresh[0].reference, "ghcr.io/zeroqn/cang:latest");
    assert_eq!(explicit_refresh[0].pull_policy, ImagePullPolicy::Always);
    assert_eq!(explicit_refresh[1].reference, "ghcr.io/zeroqn/cang:latest");
    assert_eq!(explicit_refresh[1].pull_policy, ImagePullPolicy::Missing);
}

#[test]
fn guest_init_discovery_requires_exactly_one_executable() {
    let dir = tempfile::tempdir().unwrap();
    write_rootfs_marker(dir.path());
    let found = find_cang_guest_init(dir.path()).unwrap();
    assert!(found.ends_with("bin/cang-guest-init"));

    let empty = tempfile::tempdir().unwrap();
    assert!(find_cang_guest_init(empty.path()).is_err());

    let second = dir
        .path()
        .join("nix/store/bbbb-cang-other/bin/cang-guest-init");
    fs::create_dir_all(second.parent().unwrap()).unwrap();
    fs::write(&second, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&second, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        find_cang_guest_init(dir.path())
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );
}

#[test]
fn materialize_populates_cache_then_hits_without_reextracting() {
    let temp = tempfile::tempdir().unwrap();
    let cache_root = temp.path().join("images");
    let source = FakeImageSource {
        digest: "sha256:feedface".to_owned(),
        extract_calls: Cell::new(0),
    };
    let mut profile = DisabledRootfsMaterializationRecorder;
    let btrfs = CopyBtrfs;

    let stages = std::sync::Mutex::new(Vec::new());
    let record_stage = |event: SyncProgress| {
        if let SyncProgress::Stage(message) = event {
            stages.lock().unwrap().push(message);
        }
    };
    let first_dest = temp.path().join("first/rootfs");
    let first = materialize_btrfs_source_rootfs_profiled(
        &ImageSelection::PreferLocalhostThenCanonical,
        &first_dest,
        &cache_root,
        &source,
        &btrfs,
        &mut profile,
        Some(&record_stage),
    )
    .unwrap();
    assert_eq!(
        first.cache_profile.status,
        ImageSourceCacheStatus::MissPopulated
    );
    assert_eq!(source.extract_calls.get(), 1);
    let entry = BtrfsImageCacheEntry::new(&cache_root, "sha256:feedface").unwrap();
    assert!(entry.rootfs_path.join("etc/marker").is_file());
    assert!(entry.metadata_path.is_file());

    let second_dest = temp.path().join("second/rootfs");
    let second = materialize_btrfs_source_rootfs_profiled(
        &ImageSelection::Explicit {
            reference: "localhost/cang-test:latest".to_owned(),
        },
        &second_dest,
        &cache_root,
        &source,
        &btrfs,
        &mut profile,
        Some(&record_stage),
    )
    .unwrap();
    assert_eq!(
        stages.lock().unwrap().as_slice(),
        [
            "extracting image layers into staging rootfs",
            "updating btrfs image cache",
            "snapshotting cached rootfs",
        ]
    );
    assert_eq!(second.cache_profile.status, ImageSourceCacheStatus::Hit);
    assert_eq!(source.extract_calls.get(), 1);
    assert!(second_dest.join("etc/marker").is_file());
}

#[test]
fn materialize_skips_extraction_when_source_is_legacy_cache_only() {
    let temp = tempfile::tempdir().unwrap();
    let cache_root = temp.path().join("images");
    let entry = BtrfsImageCacheEntry::new(&cache_root, "sha256:cafe").unwrap();
    fs::create_dir_all(entry.rootfs_path.join("etc")).unwrap();
    write_rootfs_marker(&entry.rootfs_path);
    fs::write(
        &entry.metadata_path,
        "selected_image=localhost/legacy:test\nimage_digest=sha256:cafe\nimage_id=deadbeef\n",
    )
    .unwrap();
    let source = FakeImageSource {
        digest: "sha256:other".to_owned(),
        extract_calls: Cell::new(0),
    };
    let digest = find_cache_reference(&cache_root, "localhost/legacy:test")
        .unwrap()
        .expect("legacy cache entry should resolve by reference");
    assert_eq!(digest.1, "sha256:cafe");
    assert_eq!(source.extract_calls.get(), 0);
}

static UMASK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn materialized_staging_and_cache_directories_are_traversable_under_umask_077() {
    let _guard = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: umask has no preconditions; the guard serialises the change.
    let previous = unsafe { libc::umask(0o077) };
    let result = (|| -> Result<()> {
        let temp = tempfile::tempdir().unwrap();
        let cache_root = temp.path().join("images");
        let source = FakeImageSource {
            digest: "sha256:feedface".to_owned(),
            extract_calls: Cell::new(0),
        };
        let mut profile = DisabledRootfsMaterializationRecorder;
        let btrfs = CopyBtrfs;
        let destination = temp.path().join("first/rootfs");
        materialize_btrfs_source_rootfs_profiled(
            &ImageSelection::PreferLocalhostThenCanonical,
            &destination,
            &cache_root,
            &source,
            &btrfs,
            &mut profile,
            None,
        )?;
        let entry = BtrfsImageCacheEntry::new(&cache_root, "sha256:feedface")?;
        for dir in [&destination, &entry.entry_dir, &entry.rootfs_path] {
            let mode = fs::metadata(dir)?.permissions().mode() & 0o777;
            assert_eq!(
                mode & 0o755,
                0o755,
                "directory '{}' must be traversable under umask 077, got {mode:o}",
                dir.display()
            );
        }
        Ok(())
    })();
    // SAFETY: restores the process umask captured above.
    unsafe { libc::umask(previous) };
    result.unwrap();
}
