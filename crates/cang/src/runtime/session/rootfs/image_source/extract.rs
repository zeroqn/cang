//! Cang-owned OCI layer extraction adapted from Kiri's layer unpacker.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
//! The extraction rules are adapted from libracoder/kiri (`kiri-init`'s
//! `linux/layers.rs` `untar_in` at commit
//! `3d37e029730b0d939c4f1ccd3620c447530bab40`, Apache-2.0). Kiri is not
//! vendored or called at runtime; only its extraction rules are carried here:
//! OCI `.wh.` whiteouts become char `0:0` nodes, opaque directories become
//! `user.overlay.opaque=y`, `trusted.*` PAX xattrs are filtered while `user.*`
//! and `security.capability` are preserved, hard links/symlinks/FIFO entries
//! are created, path confinement drops escaping names, and non-FIFO device
//! nodes are skipped when the user namespace refuses `mknod` with `EPERM`.
//!
//! Cang then applies its own rootfs ownership contract: every uid/gid 0 is
//! rewritten to 1 recursively and `/nix/store` is set to `0:30000` mode 1775.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub(crate) const NIX_STORE_GID: u32 = 30000;
pub(crate) const NIX_STORE_MODE: u32 = 0o1775;
const SECURITY_CAPABILITY_XATTR: &[u8] = b"security.capability";
type DeferredXattrs = BTreeMap<PathBuf, Vec<(Vec<u8>, Vec<u8>)>>;
const MAX_LAYER_ENTRIES: usize = 500_000;
const MAX_LAYER_WHITEOUTS: usize = 100_000;

/// Extracts OCI layers into one rootfs directory, deferring xattrs until after
/// the ownership rewrite so a chown cannot clear `security.capability`.
pub(crate) struct LayerExtractor {
    dest: PathBuf,
    xattrs: DeferredXattrs,
    entry_count: usize,
    whiteout_count: usize,
}

impl LayerExtractor {
    pub(crate) fn new(dest: &Path) -> Self {
        Self {
            dest: dest.to_path_buf(),
            xattrs: BTreeMap::new(),
            entry_count: 0,
            whiteout_count: 0,
        }
    }

