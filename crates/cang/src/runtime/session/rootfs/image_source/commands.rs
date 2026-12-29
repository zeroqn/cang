use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process;

use kiri_image::oci::{Descriptor, Manifest};
use kiri_image::store::{Image as KiriImage, Pin};
use kiri_image::{Platform, Reference, Store as KiriStore};

use crate::runtime::launch::plan::ImageSelection;
use crate::runtime::session::rootfs::task::BtrfsRootfsCommands;
use crate::runtime::session::rootfs::task::{create_traversable_dir_all, ensure_traversable_dir};

use super::{
    BTRFS_IMAGE_CACHE_DIR, BtrfsImageCacheEntry, CACHE_METADATA_FILE, CACHE_ROOTFS_DIR,
    INTERNAL_IMAGE_CACHE_DIRS, ImageSourceCacheStatus, ImageSourceRootfs,
    digest_from_digest_key_path_component, digest_from_reference, format_cache_metadata,
    materialize_btrfs_source_rootfs, open_existing_store, open_store, parse_cache_metadata,
    remove_cache_entry_tree, reset_cache_entry, safe_digest_key,
};

const STAGING_DIR: &str = ".staging";
/// Largest archive file cang will import, compressed on disk and as the
/// decompressed tar stream. Normal large images fit below this; a sparse or
/// streaming bomb is refused from metadata or the capped reader before the
/// store grows without bound.
const MAX_IMAGE_ARCHIVE_BYTES: u64 = 64 << 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageCacheCommand {
    Import {
        archive: PathBuf,
        name: Option<String>,
    },
    Sync {
        reference: String,
    },
    List,
    Remove {
        target: String,
        dry_run: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageCacheCommandOutput {
    Import(ImageImportReport),
    Sync(ImageSyncReport),
    List(Vec<ImageCacheListEntry>),
    Remove(ImageRemoveReport),
    RemoveDryRun(ImageRemoveReport),
}

impl ImageCacheCommandOutput {
    pub(crate) fn render_stdout(&self) -> String {
        match self {
            Self::Import(report) => report.render_stdout(),
            Self::Sync(report) => report.render_stdout(),
            Self::List(entries) => render_list_stdout(entries),
            Self::Remove(report) | Self::RemoveDryRun(report) => report.render_stdout(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageImportReport {
    pub(crate) reference: String,
    pub(crate) digest: String,
    pub(crate) images: usize,
}

impl ImageImportReport {
    fn render_stdout(&self) -> String {
        format!(
            "imported\t{}\t{}\t(images={})\n",
            self.reference, self.digest, self.images
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageSyncReport {
    pub(crate) reference: String,
    pub(crate) digest: Option<String>,
    pub(crate) digest_key: Option<String>,
    pub(crate) cache_status: ImageSourceCacheStatus,
    pub(crate) cache_path: Option<PathBuf>,
}

impl ImageSyncReport {
    fn render_stdout(&self) -> String {
        let digest = self.digest.as_deref().unwrap_or("<unknown>");
        let digest_key = self.digest_key.as_deref().unwrap_or("<none>");
        let cache_path = self
            .cache_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<none>".to_owned());
        format!(
            "synced\t{}\t{}\t{}\t{}\t{}\n",
            self.reference,
            digest,
            digest_key,
            self.cache_status.as_profile_value(),
            cache_path
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageCacheListEntry {
    pub(crate) digest_key: Option<String>,
    pub(crate) digest: Option<String>,
    pub(crate) selected_reference: Option<String>,
    pub(crate) repository: String,
    pub(crate) tag: String,
    pub(crate) status: ImageCacheEntryStatus,
    pub(crate) entry_dir: Option<PathBuf>,
    pub(crate) short_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageCacheEntryStatus {
    Complete,
    Incomplete,
    Invalid,
    Uncached,
}

impl ImageCacheEntryStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Invalid => "invalid",
            Self::Uncached => "uncached",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageRemoveReport {
    pub(crate) target: String,
    pub(crate) actions: Vec<String>,
}

impl ImageRemoveReport {
    fn render_stdout(&self) -> String {
        if self.actions.is_empty() {
            format!("nothing-to-remove\t{}\n", self.target)
        } else {
            self.actions.join("\n") + "\n"
        }
    }
}

pub(crate) fn run_image_cache_command(
    command: ImageCacheCommand,
    image_cache_root: &Path,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<ImageCacheCommandOutput> {
    match command {
        ImageCacheCommand::Import { archive, name } => {
            import_image(&archive, name.as_deref(), image_cache_root)
                .map(ImageCacheCommandOutput::Import)
        }
        ImageCacheCommand::Sync { reference } => {
            sync_image_cache(&reference, image_cache_root, btrfs).map(ImageCacheCommandOutput::Sync)
        }
        ImageCacheCommand::List => {
            list_image_cache(image_cache_root).map(ImageCacheCommandOutput::List)
        }
        ImageCacheCommand::Remove { target, dry_run } => {
            if dry_run {
                preview_remove_image_cache_entry(&target, image_cache_root)
                    .map(ImageCacheCommandOutput::RemoveDryRun)
            } else {
                remove_image_cache_entry(&target, image_cache_root, btrfs)
                    .map(ImageCacheCommandOutput::Remove)
            }
        }
    }
}

fn import_image(
    archive: &Path,
    name: Option<&str>,
    image_cache_root: &Path,
) -> Result<ImageImportReport> {
    let parsed_name = match name {
        Some(requested) => Some(
            Reference::parse(requested)
                .map_err(|err| anyhow!("invalid image reference '{requested}': {err}"))?,
        ),
        None => None,
    };
    let metadata = fs::metadata(archive)
        .with_context(|| format!("failed to read image archive '{}'", archive.display()))?;
    if metadata.is_file() && metadata.len() == 0 {
        bail!("image archive '{}' is empty", archive.display());
    }
    if metadata.is_file() && metadata.len() > MAX_IMAGE_ARCHIVE_BYTES {
        bail!(
            "image archive '{}' is {} bytes; the maximum supported size is {} bytes",
            archive.display(),
            metadata.len(),
            MAX_IMAGE_ARCHIVE_BYTES
        );
    }
    if !metadata.is_file() && !metadata.is_dir() {
        bail!(
            "image archive '{}' is neither a file nor an OCI layout directory",
            archive.display()
        );
    }
    let staging = ImportStagingDir::create(image_cache_root)?;
    let staging_store = KiriStore::open(staging.path().join("oci")).with_context(|| {
        format!(
            "failed to open import staging store '{}'",
            staging.path().join("oci").display()
        )
    })?;
    let work = (|| -> Result<(String, String, usize)> {
        let loaded = if metadata.is_dir() {
            let tar_path = staging.path().join("oci-layout.tar");
            pack_directory_capped(archive, &tar_path)?;
            load_archive_into_store(&staging_store, &tar_path)?
        } else {
            load_archive_into_store(&staging_store, archive)?
        };
        if loaded.is_empty() {
            bail!("image archive '{}' contained no images", archive.display());
        }
        if let Some(parsed) = &parsed_name {
            if loaded.len() > 1 {
                bail!(
                    "image archive '{}' contains {} images; --name can name only one",
                    archive.display(),
                    loaded.len()
                );
            }
            let image = &loaded[0];
            if parsed.is_digest() && parsed.reference != image.digest {
                bail!(
                    "invalid image reference '{}': digest {} does not match the imported image digest {}",
                    parsed.short(),
                    parsed.reference,
                    image.digest
                );
            }
            let target = parsed.short();
            let live = open_store(image_cache_root)?;
            transfer_import(&live, &staging_store, &[(target.clone(), image.clone())])?;
            Ok((target, image.digest.clone(), 1))
        } else {
            let selected: Vec<(String, KiriImage)> = loaded
                .iter()
                .map(|image| (image.name.clone(), image.clone()))
                .collect();
            let first = &loaded[0];
            let report = (first.name.clone(), first.digest.clone(), loaded.len());
            let live = open_store(image_cache_root)?;
            transfer_import(&live, &staging_store, &selected)?;
            Ok(report)
        }
    })();
    let cleanup = staging.cleanup();
    match (work, cleanup) {
        (Ok((reference, digest, images)), Ok(())) => Ok(ImageImportReport {
            reference,
            digest,
            images,
        }),
        (Ok(_), Err(err)) => Err(err.context("failed to clean cang image import staging")),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(cleanup_err)) => Err(cleanup_err.context(format!(
            "failed to clean cang image import staging after error: {err:#}"
        ))),
    }
}

fn transfer_import(
    live: &KiriStore,
    staging: &KiriStore,
    images: &[(String, KiriImage)],
) -> Result<()> {
    let mut digests = BTreeSet::new();
    for (_, image) in images {
        for digest in image.referenced_digests() {
            digests.insert(digest.to_owned());
        }
    }
    let mut pins: Vec<Pin> = Vec::new();
    for digest in digests {
        let source = staging.blob_path(&digest)?;
        if !source.is_file() {
            bail!("imported image references missing blob '{digest}'");
        }
        let destination = live.blob_path(&digest)?;
        if destination.is_file()
            && fs::metadata(&destination)?.len() == fs::metadata(&source)?.len()
        {
            continue;
        }
        let mut writer = live.ingest()?;
        let mut file = File::open(&source)?;
        io::copy(&mut file, &mut writer)?;
        let (got, _size, pin) = writer.finish_pinned()?;
        if got != digest {
            bail!("imported blob '{digest}' hashed to '{got}'");
        }
        pins.push(pin);
    }
    for (name, image) in images {
        let mut record = image.clone();
        record.name = name.clone();
        live.put_image(record).with_context(|| {
            format!("failed to record imported image '{name}' in cang's image store")
        })?;
    }
    drop(pins);
    Ok(())
}

fn load_archive_into_store(store: &KiriStore, path: &Path) -> Result<Vec<KiriImage>> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("failed to read image archive '{}'", path.display()))?;
    if metadata.len() > MAX_IMAGE_ARCHIVE_BYTES {
        bail!(
            "image archive '{}' is {} bytes; the maximum supported size is {} bytes",
            path.display(),
            metadata.len(),
            MAX_IMAGE_ARCHIVE_BYTES
        );
    }
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let (is_gzip, is_zstd) = {
        let head = reader.fill_buf().context("failed to read archive header")?;
        let is_gzip = head.starts_with(&[0x1f, 0x8b]);
        let is_zstd = head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            || matches!(head.first(), Some(0x50..=0x5f)) && head.get(1..3) == Some(&[0x2a, 0x4d]);
        (is_gzip, is_zstd)
    };
    if is_gzip {
        let decoder = flate2::read::MultiGzDecoder::new(reader);
        let mut capped = CappedReader::new(decoder, MAX_IMAGE_ARCHIVE_BYTES);
        let imported = kiri_image::layout::import(store, &mut capped)
            .with_context(|| format!("failed to import image archive '{}'", path.display()))?;
        // `layout::import` stops at the tar end marker; drain the gzip decoder
        // so its footer (CRC and length) is validated and truncation is refused.
        io::copy(&mut capped, &mut io::sink()).with_context(|| {
            format!(
                "image archive '{}' is truncated or has an invalid gzip checksum",
                path.display()
            )
        })?;
        images_from_imported(store, imported)
    } else if is_zstd {
        let decoder = kiri_zstd::Frames::new(reader);
        let mut capped = CappedReader::new(decoder, MAX_IMAGE_ARCHIVE_BYTES);
        let imported = kiri_image::layout::import(store, &mut capped)
            .with_context(|| format!("failed to import image archive '{}'", path.display()))?;
        images_from_imported(store, imported)
    } else {
        let mut capped = CappedReader::new(reader, MAX_IMAGE_ARCHIVE_BYTES);
        let imported = kiri_image::layout::import(store, &mut capped)
            .with_context(|| format!("failed to import image archive '{}'", path.display()))?;
        images_from_imported(store, imported)
    }
}

fn images_from_imported(
    store: &KiriStore,
    imported: kiri_image::layout::Imported,
) -> Result<Vec<KiriImage>> {
    let mut images = Vec::new();
    for descriptor in imported.images {
        let name =
            descriptor_reference_name(&descriptor).unwrap_or_else(|| descriptor.digest.clone());
        let image = image_from_descriptor(store, &descriptor, name)?;
        let config: serde_json::Value =
            serde_json::from_slice(&store.read_config(&image.config_digest)?)
                .context("imported image config is not valid JSON")?;
        store
            .check_diff_ids(&config, &image.layers)
            .map_err(|err| anyhow!("imported image diff_ids do not match its layers: {err}"))?;
        images.push(image);
    }
    Ok(images)
}

fn descriptor_reference_name(descriptor: &Descriptor) -> Option<String> {
    let raw = descriptor
        .annotations
        .get("io.containerd.image.name")
        .or_else(|| {
            descriptor
                .annotations
                .get("org.opencontainers.image.ref.name")
        })?;
    if raw.is_empty() {
        return None;
    }
    Some(
        Reference::parse(raw)
            .map(|reference| reference.short())
            .unwrap_or_else(|_| raw.clone()),
    )
}

fn image_from_descriptor(
    store: &KiriStore,
    descriptor: &Descriptor,
    name: String,
) -> Result<KiriImage> {
    let bytes = store
        .read_manifest(&descriptor.digest)
        .with_context(|| format!("failed to read manifest '{}'", descriptor.digest))?;
    let manifest = Manifest::parse(&bytes)
        .with_context(|| format!("failed to parse manifest '{}'", descriptor.digest))?;
    if manifest.is_index() {
        let host = Platform::host_linux();
        let child = manifest
            .manifests
            .iter()
            .find(|child| {
                let platform_matches = child.platform.as_ref().is_none_or(|platform| {
                    platform.os == host.os && platform.architecture == host.architecture
                });
                platform_matches
                    && u64::try_from(child.size)
                        .ok()
                        .is_some_and(|size| store.has_blob(&child.digest, size))
            })
            .ok_or_else(|| {
                anyhow!(
                    "OCI index '{}' has no {}/{} manifest for this host",
                    descriptor.digest,
                    host.os,
                    host.architecture
                )
            })?;
        kiri_image::oci::image_from_manifest(
            store,
            name,
            &child.digest,
            Some(descriptor.digest.clone()),
        )
        .map_err(Into::into)
    } else {
        kiri_image::oci::image_from_manifest(store, name, &descriptor.digest, None)
            .map_err(Into::into)
    }
}

struct CappedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R> CappedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read: 0,
            limit,
        }
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.read);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            return if self.inner.read(&mut probe)? == 0 {
                Ok(0)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("image archive exceeds the {}-byte limit", self.limit),
                ))
            };
        }
        let cap = (buf.len() as u64).min(remaining) as usize;
        let n = self.inner.read(&mut buf[..cap])?;
        self.read += n as u64;
        Ok(n)
    }
}

fn pack_directory_capped(dir: &Path, tar_path: &Path) -> Result<()> {
    let total = directory_regular_file_bytes(dir)?;
    if total > MAX_IMAGE_ARCHIVE_BYTES {
        bail!(
            "OCI layout directory '{}' is {} bytes; the maximum supported size is {} bytes",
            dir.display(),
            total,
            MAX_IMAGE_ARCHIVE_BYTES
        );
    }
    let file = File::create(tar_path)
        .with_context(|| format!("failed to create '{}'", tar_path.display()))?;
    let mut builder = tar::Builder::new(file);
    append_directory(&mut builder, dir, Path::new(""))?;
    builder.finish()?;
    drop(builder);
    Ok(())
}

fn directory_regular_file_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?
    {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            total = total
                .checked_add(directory_regular_file_bytes(&entry.path())?)
                .ok_or_else(|| anyhow!("OCI layout directory size overflow"))?;
        } else if meta.is_file() {
            total = total
                .checked_add(meta.len())
                .ok_or_else(|| anyhow!("OCI layout directory size overflow"))?;
        }
    }
    Ok(total)
}

fn append_directory(builder: &mut tar::Builder<File>, root: &Path, prefix: &Path) -> Result<()> {
    let mut entries = fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_name = entry.file_name();
        let rel = prefix.join(&file_name);
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            builder.append_dir(&rel, &path)?;
            append_directory(builder, &path, &rel)?;
        } else if meta.is_file() {
            let mut file = File::open(&path)?;
            builder.append_file(&rel, &mut file)?;
        }
    }
    Ok(())
}

