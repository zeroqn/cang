use anyhow::bail;
use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::guest_init::components::nix::block_upper::{
    IMAGE_DB_DIR, PREVIOUS_DB_DIR, SEEDED_SENTINEL,
};
use crate::guest_init::components::nix::root::{
    BlockLowerFailure, NO_HOST_OVERLAY_REASON, NixOperation, PARKED_DB_DIR, PreseedState,
    STAGED_IMAGE_DB_DIR, attempt_marker, block_lower_failure_policy, classify_preseed_state,
    completion_sentinel, ensure_host_overlay_nix_is_directory, handshake,
    link_default_daemon_socket, overlay_options, planned_block_lower_operations,
    planned_block_lower_profile_labels, planned_host_overlay_operations, planned_operations,
    planned_profile_labels, preseed_upper_with, store_reconcile_args,
};
use crate::guest_init::components::nix::status::{self, NixPrepState, NixPrepStatus};

#[test]
fn nix_prep_operation_order_marks_ready_without_socket_wait() {
    let ops = planned_operations();
    let pos = |op| ops.iter().position(|candidate| candidate == &op).unwrap();
    assert_eq!(
        ops,
        vec![
            NixOperation::WriteRunningStatus,
            NixOperation::FindDisk,
            NixOperation::MountDisk,
            NixOperation::PreseedUpper,
            NixOperation::MountOverlay,
            NixOperation::RepairStore,
            NixOperation::CreateSocketDir,
            NixOperation::StartDaemon,
            NixOperation::CheckDaemon,
            NixOperation::WriteReadyStatus,
        ]
    );
    assert!(pos(NixOperation::MountDisk) < pos(NixOperation::PreseedUpper));
    assert!(pos(NixOperation::PreseedUpper) < pos(NixOperation::MountOverlay));
    assert!(pos(NixOperation::MountOverlay) < pos(NixOperation::RepairStore));
    assert!(pos(NixOperation::RepairStore) < pos(NixOperation::CreateSocketDir));
    assert!(pos(NixOperation::StartDaemon) < pos(NixOperation::CheckDaemon));
    assert!(pos(NixOperation::CheckDaemon) < pos(NixOperation::WriteReadyStatus));
}

#[test]
fn host_overlay_nix_prep_skips_raw_disk_and_guest_overlay_operations() {
    let ops = planned_host_overlay_operations();

    assert_eq!(
        ops,
        vec![
            NixOperation::WriteRunningStatus,
            NixOperation::RepairStore,
            NixOperation::CreateSocketDir,
            NixOperation::StartDaemon,
            NixOperation::CheckDaemon,
            NixOperation::WriteReadyStatus,
        ]
    );
    assert!(!ops.contains(&NixOperation::FindDisk));
    assert!(!ops.contains(&NixOperation::MountDisk));
    assert!(!ops.contains(&NixOperation::PreseedUpper));
    assert!(!ops.contains(&NixOperation::MountOverlay));
    assert!(ops.contains(&NixOperation::RepairStore));
}

#[test]
fn host_overlay_requires_nix_to_be_directory() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let nix_file = dir.path().join("nix");
    fs::write(&nix_file, "not a dir").expect("nix file");

    let err = ensure_host_overlay_nix_is_directory(&nix_file)
        .expect_err("host overlay /nix must be a directory");

    assert!(format!("{err:#}").contains("is not a directory"));
}

#[test]
fn host_overlay_accepts_nix_directory() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let nix_dir = dir.path().join("nix");
    fs::create_dir_all(&nix_dir).expect("nix dir");

    ensure_host_overlay_nix_is_directory(&nix_dir).expect("directory");
}

#[test]
fn overlay_options_keep_userxattr_without_redirect_dir() {
    let options = overlay_options(
        PathBuf::from("/lower").as_path(),
        PathBuf::from("/upper").as_path(),
        PathBuf::from("/work").as_path(),
    );

    assert_eq!(
        options,
        "lowerdir=/lower,upperdir=/upper,workdir=/work,userxattr"
    );
}