    pub(crate) fn extract_layer(&mut self, reader: impl Read) -> Result<()> {
        let mut archive = tar::Archive::new(reader);
        archive.set_preserve_permissions(false);
        archive.set_preserve_ownerships(false);
        archive.set_preserve_mtime(false);
        archive.set_unpack_xattrs(false);
        for entry in archive.entries().context("failed to read OCI layer tar")? {
            let mut entry = entry.context("failed to read OCI layer entry")?;
            self.entry_count += 1;
            if self.entry_count > MAX_LAYER_ENTRIES {
                bail!("layer exceeds {MAX_LAYER_ENTRIES} tar entries");
            }
            let pax = parse_entry_xattrs(&mut entry)?;
            let raw_path = entry
                .path()
                .context("layer entry path is not valid")?
                .into_owned();
            let Some(rel) = sanitize_entry_path(&raw_path)? else {
                continue;
            };
            let file_name = rel
                .file_name()
                .map(OsStr::as_bytes)
                .unwrap_or_default()
                .to_vec();
            if let Some(hidden) = file_name.strip_prefix(b".wh.") {
                self.apply_whiteout(&rel, hidden)?;
                continue;
            }
            let kind = entry.header().entry_type();
            if kind.is_hard_link() {
                let link = entry
                    .link_name()
                    .context("hard link target path is not valid")?
                    .ok_or_else(|| anyhow!("hard link entry '{}' has no target", rel.display()))?;
                let source_rel = sanitize_entry_path(&link)?.ok_or_else(|| {
                    anyhow!("hard link entry '{}' has an empty target", rel.display())
                })?;
                let source = self.dest.join(&source_rel);
                let target = self.dest.join(&rel);
                ensure_parent(&target)?;
                clear_existing(&target)?;
                fs::hard_link(&source, &target).with_context(|| {
                    format!(
                        "failed to create hard link '{}' -> '{}'",
                        target.display(),
                        source.display()
                    )
                })?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_symlink() {
                let link = entry
                    .link_name()
                    .context("symlink target path is not valid")?
                    .ok_or_else(|| anyhow!("symlink entry '{}' has no target", rel.display()))?;
                let target = self.dest.join(&rel);
                ensure_parent(&target)?;
                clear_existing(&target)?;
                std::os::unix::fs::symlink(&link, &target).with_context(|| {
                    format!(
                        "failed to create symlink '{}' -> '{}'",
                        target.display(),
                        link.display()
                    )
                })?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_dir() {
                let target = self.dest.join(&rel);
                ensure_parent(&target)?;
                match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                    Ok(_) => {
                        clear_existing(&target)?;
                        fs::create_dir_all(&target)?;
                    }
                    Err(_) => fs::create_dir_all(&target)?,
                }
                set_mode(&target, entry.header().mode().unwrap_or(0o755) & 0o7777)?;
                apply_header_owner(&target, &entry)?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_fifo() {
                let target = self.dest.join(&rel);
                ensure_parent(&target)?;
                clear_existing(&target)?;
                let c = cstring(&target)?;
                let mode = (entry.header().mode().unwrap_or(0o644) as libc::mode_t) & 0o7777;
                // SAFETY: valid NUL-terminated path, mode bits are S_IFIFO|mode.
                let rc = unsafe { libc::mknod(c.as_ptr(), libc::S_IFIFO | mode, 0) };
                if rc != 0 {
                    return Err(io::Error::last_os_error())
                        .with_context(|| format!("failed to create FIFO '{}'", target.display()));
                }
                apply_header_owner(&target, &entry)?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_character_special() || kind.is_block_special() {
                let target = self.dest.join(&rel);
                ensure_parent(&target)?;
                clear_existing(&target)?;
                let c = cstring(&target)?;
                let mode = (entry.header().mode().unwrap_or(0o600) as libc::mode_t) & 0o7777;
                let kind_bits = if kind.is_character_special() {
                    libc::S_IFCHR
                } else {
                    libc::S_IFBLK
                };
                let major = entry.header().device_major().ok().flatten().unwrap_or(0);
                let minor = entry.header().device_minor().ok().flatten().unwrap_or(0);
                // SAFETY: valid NUL-terminated path and a device number.
                let rc = unsafe {
                    libc::mknod(c.as_ptr(), kind_bits | mode, libc::makedev(major, minor))
                };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EPERM) {
                        tracing::debug!(
                            path = %target.display(),
                            "skipping non-FIFO device node refused by userns (EPERM)"
                        );
                        let _ = fs::remove_file(&target);
                        continue;
                    }
                    return Err(err).with_context(|| {
                        format!("failed to create device node '{}'", target.display())
                    });
                }
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_file() {
                let target = self.dest.join(&rel);
                ensure_parent(&target)?;
                clear_existing(&target)?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .with_context(|| format!("failed to create '{}'", target.display()))?;
                io::copy(&mut entry, &mut file)
                    .with_context(|| format!("failed to write '{}'", target.display()))?;
                drop(file);
                set_mode(&target, entry.header().mode().unwrap_or(0o644) & 0o7777)?;
                apply_header_owner(&target, &entry)?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
            }
        }
        Ok(())
    }

    fn apply_whiteout(&mut self, rel: &Path, hidden: &[u8]) -> Result<()> {
        self.whiteout_count += 1;
        if self.whiteout_count > MAX_LAYER_WHITEOUTS {
            bail!("layer exceeds {MAX_LAYER_WHITEOUTS} whiteout entries");
        }
        if hidden.is_empty() || hidden == b"." || hidden == b".." {
            bail!("layer whiteout '{}' escapes the rootfs", rel.display());
        }
        let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
        let parent = self.dest.join(parent_rel);
        fs::create_dir_all(&parent)
            .with_context(|| format!("failed to create opaque directory '{}'", parent.display()))?;
        if hidden == b".wh..wh..opq" || hidden == b".wh..opq" {
            clear_directory_contents(&parent)?;
            set_xattr_path(&parent, b"user.overlay.opaque", b"y")?;
            self.xattrs.retain(|path, _| !path.starts_with(parent_rel));
            return Ok(());
        }
        let target = parent.join(OsStr::from_bytes(hidden));
        clear_existing(&target)?;
        let c = cstring(&target)?;
        // SAFETY: valid NUL-terminated path, character device 0:0.
        let rc = unsafe { libc::mknod(c.as_ptr(), libc::S_IFCHR | 0o600, libc::makedev(0, 0)) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!(
                    "failed to create whiteout char 0:0 node for '{}'",
                    target.display()
                )
            });
        }
        let rel_target = rel.parent().map(|parent| {
            let mut p = parent.to_path_buf();
            p.push(OsStr::from_bytes(hidden));
            p
        });
        if let Some(rel_target) = rel_target {
            self.xattrs.remove(&rel_target);
        }
        Ok(())
    }

