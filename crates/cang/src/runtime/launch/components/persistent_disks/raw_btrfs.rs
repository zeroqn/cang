//! The host half of the raw-image command seam.
//!
//! The image mechanics - what an image file is, how one is created, validated and
//! grown - live in `cang-workspace-disk` (`cang_workspace_disk::raw_btrfs`), which
//! this module re-exports so the rest of the tree keeps its own vocabulary.
//!
//! What stays here is the one piece that is genuinely cang's: the
//! `cang_workspace_disk::raw_btrfs::RawImageCommandRunner` implementation that runs
//! `mkfs.btrfs` and `blkid`, because their paths come from `host_tools` and its
//! `CANG_*` overrides, not from the disk crate.
//!
//! The crate's `test_support::FakeRunner` is *not* re-exported: a test that wants it
//! imports it from `cang_workspace_disk`, which is where the seam lives.

pub(crate) use cang_workspace_disk::raw_btrfs::{
    RawBtrfsDisk, RawDiskSpec, RawImageCommandRunner, grow_existing_with_runner,
    prepare_with_runner, recreate_with_runner,
};

use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::Command;

use crate::runtime::host_tools::{RuntimeTool, runtime_tool_program};

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostRawImageCommandRunner;

impl RawImageCommandRunner for HostRawImageCommandRunner {
    fn mkfs_btrfs(&self, path: &Path, label: &str, spec: &RawDiskSpec) -> Result<()> {
        let output = Command::new(runtime_tool_program(RuntimeTool::MkfsBtrfs))
            .arg("-f")
            .arg("-L")
            .arg(label)
            .arg(path)
            .output()
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => anyhow!(
                    "mkfs.btrfs is required to create the {}; install btrfs-progs and retry",
                    spec.diagnostic_name
                ),
                _ => err.into(),
            })
            .with_context(|| format!("failed to run mkfs.btrfs for '{}'", path.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.is_empty() {
                anyhow::bail!("mkfs.btrfs failed for '{}'", path.display());
            }
            anyhow::bail!("mkfs.btrfs failed for '{}': {stderr}", path.display());
        }

        Ok(())
    }

    fn probe_fs_type(&self, path: &Path, spec: &RawDiskSpec) -> Result<String> {
        let output = Command::new(runtime_tool_program(RuntimeTool::Blkid))
            .arg("-o")
            .arg("value")
            .arg("-s")
            .arg("TYPE")
            .arg(path)
            .output()
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => anyhow!(
                    "blkid is required to validate the existing {}; install util-linux and retry",
                    spec.diagnostic_name
                ),
                _ => err.into(),
            })
            .with_context(|| format!("failed to run blkid for '{}'", path.display()))?;

        // `blkid` exits 2 when it finds nothing, which for a *device* is the
        // ordinary "this disk is empty" answer, not a failure: the workspace device
        // path has to tell "empty" apart from "holds ext4" to refuse the second by
        // name and format the first only on request.
        if output.status.code() == Some(2) {
            return Ok(String::new());
        }
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.is_empty() {
                anyhow::bail!("failed to detect filesystem type for '{}'", path.display());
            }
            anyhow::bail!(
                "failed to detect filesystem type for '{}': {stderr}",
                path.display()
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
}