#[test]
fn nix_prep_profile_labels_stop_after_daemon_spawn() {
    let labels = planned_profile_labels();
    let pos = |label| {
        labels
            .iter()
            .position(|candidate| candidate == &label)
            .unwrap()
    };

    assert_eq!(
        labels,
        vec![
            "nix-prep:require-tools",
            "nix-prep:find-disk",
            "nix-prep:prepare-run-dirs",
            "nix-prep:mount-disk",
            "nix-prep:preseed-upper",
            "nix-prep:mount-overlay",
            "nix-prep:repair-store",
            "nix-prep:create-socket-dir",
            "nix-prep:start-daemon",
        ]
    );
    assert_eq!(labels.first(), Some(&"nix-prep:require-tools"));
    assert!(pos("nix-prep:mount-disk") < pos("nix-prep:preseed-upper"));
    assert!(pos("nix-prep:preseed-upper") < pos("nix-prep:mount-overlay"));
    assert!(pos("nix-prep:mount-overlay") < pos("nix-prep:repair-store"));
    assert!(pos("nix-prep:repair-store") < pos("nix-prep:create-socket-dir"));
    assert_eq!(labels.last(), Some(&"nix-prep:start-daemon"));
    assert!(!labels.iter().any(|label| label.contains("wait-socket")));
}

#[test]
fn preseed_state_completed_wins_over_attempt_and_legacy_state() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let upper = dir.path().join("upper");
    fs::create_dir_all(upper.join("var/nix/db")).expect("legacy dir should be created");
    fs::write(attempt_marker(&upper), "attempted\n").expect("attempt marker should be written");
    fs::write(completion_sentinel(&upper), "preseeded\n")
        .expect("completion marker should be written");

    assert_eq!(classify_preseed_state(&upper), PreseedState::Completed);
}

#[test]
fn preseed_state_migrates_legacy_only_without_attempt_marker() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let upper = dir.path().join("upper");
    fs::create_dir_all(upper.join("var/nix/profiles")).expect("legacy dir should be created");

    assert_eq!(classify_preseed_state(&upper), PreseedState::LegacySeeded);

    fs::write(attempt_marker(&upper), "attempted\n").expect("attempt marker should be written");
    assert_eq!(classify_preseed_state(&upper), PreseedState::FreshOrRetry);
}

#[test]
fn preseed_state_ignores_dirs_created_by_bootstrap() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let upper = dir.path().join("upper");
    fs::create_dir_all(upper.join("var/nix")).expect("bootstrap dirs should be created");

    assert_eq!(classify_preseed_state(&upper), PreseedState::FreshOrRetry);
}

#[test]
fn fresh_empty_upper_copies_and_writes_completion() {
    let harness = PreseedHarness::new();
    let copied = Cell::new(false);
    let repaired = Cell::new(false);

    preseed_upper_with(
        &harness.lower,
        &harness.upper,
        &harness.work,
        |lower_var, upper_var| {
            copied.set(true);
            assert_eq!(lower_var, harness.lower.join("var"));
            assert_eq!(upper_var, harness.upper.join("var"));
            fs::create_dir_all(upper_var.join("nix/db"))?;
            Ok(())
        },
        |upper| {
            repaired.set(true);
            assert_eq!(upper, harness.upper);
            Ok(())
        },
    )
    .expect("fresh upper should preseed successfully");

    assert!(copied.get(), "fresh preseed should copy lower /nix/var");
    assert!(repaired.get(), "fresh preseed should still repair");
    assert!(completion_sentinel(&harness.upper).exists());
    assert!(!attempt_marker(&harness.upper).exists());
}

#[test]
fn completed_upper_skips_copy_but_repairs() {
    let harness = PreseedHarness::new();
    fs::create_dir_all(&harness.upper).expect("upper dir should be created");
    fs::write(completion_sentinel(&harness.upper), "preseeded\n")
        .expect("completion marker should be written");
    fs::write(attempt_marker(&harness.upper), "attempted\n")
        .expect("stale attempt marker should be written");
    let repaired = Cell::new(false);

    preseed_upper_with(
        &harness.lower,
        &harness.upper,
        &harness.work,
        |_, _| bail!("copy must be skipped when completion sentinel exists"),
        |upper| {
            repaired.set(true);
            assert_eq!(upper, harness.upper);
            Ok(())
        },
    )
    .expect("completed upper should repair successfully");

    assert!(repaired.get());
    assert!(completion_sentinel(&harness.upper).exists());
    assert!(!attempt_marker(&harness.upper).exists());
}

#[test]
fn legacy_upper_without_sentinels_skips_copy_and_writes_completion() {
    let harness = PreseedHarness::new();
    fs::create_dir_all(harness.upper.join("var/nix/db")).expect("legacy db should be created");
    let repaired = Cell::new(false);

    preseed_upper_with(
        &harness.lower,
        &harness.upper,
        &harness.work,
        |_, _| bail!("legacy seeded upper should not recopy /nix/var"),
        |upper| {
            repaired.set(true);
            assert_eq!(upper, harness.upper);
            Ok(())
        },
    )
    .expect("legacy upper should migrate successfully");

    assert!(repaired.get());
    assert!(completion_sentinel(&harness.upper).exists());
    assert!(!attempt_marker(&harness.upper).exists());
}