fn sync_image_cache(
    reference: &str,
    image_cache_root: &Path,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<ImageSyncReport> {
    let reference = reference.trim();
    if reference.is_empty() {
        bail!("image reference must not be empty");
    }
    let (selection, selected_name) = resolve_sync_selection(reference, image_cache_root)?;

    let staging = ImageCacheStagingDir::create(image_cache_root)?;
    let staging_rootfs = staging.path().join(CACHE_ROOTFS_DIR);
    let materialized =
        materialize_btrfs_source_rootfs(&selection, &staging_rootfs, image_cache_root, btrfs);
    let cleanup = staging.cleanup(btrfs);

    let mut rootfs = match (materialized, cleanup) {
        (Ok(rootfs), Ok(())) => rootfs,
        (Ok(_), Err(cleanup_err)) => return Err(cleanup_err),
        (Err(err), Ok(())) => return Err(err),
        (Err(err), Err(cleanup_err)) => {
            return Err(cleanup_err.context(format!(
                "failed to clean cang image cache staging after sync error: {err:#}"
            )));
        }
    };

    if let Some(name) = selected_name {
        rootfs.selected_reference = name;
        if let Some(cache_path) = rootfs.cache_profile.cache_path.as_deref() {
            let metadata_path = cache_path.join(CACHE_METADATA_FILE);
            fs::write(&metadata_path, format_cache_metadata(&rootfs)).with_context(|| {
                format!(
                    "failed to update cang image cache metadata '{}'",
                    metadata_path.display()
                )
            })?;
        }
    }
    Ok(ImageSyncReport {
        reference: rootfs.selected_reference,
        digest: rootfs.image_digest,
        digest_key: rootfs.cache_profile.digest_key,
        cache_status: rootfs.cache_profile.status,
        cache_path: rootfs.cache_profile.cache_path,
    })
}

fn list_image_cache(image_cache_root: &Path) -> Result<Vec<ImageCacheListEntry>> {
    let cache_dir = image_cache_root.join(BTRFS_IMAGE_CACHE_DIR);
    let mut entries = Vec::new();
    if cache_dir.is_dir() {
        for dir_entry in fs::read_dir(&cache_dir)
            .with_context(|| format!("failed to read cang image cache '{}'", cache_dir.display()))?
        {
            let dir_entry = dir_entry?;
            if !dir_entry.file_type()?.is_dir() {
                continue;
            }
            let digest_key = dir_entry.file_name().to_string_lossy().to_string();
            if INTERNAL_IMAGE_CACHE_DIRS.contains(&digest_key.as_str()) {
                continue;
            }
            entries.push(read_list_entry(digest_key, dir_entry.path()));
        }
    }
    if let Some(store) = open_existing_store(image_cache_root)? {
        let store_images = store
            .images()
            .context("failed to read cang's shared image store index")?;
        for image in store_images {
            let already_cached = entries.iter().any(|entry| {
                entry.status != ImageCacheEntryStatus::Uncached
                    && entry.digest.as_deref() == Some(image.digest.as_str())
                    && entry.selected_reference.as_deref() == Some(image.name.as_str())
            });
            if already_cached {
                continue;
            }
            let (repository, tag) = split_reference(&image.name);
            entries.push(ImageCacheListEntry {
                digest_key: None,
                digest: Some(image.digest.clone()),
                selected_reference: Some(image.name.clone()),
                repository,
                tag,
                status: ImageCacheEntryStatus::Uncached,
                entry_dir: None,
                short_path: None,
            });
        }
    }
    for entry in &mut entries {
        entry.short_path = entry.entry_dir.as_ref().and_then(|entry_dir| {
            let stripped = entry_dir.strip_prefix(image_cache_root).ok()?;
            Some(stripped.display().to_string())
        });
    }
    entries.sort_by_key(|entry| {
        (
            entry.digest_key.clone().unwrap_or_default(),
            entry.repository.clone(),
            entry.tag.clone(),
        )
    });
    Ok(entries)
}

fn read_list_entry(digest_key: String, entry_dir: PathBuf) -> ImageCacheListEntry {
    let rootfs_path = entry_dir.join(CACHE_ROOTFS_DIR);
    let metadata_path = entry_dir.join(CACHE_METADATA_FILE);
    if !rootfs_path.is_dir() || !metadata_path.is_file() {
        return ImageCacheListEntry::cached(
            digest_key.clone(),
            digest_from_digest_key_path_component(&digest_key),
            None,
            ImageCacheEntryStatus::Incomplete,
            entry_dir,
        );
    }
    match fs::read_to_string(&metadata_path)
        .with_context(|| format!("failed to read '{}'", metadata_path.display()))
        .and_then(|metadata| parse_cache_metadata(&metadata, &rootfs_path))
    {
        Ok(rootfs) => {
            let digest = rootfs.image_digest.clone();
            let status = if digest
                .as_deref()
                .and_then(|digest| safe_digest_key(digest).ok())
                .as_deref()
                == Some(digest_key.as_str())
            {
                ImageCacheEntryStatus::Complete
            } else {
                ImageCacheEntryStatus::Invalid
            };
            ImageCacheListEntry::cached(
                digest_key,
                digest,
                Some(rootfs.selected_reference),
                status,
                entry_dir,
            )
        }
        Err(_) => ImageCacheListEntry::cached(
            digest_key.clone(),
            digest_from_digest_key_path_component(&digest_key),
            None,
            ImageCacheEntryStatus::Invalid,
            entry_dir,
        ),
    }
}

impl ImageCacheListEntry {
    fn cached(
        digest_key: String,
        digest: Option<String>,
        selected_reference: Option<String>,
        status: ImageCacheEntryStatus,
        entry_dir: PathBuf,
    ) -> Self {
        let (repository, tag) = selected_reference
            .as_deref()
            .map(split_reference)
            .unwrap_or_else(|| ("<unknown>".to_owned(), "<unknown>".to_owned()));
        Self {
            digest_key: Some(digest_key),
            digest,
            selected_reference,
            repository,
            tag,
            status,
            entry_dir: Some(entry_dir),
            short_path: None,
        }
    }

    fn sync_reference(&self) -> Option<String> {
        self.selected_reference
            .clone()
            .or_else(|| named_reference(&self.repository, &self.tag))
    }
}

enum SelectorResolution {
    None,
    One(ImageCacheListEntry),
    Multiple(Vec<ImageCacheListEntry>),
}

/// Resolves what `images sync` should materialize and which reference to record
/// on the cache entry. Digest selectors follow their immutable digest with pull
/// policy `Missing`. Tag selectors pull (`Always`, then cached `Missing` fallback)
/// because a tag can move on the registry; once a tag move leaves two cached rows
/// carrying the same tag, that shared tag is still unambiguous to sync.
fn resolve_sync_selection(
    reference: &str,
    image_cache_root: &Path,
) -> Result<(ImageSelection, Option<String>)> {
    let local = resolve_local_selector(image_cache_root, reference)?;
    let is_digest = digest_from_reference(reference).is_some()
        || reference.starts_with("sha256-")
        || match &local {
            SelectorResolution::One(row) => row_digest_selector_match(row, reference).is_some(),
            SelectorResolution::Multiple(rows) => rows
                .iter()
                .any(|row| row_digest_selector_match(row, reference).is_some()),
            SelectorResolution::None => false,
        };
    if is_digest {
        let selected_name = match &local {
            SelectorResolution::One(row) => row.selected_reference.clone(),
            _ => None,
        };
        let digest_reference = resolve_sync_reference(reference, image_cache_root)?;
        return Ok((
            ImageSelection::Explicit {
                reference: digest_reference,
            },
            selected_name,
        ));
    }

    let tag_reference = match &local {
        SelectorResolution::None => reference.to_owned(),
        SelectorResolution::One(row) => row.sync_reference().ok_or_else(|| {
            anyhow!("image selector '{reference}' matched a row without a usable image reference")
        })?,
        SelectorResolution::Multiple(rows) => {
            let mut references = rows.iter().map(ImageCacheListEntry::sync_reference);
            let first = references.next().flatten();
            match first {
                Some(first)
                    if references.all(|candidate| candidate.as_deref() == Some(first.as_str())) =>
                {
                    first
                }
                _ => bail!(
                    "image selector '{reference}' matched multiple rows; refusing to sync; candidates: {}",
                    format_selector_candidates(rows)
                ),
            }
        }
    };
    if digest_from_reference(&tag_reference).is_some() {
        return Ok((
            ImageSelection::Explicit {
                reference: tag_reference.clone(),
            },
            Some(tag_reference),
        ));
    }
    Ok((
        ImageSelection::ExplicitRefresh {
            reference: tag_reference.clone(),
        },
        Some(tag_reference),
    ))
}

fn resolve_sync_reference(reference: &str, image_cache_root: &Path) -> Result<String> {
    match resolve_local_selector(image_cache_root, reference)? {
        SelectorResolution::One(row) => {
            if let Some(digest) = row_digest_selector_match(&row, reference) {
                return Ok(digest);
            }
            row.sync_reference().ok_or_else(|| {
                anyhow!(
                    "image selector '{reference}' matched a row without a usable image reference"
                )
            })
        }
        SelectorResolution::Multiple(rows) => bail!(
            "image selector '{reference}' matched multiple rows; refusing to sync; candidates: {}",
            format_selector_candidates(&rows)
        ),
        SelectorResolution::None => Ok(reference.to_owned()),
    }
}

/// The full digest a digest selector (or bare hex prefix) names, when it
/// matched `row`. A digest selector must follow that digest, never a tag that
/// was retagged to another digest since it was cached.
fn row_digest_selector_match(row: &ImageCacheListEntry, selector: &str) -> Option<String> {
    if let Some(digest) = row.digest.as_deref()
        && (digest_token_matches(digest, selector)
            || digest_hex(digest).is_some_and(|hex| prefix_or_exact(selector, hex, 3)))
    {
        return Some(digest.to_owned());
    }
    if let Some(key) = row.digest_key.as_deref()
        && digest_key_token_matches(key, selector)
    {
        return digest_from_digest_key_path_component(key);
    }
    None
}

fn resolve_local_selector(image_cache_root: &Path, selector: &str) -> Result<SelectorResolution> {
    let rows = list_image_cache(image_cache_root)?;
    let mut matched_indexes = BTreeSet::new();
    for (index, row) in rows.iter().enumerate() {
        if row_matches_selector(row, selector) {
            matched_indexes.insert(index);
        }
    }
    let matched = matched_indexes
        .into_iter()
        .map(|index| rows[index].clone())
        .collect::<Vec<_>>();
    Ok(match matched.len() {
        0 => SelectorResolution::None,
        1 => SelectorResolution::One(matched.into_iter().next().expect("one row")),
        _ => SelectorResolution::Multiple(matched),
    })
}

fn row_matches_selector(row: &ImageCacheListEntry, selector: &str) -> bool {
    row.digest.as_deref().is_some_and(|digest| {
        digest_token_matches(digest, selector)
            || digest_hex(digest).is_some_and(|hex| prefix_or_exact(selector, hex, 3))
    }) || row
        .digest_key
        .as_deref()
        .is_some_and(|key| digest_key_token_matches(key, selector))
        || row
            .selected_reference
            .as_deref()
            .is_some_and(|reference| prefix_or_exact(selector, reference, 2))
        || prefix_or_exact_visible(selector, &row.repository, 2)
        || prefix_or_exact_visible(selector, &row.tag, 2)
        || named_reference(&row.repository, &row.tag)
            .as_deref()
            .is_some_and(|reference| prefix_or_exact(selector, reference, 2))
}

fn digest_token_matches(digest: &str, selector: &str) -> bool {
    selector == digest
        || selector
            .strip_prefix("sha256:")
            .is_some_and(|hex_selector| {
                digest_hex(digest).is_some_and(|hex| prefix_or_exact(hex_selector, hex, 3))
            })
}

fn digest_key_token_matches(key: &str, selector: &str) -> bool {
    selector == key
        || selector
            .strip_prefix("sha256-")
            .is_some_and(|hex_selector| {
                key.strip_prefix("sha256-")
                    .is_some_and(|hex| prefix_or_exact(hex_selector, hex, 3))
            })
}

fn prefix_or_exact_visible(selector: &str, token: &str, min_prefix: usize) -> bool {
    if matches!(token, "<none>" | "<unknown>") {
        selector == token
    } else {
        prefix_or_exact(selector, token, min_prefix)
    }
}

fn prefix_or_exact(selector: &str, token: &str, min_prefix: usize) -> bool {
    selector == token || (selector.len() >= min_prefix && token.starts_with(selector))
}

fn split_reference(reference: &str) -> (String, String) {
    if matches!(reference, "<none>" | "<unknown>") {
        return (reference.to_owned(), reference.to_owned());
    }
    if let Some((name, _digest)) = reference.split_once('@') {
        return (name.to_owned(), "<none>".to_owned());
    }
    let last_slash = reference.rfind('/');
    let last_colon = reference.rfind(':');
    if let Some(colon) = last_colon
        && last_slash.is_none_or(|slash| colon > slash)
    {
        return (
            reference[..colon].to_owned(),
            reference[colon + 1..].to_owned(),
        );
    }
    (reference.to_owned(), "<none>".to_owned())
}

fn named_reference(repository: &str, tag: &str) -> Option<String> {
    if matches!(repository, "" | "<none>" | "<unknown>")
        || matches!(tag, "" | "<none>" | "<unknown>")
    {
        None
    } else {
        Some(format!("{repository}:{tag}"))
    }
}

fn digest_hex(digest: &str) -> Option<&str> {
    let (algorithm, hex) = digest.split_once(':')?;
    (algorithm == "sha256" && !hex.is_empty()).then_some(hex)
}

fn short_digest(digest: Option<&str>) -> String {
    digest
        .and_then(digest_hex)
        .map(short_token)
        .unwrap_or_else(|| "<unknown>".to_owned())
}

fn short_token(token: &str) -> String {
    token.chars().take(12).collect()
}

fn format_selector_candidates(rows: &[ImageCacheListEntry]) -> String {
    rows.iter()
        .map(|row| {
            let reference = named_reference(&row.repository, &row.tag)
                .or_else(|| row.selected_reference.clone())
                .unwrap_or_else(|| format!("{}:{}", row.repository, row.tag));
            format!(
                "{} digest {} cache {}",
                reference,
                short_digest(row.digest.as_deref()),
                row.status.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn exact_cache_entry(
    image_cache_root: &Path,
    target: &str,
) -> Result<Option<BtrfsImageCacheEntry>> {
    if target.starts_with("sha256:") {
        let entry = BtrfsImageCacheEntry::new(image_cache_root, target)?;
        return Ok(entry.entry_dir.exists().then_some(entry));
    }
    if target.starts_with("sha256-")
        && let Some(digest) = digest_from_digest_key_path_component(target)
    {
        let entry = BtrfsImageCacheEntry::new(image_cache_root, &digest)?;
        return Ok(entry.entry_dir.exists().then_some(entry));
    }
    Ok(None)
}

enum StoreGuard {
    Remove { name: String, digest: String },
    Skip { reason: String },
}

struct RemoveInspection {
    target: String,
    cache_entry: Option<BtrfsImageCacheEntry>,
    cache_label: Option<String>,
    store_guard: StoreGuard,
}

fn inspect_remove_target(target: &str, image_cache_root: &Path) -> Result<RemoveInspection> {
    let target = target.trim();
    if target.is_empty() {
        bail!("image cache remove target must not be empty");
    }
    if let Some(entry) = exact_cache_entry(image_cache_root, target)? {
        return inspect_cache_entry_remove(target, image_cache_root, entry);
    }
    if target.starts_with("sha256:")
        && let Some(store) = open_existing_store(image_cache_root)?
    {
        let images = store.images()?;
        let matches: Vec<_> = images
            .into_iter()
            .filter(|image| image.digest == target || image.config_digest == target)
            .collect();
        if matches.len() > 1 {
            bail!("image digest selector '{target}' matched multiple store images");
        }
        if let Some(image) = matches.into_iter().next() {
            let cache_entry = BtrfsImageCacheEntry::new(image_cache_root, &image.digest)
                .ok()
                .filter(BtrfsImageCacheEntry::is_complete);
            let cache_label = cache_entry
                .as_ref()
                .and_then(read_cache_metadata_for_remove)
                .map(|cached| cached.selected_reference)
                .or_else(|| Some(image.name.clone()));
            let store_guard = StoreGuard::Remove {
                name: image.name.clone(),
                digest: image.digest.clone(),
            };
            return Ok(RemoveInspection {
                target: target.to_owned(),
                cache_entry,
                cache_label,
                store_guard,
            });
        }
    }
    match resolve_local_selector(image_cache_root, target)? {
        SelectorResolution::One(row) => {
            let entry = match (row.entry_dir.as_ref(), row.digest_key.as_deref()) {
                (Some(entry_dir), Some(digest_key)) => Some(BtrfsImageCacheEntry::from_entry_dir(
                    image_cache_root,
                    entry_dir,
                    digest_key,
                )?),
                _ => None,
            };
            if let Some(entry) = entry {
                if row.status == ImageCacheEntryStatus::Invalid
                    && row.digest.as_deref() != Some(entry.digest.as_str())
                {
                    bail!(
                        "cache entry '{}' metadata digest {} disagrees with directory digest {}; refusing to remove based on invalid cache metadata",
                        entry.digest_key,
                        row.digest.as_deref().unwrap_or("<unknown>"),
                        entry.digest
                    );
                }
                inspect_cache_entry_remove(target, image_cache_root, entry)
            } else {
                inspect_store_row_remove(target, image_cache_root, row)
            }
        }
        SelectorResolution::Multiple(rows) => bail!(
            "image selector '{target}' matched multiple rows; refusing to remove; candidates: {}",
            format_selector_candidates(&rows)
        ),
        SelectorResolution::None => {
            bail!("image selector '{target}' did not match a cang image cache or store row")
        }
    }
}

fn inspect_cache_entry_remove(
    target: &str,
    image_cache_root: &Path,
    entry: BtrfsImageCacheEntry,
) -> Result<RemoveInspection> {
    let cached = read_cache_metadata_for_remove(&entry);
    let cache_label = cached
        .as_ref()
        .map(|cached| cached.selected_reference.clone());
    let expected_digest = entry.digest.clone();
    let store_guard = match cached.as_ref() {
        None => StoreGuard::Skip {
            reason: format!(
                "cache metadata for '{}' is missing or invalid; no selected image reference to guard",
                entry.digest_key
            ),
        },
        Some(cached) => guard_store_removal(
            image_cache_root,
            &cached.selected_reference,
            &expected_digest,
        )?,
    };
    Ok(RemoveInspection {
        target: target.to_owned(),
        cache_entry: Some(entry),
        cache_label,
        store_guard,
    })
}

fn inspect_store_row_remove(
    target: &str,
    image_cache_root: &Path,
    row: ImageCacheListEntry,
) -> Result<RemoveInspection> {
    let Some(reference) = row.selected_reference.clone() else {
        return Ok(RemoveInspection {
            target: target.to_owned(),
            cache_entry: None,
            cache_label: None,
            store_guard: StoreGuard::Skip {
                reason: "store row has no image reference to guard".to_owned(),
            },
        });
    };
    let Some(digest) = row.digest.clone() else {
        return Ok(RemoveInspection {
            target: target.to_owned(),
            cache_entry: None,
            cache_label: Some(reference),
            store_guard: StoreGuard::Skip {
                reason: "store row has no digest to guard".to_owned(),
            },
        });
    };
    let store_guard = guard_store_removal(image_cache_root, &reference, &digest)?;
    Ok(RemoveInspection {
        target: target.to_owned(),
        cache_entry: None,
        cache_label: Some(reference),
        store_guard,
    })
}

fn guard_store_removal(
    image_cache_root: &Path,
    reference: &str,
    expected_digest: &str,
) -> Result<StoreGuard> {
    let Some(store) = open_existing_store(image_cache_root)? else {
        return Ok(StoreGuard::Skip {
            reason: format!(
                "store image '{reference}' is missing; expected digest {expected_digest}"
            ),
        });
    };
    let Some(image) = store.find(reference)? else {
        return Ok(StoreGuard::Skip {
            reason: format!(
                "store image '{reference}' is missing; expected digest {expected_digest}"
            ),
        });
    };
    if image.digest != expected_digest {
        return Ok(StoreGuard::Skip {
            reason: format!(
                "store image '{}' digest {} mismatches target digest {}; skipping store record removal",
                image.name, image.digest, expected_digest
            ),
        });
    }
    Ok(StoreGuard::Remove {
        name: image.name,
        digest: image.digest,
    })
}

fn read_cache_metadata_for_remove(entry: &BtrfsImageCacheEntry) -> Option<ImageSourceRootfs> {
    let metadata = fs::read_to_string(&entry.metadata_path).ok()?;
    let parsed = parse_cache_metadata(&metadata, &entry.rootfs_path).ok()?;
    (parsed.image_digest.as_deref() == Some(entry.digest.as_str())).then_some(parsed)
}

fn remove_image_cache_entry(
    target: &str,
    image_cache_root: &Path,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<ImageRemoveReport> {
    let inspection = inspect_remove_target(target, image_cache_root)?;
    let mut actions = Vec::new();
    if let Some(entry) = &inspection.cache_entry {
        reset_cache_entry(entry, btrfs)?;
        let label = inspection
            .cache_label
            .clone()
            .unwrap_or_else(|| entry.digest_key.clone());
        actions.push(format!(
            "removed-cache\t{label}\t{}\t{}",
            entry.digest_key, entry.digest
        ));
    } else {
        actions.push(format!(
            "skipped-cache\tno btrfs rootfs cache entry for '{}'",
            inspection.target
        ));
    }
    match inspection.store_guard {
        StoreGuard::Remove { name, digest } => {
            // Re-check the digest immediately before removing the store
            // record: a concurrent import may have retagged the name to a
            // different digest while the cache tree was being deleted.
            match guard_store_removal(image_cache_root, &name, &digest)? {
                StoreGuard::Remove { name, digest } => {
                    let store = open_store(image_cache_root)?;
                    let removed = store.remove_image(&name)?;
                    if removed.is_some() {
                        actions.push(format!("removed-store	{name}	{digest}"));
                    } else {
                        actions.push(format!(
                            "skipped-store	store image '{name}' disappeared before removal"
                        ));
                    }
                }
                StoreGuard::Skip { reason } => {
                    actions.push(format!("skipped-store	{reason}"));
                }
            }
        }
        StoreGuard::Skip { reason } => {
            actions.push(format!("skipped-store	{reason}"));
        }
    }
    Ok(ImageRemoveReport {
        target: inspection.target,
        actions,
    })
}

fn preview_remove_image_cache_entry(
    target: &str,
    image_cache_root: &Path,
) -> Result<ImageRemoveReport> {
    let inspection = inspect_remove_target(target, image_cache_root)?;
    let mut actions = Vec::new();
    if let Some(entry) = &inspection.cache_entry {
        let label = inspection
            .cache_label
            .clone()
            .unwrap_or_else(|| entry.digest_key.clone());
        actions.push(format!(
            "would-remove-cache\t{label}\t{}\t{}",
            entry.digest_key, entry.digest
        ));
    } else {
        actions.push(format!(
            "would-skip-cache\tno btrfs rootfs cache entry for '{}'",
            inspection.target
        ));
    }
    match inspection.store_guard {
        StoreGuard::Remove { name, digest } => {
            actions.push(format!("would-remove-store\t{name}\t{digest}"));
        }
        StoreGuard::Skip { reason } => {
            actions.push(format!("would-skip-store\t{reason}"));
        }
    }
    Ok(ImageRemoveReport {
        target: inspection.target,
        actions,
    })
}

fn render_list_stdout(entries: &[ImageCacheListEntry]) -> String {
    let headers = ["REPOSITORY", "TAG", "DIGEST", "CACHE", "PATH"];
    let mut widths: [usize; 5] = [0; 5];
    for (i, hdr) in headers.iter().enumerate() {
        widths[i] = hdr.len();
    }
    for entry in entries {
        let digest = short_digest(entry.digest.as_deref());
        let status = entry.status.as_str();
        let path = entry.short_path.as_deref().unwrap_or("<none>");
        widths[0] = widths[0].max(entry.repository.len());
        widths[1] = widths[1].max(entry.tag.len());
        widths[2] = widths[2].max(digest.len());
        widths[3] = widths[3].max(status.len());
        widths[4] = widths[4].max(path.len());
    }
    let mut output = String::new();
    output.push_str(&format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}\n",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
    ));
    for entry in entries {
        let digest = short_digest(entry.digest.as_deref());
        let status = entry.status.as_str();
        let path = entry.short_path.as_deref().unwrap_or("<none>");
        output.push_str(&format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}\n",
            entry.repository,
            entry.tag,
            digest,
            status,
            path,
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
        ));
    }
    output
}

struct ImportStagingDir {
    path: PathBuf,
    created_dirs: Vec<PathBuf>,
}

impl ImportStagingDir {
    fn create(image_cache_root: &Path) -> Result<Self> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = image_cache_root
            .join(STAGING_DIR)
            .join(format!("import-{}-{nonce}", process::id()));
        let mut created_dirs = Vec::new();
        let mut current = path.clone();
        while fs::symlink_metadata(&current).is_err() {
            created_dirs.push(current.clone());
            let Some(parent) = current.parent() else {
                break;
            };
            if parent == current {
                break;
            }
            current = parent.to_path_buf();
        }
        create_traversable_dir_all(&path).with_context(|| {
            format!(
                "failed to create cang image import staging directory '{}'",
                path.display()
            )
        })?;
        ensure_traversable_dir(&path)?;
        Ok(Self { path, created_dirs })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(self) -> Result<()> {
        if self.path.exists() {
            remove_cache_entry_tree(&self.path).with_context(|| {
                format!(
                    "failed to remove cang image import staging directory '{}'",
                    self.path.display()
                )
            })?;
        }
        for dir in self.created_dirs {
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

struct ImageCacheStagingDir {
    path: PathBuf,
}

impl ImageCacheStagingDir {
    fn create(image_cache_root: &Path) -> Result<Self> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = image_cache_root
            .join(STAGING_DIR)
            .join(format!("sync-{}-{nonce}", process::id()));
        create_traversable_dir_all(&path).with_context(|| {
            format!(
                "failed to create cang image cache staging directory '{}'",
                path.display()
            )
        })?;
        ensure_traversable_dir(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(self, btrfs: &impl BtrfsRootfsCommands) -> Result<()> {
        let rootfs_path = self.path.join(CACHE_ROOTFS_DIR);
        if rootfs_path.exists()
            && let Err(err) = btrfs.delete_btrfs_subvolume(&rootfs_path)
        {
            tracing::debug!(
                path = %rootfs_path.display(),
                error = %format!("{err:#}"),
                "staging rootfs was not a btrfs subvolume; removing its tree"
            );
        }
        if self.path.exists() {
            remove_cache_entry_tree(&self.path).with_context(|| {
                format!(
                    "failed to remove cang image cache staging directory '{}'",
                    self.path.display()
                )
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_match_reference_digest_prefixes_and_never_an_image_id() {
        let row = ImageCacheListEntry {
            digest_key: Some("sha256-".to_owned() + &"a".repeat(64)),
            digest: Some("sha256:".to_owned() + &"a".repeat(64)),
            selected_reference: Some("localhost/cang-multi:alpha1".to_owned()),
            repository: "localhost/cang-multi".to_owned(),
            tag: "alpha1".to_owned(),
            status: ImageCacheEntryStatus::Complete,
            entry_dir: Some(PathBuf::from("/tmp/cache")),
            short_path: None,
        };
        assert!(row_matches_selector(&row, "localhost/cang-multi:alpha"));
        assert!(row_matches_selector(&row, "localhost/cang-multi:alpha1"));
        assert!(row_matches_selector(&row, &"a".repeat(12)));
        assert!(row_matches_selector(
            &row,
            &("sha256:".to_owned() + &"a".repeat(64))
        ));
        assert!(!row_matches_selector(&row, "deadbeefcafe"));
    }

    #[test]
    fn list_header_is_the_five_column_contract() {
        let output = render_list_stdout(&[]);
        let header = output.lines().next().unwrap_or_default();
        let tokens: Vec<&str> = header.split_whitespace().collect();
        assert_eq!(tokens, ["REPOSITORY", "TAG", "DIGEST", "CACHE", "PATH"]);
    }

    #[test]
    fn reference_splitting_keeps_registry_ports_in_repository() {
        assert_eq!(
            split_reference("localhost/cang-multi:alpha1"),
            ("localhost/cang-multi".to_owned(), "alpha1".to_owned())
        );
        assert_eq!(
            split_reference("localhost:5000/app:v1"),
            ("localhost:5000/app".to_owned(), "v1".to_owned())
        );
        assert_eq!(
            split_reference("localhost/cang@sha256:abc"),
            ("localhost/cang".to_owned(), "<none>".to_owned())
        );
    }

    #[test]
    fn legacy_digest_key_round_trips() {
        let key = safe_digest_key("sha256:feedface").unwrap();
        assert_eq!(key, "sha256-feedface");
        assert_eq!(
            digest_from_digest_key_path_component(&key).as_deref(),
            Some("sha256:feedface")
        );
    }

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn sha256_hex(bytes: &[u8]) -> String {
        kiri_image::store::sha256_digest(bytes)
    }

    fn append_tar_entry(builder: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(data.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, name, &mut &data[..])
            .unwrap();
    }

    fn sample_layer() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        append_tar_entry(&mut builder, "revision", b"a");
        builder.into_inner().unwrap()
    }

    fn docker_archive(tags: &[&str], revision: &[u8]) -> Vec<u8> {
        let mut layer_builder = tar::Builder::new(Vec::new());
        append_tar_entry(&mut layer_builder, "revision", revision);
        let layer = layer_builder.into_inner().unwrap();
        let config = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {"Env": ["REV=fixture"]},
            "rootfs": {"type": "layers", "diff_ids": [sha256_hex(&layer)]}
        });
        let config = serde_json::to_vec(&config).unwrap();
        let manifest = serde_json::json!([{
            "Config": "config.json",
            "RepoTags": tags,
            "Layers": ["layer0.tar"]
        }]);
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_tar_entry(&mut builder, "manifest.json", &manifest);
        append_tar_entry(&mut builder, "config.json", &config);
        append_tar_entry(&mut builder, "layer0.tar", &layer);
        builder.into_inner().unwrap()
    }

    fn oci_layout_archive(layer: &[u8]) -> (Vec<u8>, String, String) {
        let layer_digest = sha256_hex(layer);
        let config = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {"Cmd": ["/bin/sh"]},
            "rootfs": {"type": "layers", "diff_ids": [layer_digest]}
        });
        let config = serde_json::to_vec(&config).unwrap();
        let config_digest = sha256_hex(&config);
        let layer_hex = layer_digest.strip_prefix("sha256:").unwrap();
        let config_hex = config_digest.strip_prefix("sha256:").unwrap();
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len()
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": layer_digest,
                "size": layer.len()
            }]
        });
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let manifest_digest = sha256_hex(&manifest);
        let manifest_hex = manifest_digest.strip_prefix("sha256:").unwrap();
        let index = serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": manifest_digest,
                "size": manifest.len(),
                "annotations": {"org.opencontainers.image.ref.name": "localhost/cang:latest"}
            }]
        });
        let index = serde_json::to_vec(&index).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        append_tar_entry(
            &mut builder,
            "oci-layout",
            br#"{"imageLayoutVersion":"1.0.0"}"#,
        );
        append_tar_entry(&mut builder, "index.json", &index);
        append_tar_entry(&mut builder, &format!("blobs/sha256/{layer_hex}"), layer);
        append_tar_entry(&mut builder, &format!("blobs/sha256/{config_hex}"), &config);
        append_tar_entry(
            &mut builder,
            &format!("blobs/sha256/{manifest_hex}"),
            &manifest,
        );
        (
            builder.into_inner().unwrap(),
            manifest_digest,
            config_digest,
        )
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn write_archive(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    struct NoopBtrfs;
    impl BtrfsRootfsCommands for NoopBtrfs {
        fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
            fs::create_dir_all(subvolume)?;
            Ok(())
        }
        fn snapshot_btrfs_subvolume(&self, source: &Path, destination: &Path) -> Result<()> {
            fs::create_dir_all(destination)?;
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                fs::copy(entry.path(), destination.join(entry.file_name()))?;
            }
            Ok(())
        }
        fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
            if subvolume.exists() {
                fs::remove_dir_all(subvolume)?;
            }
            Ok(())
        }
    }

    struct RetagOnDeleteBtrfs {
        cache_root: PathBuf,
        archive: PathBuf,
    }
    impl BtrfsRootfsCommands for RetagOnDeleteBtrfs {
        fn create_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
            fs::create_dir_all(subvolume)?;
            Ok(())
        }
        fn snapshot_btrfs_subvolume(&self, _source: &Path, destination: &Path) -> Result<()> {
            fs::create_dir_all(destination)?;
            Ok(())
        }
        fn delete_btrfs_subvolume(&self, subvolume: &Path) -> Result<()> {
            import_image(&self.archive, None, &self.cache_root)?;
            if subvolume.exists() {
                fs::remove_dir_all(subvolume)?;
            }
            Ok(())
        }
    }

    fn seed_cache_entry(cache_root: &Path, digest: &str, metadata_digest: &str) {
        let entry = BtrfsImageCacheEntry::new(cache_root, digest).unwrap();
        fs::create_dir_all(entry.rootfs_path.join("etc")).unwrap();
        fs::write(
            entry.metadata_path,
            format!("selected_image=localhost/cang:latest\nimage_digest={metadata_digest}\n"),
        )
        .unwrap();
    }

    #[test]
    fn import_validates_before_live_store_and_preserves_unrelated_tags() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let a = temp.path().join("a.tar");
        let b = temp.path().join("b.tar");
        write_archive(&a, &docker_archive(&["localhost/cang:latest"], b"a"));
        write_archive(&b, &docker_archive(&["localhost/cang:latest"], b"b"));

        let first = import_image(&a, None, &root).unwrap();
        assert_eq!(first.reference, "localhost/cang:latest");
        let second = import_image(&b, Some("localhost/cang:other"), &root).unwrap();
        assert_eq!(second.reference, "localhost/cang:other");

        let rows = list_image_cache(&root).unwrap();
        assert!(
            rows.iter()
                .any(|row| row.tag == "latest"
                    && row.digest.as_deref() == Some(first.digest.as_str()))
        );
        assert!(
            rows.iter()
                .any(|row| row.tag == "other"
                    && row.digest.as_deref() == Some(second.digest.as_str()))
        );

        assert!(import_image(&b, Some("bad name"), &root).is_err());
        let rows_after = list_image_cache(&root).unwrap();
        assert_eq!(rows_after.len(), rows.len());
        assert!(
            rows_after
                .iter()
                .any(|row| row.tag == "latest"
                    && row.digest.as_deref() == Some(first.digest.as_str()))
        );

        let fresh = temp.path().join("fresh");
        assert!(import_image(&a, Some("bad name"), &fresh).is_err());
        assert!(!fresh.exists());
    }

    #[test]
    fn import_rejects_truncated_and_bad_crc_gzip_and_oversized_archives() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let archive = docker_archive(&["localhost/cang:latest"], b"a");
        let gz = gzip(&archive);
        let truncated = temp.path().join("truncated.tar.gz");
        write_archive(&truncated, &gz[..gz.len() - 8]);
        assert!(import_image(&truncated, None, &root).is_err());
        assert!(list_image_cache(&root).unwrap().is_empty());

        let mut bad = gz.clone();
        let last = bad.len() - 8;
        bad[last] ^= 0x40;
        let bad_crc = temp.path().join("badcrc.tar.gz");
        write_archive(&bad_crc, &bad);
        assert!(import_image(&bad_crc, None, &root).is_err());
        assert!(list_image_cache(&root).unwrap().is_empty());

        let oversized = temp.path().join("oversized.tar");
        let file = File::create(&oversized).unwrap();
        file.set_len(MAX_IMAGE_ARCHIVE_BYTES + 1).unwrap();
        drop(file);
        let huge_root = temp.path().join("huge");
        let err = import_image(&oversized, None, &huge_root).unwrap_err();
        assert!(
            format!("{err:#}").contains("maximum supported size"),
            "{err:#}"
        );
        assert!(!huge_root.exists());
    }

    #[test]
    fn import_preserves_oci_manifest_digest_and_rejects_digest_alias_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let layer = sample_layer();
        let (archive, manifest_digest, config_digest) = oci_layout_archive(&layer);
        let path = temp.path().join("layout.tar");
        write_archive(&path, &archive);

        let report = import_image(&path, None, &root).unwrap();
        assert_eq!(report.digest, manifest_digest);
        let rows = list_image_cache(&root).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].digest.as_deref(), Some(manifest_digest.as_str()));

        let store = open_store(&root).unwrap();
        let image = store.find("localhost/cang:latest").unwrap().unwrap();
        assert_eq!(image.digest, manifest_digest);
        assert_eq!(image.config_digest, config_digest);
        assert!(store.blob_path(&manifest_digest).unwrap().is_file());

        let preview = preview_remove_image_cache_entry(&manifest_digest, &root).unwrap();
        assert!(
            preview
                .actions
                .iter()
                .any(|action| action.starts_with("would-remove-store\t"))
        );
        let preview_config = preview_remove_image_cache_entry(&config_digest, &root).unwrap();
        assert!(
            preview_config
                .actions
                .iter()
                .any(|action| action.starts_with("would-remove-store\t"))
        );

        let wrong = format!("localhost/cang@sha256:{}", "1".repeat(64));
        assert!(import_image(&path, Some(&wrong), &root).is_err());
        assert_eq!(list_image_cache(&root).unwrap().len(), 1);
    }

    #[test]
    fn list_and_dry_run_do_not_create_store_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("missing/images");
        assert!(list_image_cache(&root).unwrap().is_empty());
        assert!(!root.exists());
        assert!(preview_remove_image_cache_entry("localhost/cang:latest", &root).is_err());
        assert!(!root.exists());
    }

    #[test]
    fn internal_cache_directories_are_not_image_rows_and_cannot_be_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let snapshots = root.join(BTRFS_IMAGE_CACHE_DIR);
        for internal in INTERNAL_IMAGE_CACHE_DIRS {
            let dir = snapshots.join(internal);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("scratch-marker"), b"internal").unwrap();
        }
        assert!(list_image_cache(&root).unwrap().is_empty());
        for target in ["nix-lower", "root-images", "nix:lower"] {
            assert!(preview_remove_image_cache_entry(target, &root).is_err());
            assert!(remove_image_cache_entry(target, &root, &NoopBtrfs).is_err());
        }
        for internal in INTERNAL_IMAGE_CACHE_DIRS {
            assert!(snapshots.join(internal).join("scratch-marker").is_file());
        }
    }

    fn seed_named_cache_entry(cache_root: &Path, digest: &str, selected_image: &str) {
        let entry = BtrfsImageCacheEntry::new(cache_root, digest).unwrap();
        fs::create_dir_all(entry.rootfs_path.join("etc")).unwrap();
        fs::write(
            entry.metadata_path,
            format!("selected_image={selected_image}\nimage_digest={digest}\n"),
        )
        .unwrap();
    }

    #[test]
    fn sync_tag_refresh_handles_moved_tag_rows_and_keeps_digests_pinned() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let d1 = format!("sha256:{}", "a".repeat(63) + "0");
        let d2 = format!("sha256:{}", "a".repeat(63) + "1");
        let tag = "ghcr.io/zeroqn/cang:latest";
        seed_named_cache_entry(&root, &d1, tag);
        seed_named_cache_entry(&root, &d2, tag);

        // A moved tag left two cache rows carrying the same tag: syncing the
        // tag must still pull that tag, not refuse it as ambiguous.
        let (selection, name) = resolve_sync_selection(tag, &root).unwrap();
        assert_eq!(
            selection,
            ImageSelection::ExplicitRefresh {
                reference: tag.to_owned()
            }
        );
        assert_eq!(name.as_deref(), Some(tag));

        // Explicit digest selectors follow the exact digest and keep its row name.
        let (selection, name) = resolve_sync_selection(&d1, &root).unwrap();
        assert_eq!(
            selection,
            ImageSelection::Explicit {
                reference: d1.clone()
            }
        );
        assert_eq!(name.as_deref(), Some(tag));
        let digest_key = format!("sha256-{}", "a".repeat(63) + "0");
        let (selection, _) = resolve_sync_selection(&digest_key, &root).unwrap();
        assert_eq!(
            selection,
            ImageSelection::Explicit {
                reference: d1.clone()
            }
        );

        // An ambiguous digest prefix still fails before pulling anything.
        let err = resolve_sync_selection("sha256:aaaaaaaa", &root).unwrap_err();
        assert!(err.to_string().contains("matched multiple rows"), "{err:#}");
    }

    #[test]
    fn sync_selector_resolution_handles_fresh_tags_and_mixed_prefix_ambiguity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");

        let (selection, name) =
            resolve_sync_selection("ghcr.io/zeroqn/cang:latest", &root).unwrap();
        assert_eq!(
            selection,
            ImageSelection::ExplicitRefresh {
                reference: "ghcr.io/zeroqn/cang:latest".to_owned()
            }
        );
        assert_eq!(name.as_deref(), Some("ghcr.io/zeroqn/cang:latest"));

        let unseen_digest = format!("sha256:{}", "d".repeat(64));
        let (selection, _) = resolve_sync_selection(&unseen_digest, &root).unwrap();
        assert_eq!(
            selection,
            ImageSelection::Explicit {
                reference: unseen_digest
            }
        );

        // A prefix shared by two *different* tags stays ambiguous.
        let d1 = format!("sha256:{}", "1".repeat(64));
        let d2 = format!("sha256:{}", "2".repeat(64));
        seed_named_cache_entry(&root, &d1, "ghcr.io/one/cang:latest");
        seed_named_cache_entry(&root, &d2, "ghcr.io/two/cang:latest");
        let err = resolve_sync_selection("ghcr.io", &root).unwrap_err();
        assert!(err.to_string().contains("matched multiple rows"), "{err:#}");
    }

    #[test]
    fn selectors_refuse_ambiguous_digest_and_sync_follows_the_digest_not_a_retag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let a = temp.path().join("a.tar");
        let b = temp.path().join("b.tar");
        write_archive(&a, &docker_archive(&["localhost/cang:latest"], b"a"));
        write_archive(&b, &docker_archive(&["localhost/cang:latest"], b"b"));
        let first = import_image(&a, None, &root).unwrap();
        seed_cache_entry(&root, &first.digest, &first.digest);
        let second = import_image(&b, None, &root).unwrap();

        let rows = list_image_cache(&root).unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            resolve_sync_reference(&first.digest, &root).unwrap(),
            first.digest
        );
        assert!(resolve_sync_reference("localhost/cang:latest", &root).is_err());
        let _ = second;

        let multi = temp.path().join("multi.tar");
        write_archive(
            &multi,
            &docker_archive(&["localhost/cang:latest", "localhost/cang:other"], b"m"),
        );
        let multi_root = temp.path().join("multi-images");
        let multi_report = import_image(&multi, None, &multi_root).unwrap();
        let digest = multi_report.digest;
        assert!(matches!(
            resolve_local_selector(&multi_root, &digest).unwrap(),
            SelectorResolution::Multiple(_)
        ));
        assert!(matches!(
            resolve_local_selector(&multi_root, &digest[..digest.len().min(19)]).unwrap(),
            SelectorResolution::Multiple(_)
        ));
        assert!(inspect_remove_target(&digest, &multi_root).is_err());
        assert!(inspect_remove_target(&digest[..digest.len().min(19)], &multi_root).is_err());
    }

    #[test]
    fn remove_rechecks_digest_after_cache_delete_and_ignores_invalid_cache_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let a = temp.path().join("a.tar");
        let b = temp.path().join("b.tar");
        write_archive(&a, &docker_archive(&["localhost/cang:latest"], b"a"));
        write_archive(&b, &docker_archive(&["localhost/cang:latest"], b"b"));
        let first = import_image(&a, None, &root).unwrap();
        let second = import_image(&b, None, &root).unwrap();

        let race_root = temp.path().join("race-images");
        let race_first = import_image(&a, None, &race_root).unwrap();
        seed_cache_entry(&race_root, &race_first.digest, &race_first.digest);
        let report = remove_image_cache_entry(
            &race_first.digest,
            &race_root,
            &RetagOnDeleteBtrfs {
                cache_root: race_root.clone(),
                archive: b.clone(),
            },
        )
        .unwrap();
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.starts_with("removed-cache"))
        );
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.starts_with("skipped-store"))
        );
        let store = open_store(&race_root).unwrap();
        assert_eq!(
            store.find("localhost/cang:latest").unwrap().unwrap().digest,
            second.digest
        );

        let invalid_root = temp.path().join("invalid-images");
        let invalid_first = import_image(&a, None, &invalid_root).unwrap();
        let bogus = format!("sha256:{}", "b".repeat(64));
        seed_cache_entry(&invalid_root, &invalid_first.digest, &bogus);
        assert!(remove_image_cache_entry(&bogus, &invalid_root, &NoopBtrfs).is_err());
        let store = open_store(&invalid_root).unwrap();
        assert_eq!(
            store.find("localhost/cang:latest").unwrap().unwrap().digest,
            invalid_first.digest
        );
        assert!(
            BtrfsImageCacheEntry::new(&invalid_root, &invalid_first.digest)
                .unwrap()
                .rootfs_path
                .is_dir()
        );
        let report =
            remove_image_cache_entry(&invalid_first.digest, &invalid_root, &NoopBtrfs).unwrap();
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.starts_with("removed-cache"))
        );
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.starts_with("skipped-store"))
        );
        let store = open_store(&invalid_root).unwrap();
        assert_eq!(
            store.find("localhost/cang:latest").unwrap().unwrap().digest,
            invalid_first.digest
        );
        let _ = (first, second);
    }

    #[test]
    fn removing_one_tag_keeps_shared_blobs_for_the_other_tag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("images");
        let archive = temp.path().join("multi.tar");
        write_archive(
            &archive,
            &docker_archive(&["localhost/cang:latest", "localhost/cang:other"], b"m"),
        );
        import_image(&archive, None, &root).unwrap();
        let store = open_store(&root).unwrap();
        let image = store.find("localhost/cang:latest").unwrap().unwrap();
        let layer_digest = image.layers[0].digest.clone();
        let report = remove_image_cache_entry("localhost/cang:latest", &root, &NoopBtrfs).unwrap();
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.starts_with("removed-store"))
        );
        let store = open_store(&root).unwrap();
        assert!(store.find("localhost/cang:other").unwrap().is_some());
        assert!(store.blob_path(&layer_digest).unwrap().is_file());
    }
}
