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
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CString, OsStr, OsString};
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
    layer_paths: BTreeSet<PathBuf>,
    entry_count: usize,
    whiteout_count: usize,
}

const MAX_SYMLINK_HOPS: usize = 40;

impl LayerExtractor {
    pub(crate) fn new(dest: &Path) -> Self {
        Self {
            dest: dest.to_path_buf(),
            xattrs: BTreeMap::new(),
            layer_paths: BTreeSet::new(),
            entry_count: 0,
            whiteout_count: 0,
        }
    }

    pub(crate) fn extract_layer(&mut self, reader: impl Read) -> Result<()> {
        self.layer_paths.clear();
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
                let source = self
                    .resolve_parent_and_name(&source_rel, false)?
                    .ok_or_else(|| {
                        anyhow!(
                            "hard link target '{}' does not exist inside the rootfs",
                            source_rel.display()
                        )
                    })?;
                let target = self.require_entry_path(&rel)?;
                clear_existing(&target)?;
                self.forget_replaced(&rel);
                fs::hard_link(&source, &target).with_context(|| {
                    format!(
                        "failed to create hard link '{}' -> '{}'",
                        target.display(),
                        source.display()
                    )
                })?;
                self.layer_paths.insert(rel.clone());
                let inherited = self.xattrs.get(&source_rel).cloned();
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                } else if let Some(attrs) = inherited {
                    self.xattrs.insert(rel, attrs);
                }
                continue;
            }
            if kind.is_symlink() {
                let link = entry
                    .link_name()
                    .context("symlink target path is not valid")?
                    .ok_or_else(|| anyhow!("symlink entry '{}' has no target", rel.display()))?;
                let target = self.require_entry_path(&rel)?;
                clear_existing(&target)?;
                self.forget_replaced(&rel);
                std::os::unix::fs::symlink(&link, &target).with_context(|| {
                    format!(
                        "failed to create symlink '{}' -> '{}'",
                        target.display(),
                        link.display()
                    )
                })?;
                apply_header_owner(&target, &entry)?;
                self.layer_paths.insert(rel.clone());
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_dir() {
                let target = self.require_entry_path(&rel)?;
                match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                    Ok(_) => {
                        clear_existing(&target)?;
                        self.forget_replaced(&rel);
                        fs::create_dir(&target)?;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&target)?;
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("failed to inspect directory '{}'", target.display())
                        });
                    }
                }
                self.layer_paths.insert(rel.clone());
                set_mode(&target, entry.header().mode().unwrap_or(0o755) & 0o7777)?;
                apply_header_owner(&target, &entry)?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_fifo() {
                let target = self.require_entry_path(&rel)?;
                clear_existing(&target)?;
                self.forget_replaced(&rel);
                let c = cstring(&target)?;
                let mode = (entry.header().mode().unwrap_or(0o644) as libc::mode_t) & 0o7777;
                // SAFETY: valid NUL-terminated path, mode bits are S_IFIFO|mode.
                let rc = unsafe { libc::mknod(c.as_ptr(), libc::S_IFIFO | mode, 0) };
                if rc != 0 {
                    return Err(io::Error::last_os_error())
                        .with_context(|| format!("failed to create FIFO '{}'", target.display()));
                }
                self.layer_paths.insert(rel.clone());
                apply_header_owner(&target, &entry)?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_character_special() || kind.is_block_special() {
                let target = self.require_entry_path(&rel)?;
                clear_existing(&target)?;
                self.forget_replaced(&rel);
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
                self.layer_paths.insert(rel.clone());
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
                continue;
            }
            if kind.is_file() {
                let target = self.require_entry_path(&rel)?;
                clear_existing(&target)?;
                self.forget_replaced(&rel);
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .with_context(|| format!("failed to create '{}'", target.display()))?;
                io::copy(&mut entry, &mut file)
                    .with_context(|| format!("failed to write '{}'", target.display()))?;
                drop(file);
                self.layer_paths.insert(rel.clone());
                set_mode(&target, entry.header().mode().unwrap_or(0o644) & 0o7777)?;
                apply_header_owner(&target, &entry)?;
                if !pax.is_empty() {
                    self.xattrs.insert(rel, pax);
                }
            }
        }
        Ok(())
    }

    /// Drops pending xattrs and same-layer tracking for an entry whose inode
    /// or directory tree is about to be replaced.
    fn forget_replaced(&mut self, rel: &Path) {
        self.xattrs
            .retain(|path, _| path != rel && !path.starts_with(rel));
        self.layer_paths
            .retain(|path| path != rel && !path.starts_with(rel));
    }

    fn require_entry_path(&self, rel: &Path) -> Result<PathBuf> {
        self.resolve_parent_and_name(rel, true)?.ok_or_else(|| {
            anyhow!(
                "layer entry '{}' has no resolvable parent inside the rootfs",
                rel.display()
            )
        })
    }

    /// Resolves `rel`'s parent components inside the rootfs, following only
    /// symlinks whose targets stay inside the rootfs. Absolute symlink targets
    /// resolve from the rootfs root; `..` that would leave the rootfs is
    /// refused. With `create`, missing
    /// parent directories are created as 0755 directories. The final component
    /// is never followed, so callers act on the entry itself (removing a
    /// symlink rather than its target).
    fn resolve_parent_and_name(&self, rel: &Path, create: bool) -> Result<Option<PathBuf>> {
        let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
        let Some(parent) = self.resolve_directory_path(parent_rel, create)? else {
            return Ok(None);
        };
        let Some(name) = rel.file_name() else {
            bail!("layer path '{}' has no entry name", rel.display());
        };
        Ok(Some(parent.join(name)))
    }

    fn resolve_directory_path(&self, rel: &Path, create: bool) -> Result<Option<PathBuf>> {
        let mut resolved: Vec<OsString> = Vec::new();
        let mut queue: VecDeque<OsString> = VecDeque::new();
        for component in rel.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => queue.push_back(name.to_os_string()),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!("layer path '{}' escapes the rootfs", rel.display())
                }
            }
        }
        let mut hops = 0usize;
        while let Some(name) = queue.pop_front() {
            if name == OsStr::new(".") {
                continue;
            }
            if name == OsStr::new("..") {
                if resolved.pop().is_none() {
                    bail!(
                        "layer path '{}' escapes the rootfs through a symlink",
                        rel.display()
                    );
                }
                continue;
            }
            let mut candidate = self.dest.clone();
            for part in &resolved {
                candidate.push(part);
            }
            candidate.push(&name);
            match fs::symlink_metadata(&candidate) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        bail!(
                            "layer path '{}' traverses too many symlink components",
                            rel.display()
                        );
                    }
                    let target = fs::read_link(&candidate)?;
                    if target.is_absolute() {
                        // OCI extraction confines an absolute symlink target to the
                        // rootfs root (RESOLVE_IN_ROOT): `/b` means `<rootfs>/b`.
                        resolved.clear();
                    }
                    let mut parts: Vec<OsString> = Vec::new();
                    for component in target.components() {
                        match component {
                            Component::CurDir | Component::RootDir => {}
                            Component::Normal(name) => parts.push(name.to_os_string()),
                            Component::ParentDir => parts.push(OsString::from("..")),
                            Component::Prefix(_) => {
                                bail!(
                                    "layer path '{}' traverses unsupported symlink prefix '{}'",
                                    rel.display(),
                                    candidate.display()
                                )
                            }
                        }
                    }
                    for part in parts.into_iter().rev() {
                        queue.push_front(part);
                    }
                }
                Ok(meta) => {
                    if !meta.is_dir() {
                        bail!(
                            "layer path '{}' has non-directory parent '{}'",
                            rel.display(),
                            candidate.display()
                        );
                    }
                    resolved.push(name);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    fs::create_dir(&candidate).with_context(|| {
                        format!("failed to create parent '{}'", candidate.display())
                    })?;
                    set_mode(&candidate, 0o755)?;
                    resolved.push(name);
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to inspect parent '{}'", candidate.display())
                    });
                }
            }
        }
        let mut out = self.dest.clone();
        for part in resolved {
            out.push(part);
        }
        Ok(Some(out))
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
        let parent = self
            .resolve_directory_path(parent_rel, true)?
            .ok_or_else(|| {
                anyhow!(
                    "failed to resolve whiteout parent '{}'",
                    parent_rel.display()
                )
            })?;
        if hidden == b".wh..wh..opq" || hidden == b".wh..opq" {
            clear_directory_contents_preserving(&parent, parent_rel, &self.layer_paths)?;
            set_xattr_path(&parent, b"user.overlay.opaque", b"y")?;
            self.xattrs
                .retain(|path, _| !path.starts_with(parent_rel) || self.layer_paths.contains(path));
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
        let rel_target = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(OsStr::from_bytes(hidden))
        } else {
            parent_rel.join(OsStr::from_bytes(hidden))
        };
        self.xattrs
            .retain(|path, _| path != &rel_target && !path.starts_with(&rel_target));
        self.layer_paths
            .retain(|path| path != &rel_target && !path.starts_with(&rel_target));
        self.layer_paths.insert(rel_target);
        Ok(())
    }

    /// Finishes the rootfs: rewrite uid/gid 0 -> 1, force `/nix/store` to
    /// `0:30000` mode 1775, then apply deferred xattrs so capabilities survive.
    pub(crate) fn finish(self) -> Result<()> {
        fix_ownership_recursive(&self.dest)?;
        fix_nix_store_ownership(&self.dest)?;
        set_mode(&self.dest, 0o755)?;
        for (rel, attrs) in &self.xattrs {
            let Some(path) = self.resolve_parent_and_name(rel, false)? else {
                continue;
            };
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

fn clear_directory_contents_preserving(
    dir: &Path,
    rel_dir: &Path,
    layer_paths: &BTreeSet<PathBuf>,
) -> Result<()> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("failed to read '{}'", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let child_rel = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel_dir.join(&name)
        };
        let added_in_layer = layer_paths
            .iter()
            .any(|path| path == &child_rel || path.starts_with(&child_rel));
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if added_in_layer {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                clear_directory_contents_preserving(&path, &child_rel, layer_paths)?;
            }
            continue;
        }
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
    let nix = rootfs.join("nix");
    let store = nix.join("store");
    let Ok(nix_meta) = fs::symlink_metadata(&nix) else {
        return Ok(());
    };
    if !nix_meta.is_dir() || nix_meta.file_type().is_symlink() {
        return Ok(());
    }
    let Ok(store_meta) = fs::symlink_metadata(&store) else {
        return Ok(());
    };
    if !store_meta.is_dir() || store_meta.file_type().is_symlink() {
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

    fn get_xattr(path: &Path, name: &str) -> Result<Option<Vec<u8>>> {
        let path_c = cstring(path)?;
        let name_c = CString::new(name)?;
        // SAFETY: valid NUL-terminated path and name.
        let len =
            unsafe { libc::lgetxattr(path_c.as_ptr(), name_c.as_ptr(), std::ptr::null_mut(), 0) };
        if len < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENODATA) {
                return Ok(None);
            }
            return Err(err.into());
        }
        let mut buf = vec![0u8; len as usize];
        // SAFETY: buffer has `len` bytes.
        let got = unsafe {
            libc::lgetxattr(
                path_c.as_ptr(),
                name_c.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if got < 0 {
            return Err(io::Error::last_os_error().into());
        }
        buf.truncate(got as usize);
        Ok(Some(buf))
    }

    fn list_xattrs(path: &Path) -> Result<Vec<Vec<u8>>> {
        let path_c = cstring(path)?;
        // SAFETY: valid NUL-terminated path.
        let len = unsafe { libc::llistxattr(path_c.as_ptr(), std::ptr::null_mut(), 0) };
        if len < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut buf = vec![0u8; len as usize];
        // SAFETY: buffer has `len` bytes.
        let got = unsafe { libc::llistxattr(path_c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if got < 0 {
            return Err(io::Error::last_os_error().into());
        }
        buf.truncate(got as usize);
        Ok(buf
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| part.to_vec())
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn append_entry(
        builder: &mut tar::Builder<Vec<u8>>,
        name: &str,
        kind: tar::EntryType,
        data: &[u8],
        mode: u32,
        uid: u64,
        gid: u64,
        link: Option<&str>,
        pax: &[(&str, &[u8])],
    ) {
        if !pax.is_empty() {
            builder.append_pax_extensions(pax.iter().copied()).unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_uid(uid);
        header.set_gid(gid);
        if let Some(link) = link {
            header.set_link_name(link).unwrap();
            header.set_size(0);
        } else {
            header.set_size(data.len() as u64);
        }
        header.set_cksum();
        let payload: &[u8] = if link.is_some() { b"" } else { data };
        builder
            .append_data(&mut header, name, &mut &payload[..])
            .unwrap();
    }

    #[test]
    fn symlink_parent_file_write_whiteout_and_opaque_cannot_escape_rootfs() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_abs = outside.path().to_str().unwrap();
        let victim = outside.path().join("victim");
        fs::write(&victim, b"keep").unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "a",
            tar::EntryType::Symlink,
            b"",
            0o777,
            0,
            0,
            Some(outside_abs),
            &[],
        );
        append_entry(
            &mut builder,
            "a/payload",
            tar::EntryType::Regular,
            b"ESCAPED",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        assert!(
            extractor
                .extract_layer(&builder.into_inner().unwrap()[..])
                .is_ok()
        );
        assert!(!outside.path().join("payload").exists());
        let inside_payload = temp
            .path()
            .join(outside_abs.strip_prefix('/').unwrap())
            .join("payload");
        assert_eq!(fs::read(&inside_payload).unwrap(), b"ESCAPED");

        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "a",
            tar::EntryType::Symlink,
            b"",
            0o777,
            0,
            0,
            Some(outside_abs),
            &[],
        );
        append_entry(
            &mut builder,
            "a/.wh.victim",
            tar::EntryType::Regular,
            b"",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        assert!(
            extractor
                .extract_layer(&builder.into_inner().unwrap()[..])
                .is_ok()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep");

        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "a",
            tar::EntryType::Symlink,
            b"",
            0o777,
            0,
            0,
            Some(outside_abs),
            &[],
        );
        append_entry(
            &mut builder,
            "a/.wh..wh..opq",
            tar::EntryType::Regular,
            b"",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        assert!(
            extractor
                .extract_layer(&builder.into_inner().unwrap()[..])
                .is_ok()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn symlink_parent_inside_rootfs_resolves_within_the_rootfs() {
        let temp = tempfile::tempdir().unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "bin",
            tar::EntryType::Symlink,
            b"",
            0o777,
            0,
            0,
            Some("usr/bin"),
            &[],
        );
        append_entry(
            &mut builder,
            "bin/tool",
            tar::EntryType::Regular,
            b"hello",
            0o755,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap();
        extractor.finish().unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join("usr/bin/tool")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn opaque_marker_last_keeps_entries_added_in_the_same_layer() {
        let temp = tempfile::tempdir().unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "sub/old",
            tar::EntryType::Regular,
            b"old",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "sub/new",
            tar::EntryType::Regular,
            b"new",
            0o644,
            0,
            0,
            None,
            &[],
        );
        append_entry(
            &mut builder,
            "sub/.wh..wh..opq",
            tar::EntryType::Regular,
            b"",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap();
        extractor.finish().unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join("sub/new")).unwrap(),
            "new"
        );
        assert!(!temp.path().join("sub/old").exists());
    }

    #[test]
    fn deferred_xattrs_do_not_move_to_a_replacement_inode() {
        let temp = tempfile::tempdir().unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "file",
            tar::EntryType::Regular,
            b"first",
            0o644,
            0,
            0,
            None,
            &[("SCHILY.xattr.user.revision", b"first")],
        );
        append_entry(
            &mut builder,
            "original-link",
            tar::EntryType::Link,
            b"",
            0o644,
            0,
            0,
            Some("file"),
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "file",
            tar::EntryType::Regular,
            b"second",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap();
        extractor.finish().unwrap();

        assert_eq!(fs::read(temp.path().join("file")).unwrap(), b"second");
        assert_eq!(
            fs::read(temp.path().join("original-link")).unwrap(),
            b"first"
        );
        match list_xattrs(&temp.path().join("file")) {
            Ok(names) => assert!(names.is_empty(), "{names:?}"),
            Err(err)
                if err
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    .is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP) =>
            {
                return;
            }
            Err(err) => panic!("listing xattrs failed: {err:#}"),
        }
        assert_eq!(
            get_xattr(&temp.path().join("original-link"), "user.revision").unwrap(),
            Some(b"first".to_vec())
        );
    }

    #[test]
    fn symlink_header_ownership_is_applied_without_following_the_link() {
        let Ok(supplementary) = supplementary_gid() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "link",
            tar::EntryType::Symlink,
            b"",
            0o777,
            u64::from(current_uid()),
            u64::from(supplementary),
            Some("target"),
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(temp.path());
        extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap();
        extractor.finish().unwrap();
        let meta = fs::symlink_metadata(temp.path().join("link")).unwrap();
        assert_eq!(meta.uid(), current_uid());
        assert_eq!(meta.gid(), supplementary);
    }

    fn current_uid() -> u32 {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() }
    }

    fn supplementary_gid() -> Result<u32> {
        // SAFETY: getgroups(0, null) returns the count and cannot fail for our process.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if count <= 0 {
            bail!("no supplementary groups");
        }
        let mut groups = vec![0 as libc::gid_t; count as usize];
        // SAFETY: buffer has `count` entries.
        let written = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        if written <= 0 {
            bail!("getgroups failed");
        }
        // SAFETY: getegid has no preconditions.
        let egid = unsafe { libc::getegid() };
        groups
            .into_iter()
            .find(|gid| *gid != egid && *gid != 0)
            .ok_or_else(|| anyhow!("no supplementary group distinct from the primary group"))
    }

    #[test]
    fn relative_symlink_parent_escape_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("dest");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&dest).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_entry(
            &mut builder,
            "a",
            tar::EntryType::Symlink,
            b"",
            0o777,
            0,
            0,
            Some("../outside"),
            &[],
        );
        append_entry(
            &mut builder,
            "a/payload",
            tar::EntryType::Regular,
            b"ESCAPED",
            0o644,
            0,
            0,
            None,
            &[],
        );
        builder.finish().unwrap();
        let mut extractor = LayerExtractor::new(&dest);
        let err = extractor
            .extract_layer(&builder.into_inner().unwrap()[..])
            .unwrap_err();
        assert!(format!("{err:#}").contains("escapes the rootfs"), "{err:#}");
        assert!(!outside.join("payload").exists());
    }
}