#[test]
fn failed_copy_leaves_attempt_marker_without_completion() {
    let harness = PreseedHarness::new();

    let err = preseed_upper_with(
        &harness.lower,
        &harness.upper,
        &harness.work,
        |_, upper_var| {
            fs::create_dir_all(upper_var.join("nix/db"))?;
            bail!("copy failed after partial state")
        },
        |_| bail!("repair should not run after copy failure"),
    )
    .expect_err("copy failure should fail preseed");

    assert!(format!("{err:#}").contains("copy failed after partial state"));
    assert!(attempt_marker(&harness.upper).exists());
    assert!(!completion_sentinel(&harness.upper).exists());
    assert_eq!(
        classify_preseed_state(&harness.upper),
        PreseedState::FreshOrRetry
    );
}

#[test]
fn failed_repair_after_copy_leaves_attempt_marker_without_completion() {
    let harness = PreseedHarness::new();

    let err = preseed_upper_with(
        &harness.lower,
        &harness.upper,
        &harness.work,
        |_, upper_var| {
            fs::create_dir_all(upper_var.join("nix/db"))?;
            Ok(())
        },
        |_| bail!("repair failed"),
    )
    .expect_err("repair failure should fail preseed");

    assert!(format!("{err:#}").contains("repair failed"));
    assert!(attempt_marker(&harness.upper).exists());
    assert!(!completion_sentinel(&harness.upper).exists());
    assert_eq!(
        classify_preseed_state(&harness.upper),
        PreseedState::FreshOrRetry
    );
}

#[test]
fn partial_failed_copy_retries_instead_of_migrating_as_legacy() {
    let harness = PreseedHarness::new();
    fs::create_dir_all(&harness.upper).expect("upper dir should be created");
    fs::write(attempt_marker(&harness.upper), "attempted\n")
        .expect("attempt marker should be written");
    fs::create_dir_all(harness.upper.join("var/nix/db")).expect("partial db should be created");
    let copied = Cell::new(false);

    preseed_upper_with(
        &harness.lower,
        &harness.upper,
        &harness.work,
        |_, _| {
            copied.set(true);
            Ok(())
        },
        |_| Ok(()),
    )
    .expect("retry after partial copy should succeed");

    assert!(
        copied.get(),
        "attempt marker should force fresh/retry copy path"
    );
    assert!(completion_sentinel(&harness.upper).exists());
    assert!(!attempt_marker(&harness.upper).exists());
}

#[test]
fn missing_lower_var_repairs_without_writing_completion() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let lower = dir.path().join("lower");
    let upper = dir.path().join("upper");
    let work = dir.path().join("work");
    fs::create_dir_all(&lower).expect("lower dir should be created without var");
    let repaired = Cell::new(false);

    preseed_upper_with(
        &lower,
        &upper,
        &work,
        |_, _| bail!("copy should be skipped when lower /nix/var is missing"),
        |_| {
            repaired.set(true);
            Ok(())
        },
    )
    .expect("missing lower var should preserve previous success behavior");

    assert!(repaired.get());
    assert!(!completion_sentinel(&upper).exists());
    assert!(!attempt_marker(&upper).exists());
}

struct PreseedHarness {
    _tempdir: tempfile::TempDir,
    lower: PathBuf,
    upper: PathBuf,
    work: PathBuf,
}

impl PreseedHarness {
    fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir should be created");
        let lower = tempdir.path().join("lower");
        let upper = tempdir.path().join("upper");
        let work = tempdir.path().join("work");
        fs::create_dir_all(lower.join("var/nix")).expect("lower var should be created");
        Self {
            _tempdir: tempdir,
            lower,
            upper,
            work,
        }
    }
}

#[test]
fn seeded_generation_imports_the_parked_db_and_never_fetches() {
    assert_eq!(
        store_reconcile_args(true),
        vec![
            "--import-db",
            "/nix/.cang-previous-db/db.sqlite",
            "--purge-only"
        ]
    );
    assert_eq!(store_reconcile_args(false), Vec::<&str>::new());
}