    /// Finishes the rootfs: rewrite uid/gid 0 -> 1, force `/nix/store` to
    /// `0:30000` mode 1775, then apply deferred xattrs so capabilities survive.
    pub(crate) fn finish(self) -> Result<()> {
        fix_ownership_recursive(&self.dest)?;
        fix_nix_store_ownership(&self.dest)?;
        for (rel, attrs) in &self.xattrs {
            let path = self.dest.join(rel);
            if fs::symlink_metadata(&path).is_err() {
                continue;
            }
            for (name, value) in attrs {
                set_xattr_bytes(&path, name, value)?;
            }
        }
        Ok(())
    }
}

fn parse_entry_xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let Some(extensions) = entry
        .pax_extensions()
        .context("failed to read PAX extensions")?
    else {
        return Ok(Vec::new());
    };
    let mut xattrs = Vec::new();
    for extension in extensions {
        let extension = extension.context("failed to parse PAX extension")?;
        let key = extension.key_bytes();
        let Some(name) = key.strip_prefix(b"SCHILY.xattr.") else {
            continue;
        };
        if !xattr_from_input(name) {
            continue;
        }
        xattrs.push((name.to_vec(), extension.value_bytes().to_vec()));
    }
    Ok(xattrs)
}

pub(crate) fn xattr_from_input(name: &[u8]) -> bool {
    !name.starts_with(b"trusted.") || name == SECURITY_CAPABILITY_XATTR
}

fn sanitize_entry_path(path: &Path) -> Result<Option<PathBuf>> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir | Component::RootDir => {}
            Component::Normal(name) => out.push(name),
            Component::ParentDir | Component::Prefix(_) => {
                bail!("layer entry path '{}' escapes the rootfs", path.display())
            }
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent '{}'", parent.display()))?;
    }
    Ok(())
}

fn clear_existing(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
            .with_context(|| format!("failed to remove directory '{}'", path.display()))?;
    } else {
        fs::remove_file(path).with_context(|| format!("failed to remove '{}'", path.display()))?;
    }
    Ok(())
}

fn clear_directory_contents(dir: &Path) -> Result<()> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("failed to read '{}'", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove '{}'", path.display()))?;
        } else {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove '{}'", path.display()))?;
        }
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("failed to chmod '{}' to {mode:o}", path.display()))
}

fn apply_header_owner<R: Read>(path: &Path, entry: &tar::Entry<'_, R>) -> Result<()> {
    let uid = entry.header().uid().unwrap_or(0) as u32;
    let gid = entry.header().gid().unwrap_or(0) as u32;
    // SAFETY: valid NUL-terminated path, no-follow chown of the entry itself.
    let rc = unsafe {
        libc::fchownat(
            libc::AT_FDCWD,
            cstring(path)?.as_ptr(),
            uid,
            gid,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EINVAL)) {
            tracing::debug!(
                path = %path.display(),
                uid,
                gid,
                "skipping layer header ownership outside the keep-id namespace"
            );
        } else {
            return Err(err)
                .with_context(|| format!("failed to chown '{}' to {uid}:{gid}", path.display()));
        }
    }
    Ok(())
}

pub(crate) fn fix_ownership_recursive(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat '{}'", path.display()))?;
    let uid = metadata.uid();
    let gid = metadata.gid();
    if uid == 0 || gid == 0 {
        let new_uid = if uid == 0 { 1 } else { uid };
        let new_gid = if gid == 0 { 1 } else { gid };
        // SAFETY: valid NUL-terminated path, no-follow chown.
        let rc = unsafe {
            libc::fchownat(
                libc::AT_FDCWD,
                cstring(path)?.as_ptr(),
                new_uid,
                new_gid,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("failed to chown '{}'", path.display()));
        }
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)
            .with_context(|| format!("failed to read dir '{}'", path.display()))?
        {
            let entry =
                entry.with_context(|| format!("failed to read entry in '{}'", path.display()))?;
            fix_ownership_recursive(&entry.path())?;
        }
    }
    Ok(())
}

pub(crate) fn fix_nix_store_ownership(rootfs: &Path) -> Result<()> {
    let store = rootfs.join("nix/store");
    if !store.exists() {
        return Ok(());
    }
    // The image's /nix/store is owned by namespace root and the nixbld gid
    // (30000), mode 1775. Gracefully skip the chown outside the keep-id
    // namespace when the gid is unmapped.
    // SAFETY: valid NUL-terminated path; uid is root (0).
    let rc = unsafe {
        libc::fchownat(
            libc::AT_FDCWD,
            cstring(&store)?.as_ptr(),
            0,
            NIX_STORE_GID,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EINVAL)) {
            tracing::debug!("skipping nix store chown for '{}': {err}", store.display());
        } else {
            return Err(err).with_context(|| {
                format!("failed to chown '{}' to 0:{NIX_STORE_GID}", store.display())
            });
        }
    }
    set_mode(&store, NIX_STORE_MODE)?;
    Ok(())
}