/// A block contract composes the guest's own `/nix` first - lower disk, then the
/// upper it seeds - and everything a host-composed `/nix` does (DB repair, socket
/// dir, daemon) still happens on it.
#[test]
fn block_lower_nix_prep_mounts_the_disk_and_composes_the_overlay_first() {
    let ops = planned_block_lower_operations();
    let pos = |op| ops.iter().position(|candidate| candidate == &op).unwrap();

    assert_eq!(
        ops,
        vec![
            NixOperation::WriteRunningStatus,
            NixOperation::FindLowerDisk,
            NixOperation::MountLowerDisk,
            NixOperation::PrepareBlockDirs,
            NixOperation::SeedBlockUpper,
            NixOperation::MountBlockOverlay,
            NixOperation::RepairStore,
            NixOperation::CreateSocketDir,
            NixOperation::StartDaemon,
            NixOperation::CheckDaemon,
            NixOperation::WriteReadyStatus,
        ]
    );
    assert!(pos(NixOperation::FindLowerDisk) < pos(NixOperation::MountLowerDisk));
    assert!(pos(NixOperation::MountLowerDisk) < pos(NixOperation::PrepareBlockDirs));
    assert!(
        pos(NixOperation::PrepareBlockDirs) < pos(NixOperation::SeedBlockUpper),
        "the block-disk upper is seeded before the overlay is composed over it"
    );
    assert!(pos(NixOperation::SeedBlockUpper) < pos(NixOperation::MountBlockOverlay));
    assert!(pos(NixOperation::MountLowerDisk) < pos(NixOperation::MountBlockOverlay));
    assert!(
        pos(NixOperation::MountLowerDisk) < pos(NixOperation::SeedBlockUpper),
        "the seed installs the image DB, which lives in the read-only lower"
    );
    assert!(
        pos(NixOperation::MountBlockOverlay) < pos(NixOperation::RepairStore),
        "the DB repair and the daemon must run on the composed /nix"
    );
    assert!(pos(NixOperation::StartDaemon) < pos(NixOperation::CheckDaemon));
    assert!(pos(NixOperation::CheckDaemon) < pos(NixOperation::WriteReadyStatus));
}

#[test]
fn block_lower_prep_profiles_every_mount_step() {
    assert_eq!(
        planned_block_lower_profile_labels(),
        vec![
            "nix-prep:require-tools",
            "nix-prep:prepare-run-dirs",
            "nix-prep:find-lower-disk",
            "nix-prep:mount-lower-disk",
            "nix-prep:prepare-block-dirs",
            "nix-prep:seed-block-upper",
            "nix-prep:mount-block-overlay",
            "nix-prep:repair-store",
            "nix-prep:create-socket-dir",
            "nix-prep:start-daemon",
            "nix-prep:check-daemon",
        ]
    );
}

/// The guest overlay puts the read-only block mount first and the host-written
/// directories next, with `userxattr` (the upper is a virtio-fs share, so
/// overlayfs cannot use trusted xattrs there).
#[test]
fn block_overlay_options_put_the_block_lower_first() {
    let options = overlay_options(
        PathBuf::from("/run/cang/nix-lower").as_path(),
        PathBuf::from("/run/cang/nix-overlay/upper").as_path(),
        PathBuf::from("/run/cang/nix-overlay/work-guest").as_path(),
    );

    assert_eq!(
        options,
        "lowerdir=/run/cang/nix-lower,upperdir=/run/cang/nix-overlay/upper,workdir=/run/cang/nix-overlay/work-guest,userxattr"
    );
}

/// A failed guest composition is fatal whenever nothing stands in for `/nix`:
/// the host grafted no overlay for this launch (the both-block pairing), or the
/// upper is the guest disk's and the host therefore never seeded one. Only a
/// host-share upper beside a grafted overlay may keep it.
#[test]
fn block_upper_failures_are_fatal_without_a_host_overlay_or_a_host_share_upper() {
    let guest_disk_upper = PathBuf::from("/workspace/.cang/nix/sha256-abc/upper");
    let host_share_upper = PathBuf::from("/run/cang/nix-overlay/upper");
    let shared_upper = PathBuf::from("/cang-share/nix-upper/upper");

    assert_eq!(
        block_lower_failure_policy(guest_disk_upper.as_path(), true),
        BlockLowerFailure::Fatal,
        "a guest-disk upper has no host-seeded overlay underneath either"
    );
    assert_eq!(
        block_lower_failure_policy(host_share_upper.as_path(), false),
        BlockLowerFailure::Fatal,
        "with no host-composed overlay grafted there is nothing to keep"
    );
    assert_eq!(
        block_lower_failure_policy(host_share_upper.as_path(), true),
        BlockLowerFailure::KeepHostOverlay,
        "a host-share upper still has the host-composed overlay at /nix to keep"
    );
    // The share placement a launch without a workspace disk uses: the host's own
    // generation directory, reached over the rendezvous share. With the block lower
    // serving `/nix` the host grafts no overlay, so a failure is fatal there too -
    // and when a host overlay *is* grafted, it is the one to keep.
    assert_eq!(
        block_lower_failure_policy(shared_upper.as_path(), false),
        BlockLowerFailure::Fatal,
        "the share upper stands in for /nix exactly like a guest-disk one"
    );
    assert_eq!(
        block_lower_failure_policy(shared_upper.as_path(), true),
        BlockLowerFailure::KeepHostOverlay,
        "with a host overlay grafted, a share upper keeps it"
    );
}