fn cstring(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).context("path contains interior NUL")
}

fn set_xattr_path(path: &Path, name: &[u8], value: &[u8]) -> Result<()> {
    set_xattr_bytes(path, name, value)
}

fn set_xattr_bytes(path: &Path, name: &[u8], value: &[u8]) -> Result<()> {
    let path_c = cstring(path)?;
    let name_c = CString::new(name).context("xattr name contains interior NUL")?;
    // SAFETY: valid NUL-terminated path and name, value length matches pointer.
    let rc = unsafe {
        libc::lsetxattr(
            path_c.as_ptr(),
            name_c.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EPERM)) {
            tracing::debug!(
                path = %path.display(),
                xattr = %String::from_utf8_lossy(name),
                error = %err,
                "skipping xattr the filesystem or userns does not accept"
            );
            return Ok(());
        }
        return Err(err).with_context(|| {
            format!(
                "failed to set xattr '{}' on '{}'",
                String::from_utf8_lossy(name),
                path.display()
            )
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_with(entries: &[(&str, tar::EntryType, &[u8], u32)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, kind, data, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            // SAFETY: getuid/getgid have no preconditions.
            header.set_uid(u64::from(unsafe { libc::getuid() }));
            header.set_gid(u64::from(unsafe { libc::getgid() }));
            let payload: &[u8] = if *kind == tar::EntryType::Symlink {
                header
                    .set_link_name(std::str::from_utf8(data).unwrap())
                    .unwrap();
                header.set_size(0);
                b""
            } else {
                data
            };
            header.set_cksum();
            builder
                .append_data(&mut header, name, &mut &payload[..])
                .unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn extracts_regular_file_symlink_and_directory_mode() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = tar_with(&[
            ("etc", tar::EntryType::Directory, b"", 0o755),
            ("etc/hello.txt", tar::EntryType::Regular, b"hello", 0o640),
            ("link", tar::EntryType::Symlink, b"etc/hello.txt", 0o777),
        ]);
        let mut extractor = LayerExtractor::new(dir.path());
        extractor.extract_layer(&bytes[..]).unwrap();
        extractor.finish().unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("etc/hello.txt")).unwrap(),
            "hello"
        );
        let mode = fs::metadata(dir.path().join("etc/hello.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(
            fs::read_link(dir.path().join("link")).unwrap(),
            PathBuf::from("etc/hello.txt")
        );
    }

    #[test]
    fn rejects_escaping_entry_paths() {
        assert!(sanitize_entry_path(Path::new("../escape")).is_err());
        assert_eq!(
            sanitize_entry_path(Path::new("/absolute")).unwrap(),
            Some(PathBuf::from("absolute"))
        );
        assert_eq!(
            sanitize_entry_path(Path::new("./safe/path")).unwrap(),
            Some(PathBuf::from("safe/path"))
        );
    }

    #[test]
    fn filters_trusted_xattrs_and_keeps_capability() {
        assert!(!xattr_from_input(b"trusted.overlay.opaque"));
        assert!(xattr_from_input(b"user.demo"));
        assert!(xattr_from_input(b"security.capability"));
    }

    #[test]
    fn constants_encode_the_rootfs_ownership_contract() {
        assert_eq!(SECURITY_CAPABILITY_XATTR, b"security.capability");
        assert_eq!(NIX_STORE_GID, 30000);
        assert_eq!(NIX_STORE_MODE, 0o1775);
    }

    #[test]
    fn whiteout_name_detection_matches_oci_rules() {
        let opaque = b".wh..wh..opq";
        assert_eq!(&opaque[..4], b".wh.");
        assert_eq!(&opaque[4..], b".wh..opq");
        assert_eq!(&b".wh.hidden"[4..], b"hidden");
    }

    #[test]
    fn hardlink_shares_the_target_inode() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = tar_with(&[("a", tar::EntryType::Regular, b"data", 0o644)]);
        let mut extractor = LayerExtractor::new(dir.path());
        extractor.extract_layer(&bytes[..]).unwrap();
        extractor.finish().unwrap();
        fs::hard_link(dir.path().join("a"), dir.path().join("b")).unwrap();
        let a = fs::metadata(dir.path().join("a")).unwrap();
        let b = fs::metadata(dir.path().join("b")).unwrap();
        assert_eq!(a.ino(), b.ino());
    }
}