/// The fatal path's reason is what `cang`'s diagnostics show, so it has to land in
/// the status file the host reads - not only on the log.
#[test]
fn a_fatal_block_upper_failure_reaches_the_status_file_by_name() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let path = dir.path().join("nix-prep.status");
    let pid = 4242;
    status::write_status(
        &path,
        &NixPrepStatus::running(pid, dir.path().join("nix-prep.log")),
    )
    .expect("running status should be written");

    let message = format!(
        "{NO_HOST_OVERLAY_REASON} (upperdir '/workspace/.cang/nix/sha256-abc/upper', lowerdir '/run/cang/nix-lower')"
    );
    status::mark_failed_for_pid(&path, pid, message).expect("failure should be recorded");

    let written = status::read_status(&path).expect("status should be readable");
    assert_eq!(written.state, NixPrepState::Failed);
    let error = written.error.expect("the failure carries a reason");
    assert!(
        error.contains("grafts no host-composed /nix overlay"),
        "{error}"
    );
    assert!(error.contains("upperdir '"), "{error}");
}

/// The seed stages the DBs into upper-relative directories whose guest-visible
/// twins are the ones `repair_store()` consumes, and its sentinel name is the
/// literal the host probes the guest binary for.
#[test]
fn the_seed_stages_where_the_guest_consumes_and_names_the_host_marker() {
    assert!(PARKED_DB_DIR.ends_with(PREVIOUS_DB_DIR));
    assert!(STAGED_IMAGE_DB_DIR.ends_with(IMAGE_DB_DIR));
    assert_eq!(
        SEEDED_SENTINEL, ".cang-upper-seeded",
        "the host's GUEST_UPPER_MARKER is this literal"
    );
}

#[test]
fn daemon_handshake_retries_until_the_daemon_answers() {
    let attempts = Cell::new(0);
    handshake(4, Duration::ZERO, || {
        attempts.set(attempts.get() + 1);
        if attempts.get() < 3 {
            bail!("socket not bound yet");
        }
        Ok(())
    })
    .expect("third attempt answers");
    assert_eq!(attempts.get(), 3);
}

#[test]
fn daemon_handshake_gives_up_after_its_attempt_budget() {
    let attempts = Cell::new(0);
    let err = handshake(3, Duration::ZERO, || {
        attempts.set(attempts.get() + 1);
        bail!("connection refused")
    })
    .expect_err("a daemon that never answers is an error");
    assert_eq!(attempts.get(), 3);
    assert!(
        format!("{err:#}").contains("connection refused"),
        "the last failure is the one reported: {err:#}"
    );
}

/// The default `/nix` socket path is what `--store daemon` means, so prep points
/// it at the tmpfs socket instead of binding a socket there: a symlink has no
/// binding to lose, and a stale node from an earlier boot is replaced.
#[test]
fn default_daemon_socket_path_is_linked_to_the_tmpfs_socket() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let link = tempdir.path().join("nix/var/nix/daemon-socket/socket");
    let target = tempdir.path().join("run/nix-daemon/socket");
    fs::create_dir_all(link.parent().expect("link parent")).expect("stale socket dir");
    fs::write(&link, "stale socket node").expect("stale node");

    link_default_daemon_socket(&link, &target).expect("link replaces the stale node");

    let metadata = fs::symlink_metadata(&link).expect("link exists");
    assert!(
        metadata.file_type().is_symlink(),
        "the default socket path must be a symlink, not a socket node"
    );
    assert_eq!(
        fs::read_link(&link).expect("link target"),
        target,
        "the default path must resolve to the tmpfs socket"
    );

    // idempotent: a second boot repeats it without an error.
    link_default_daemon_socket(&link, &target).expect("relinking an existing link is fine");
    assert_eq!(fs::read_link(&link).expect("link target"), target);
}
