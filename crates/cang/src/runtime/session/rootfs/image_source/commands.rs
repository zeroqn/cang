use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process;

use crate::runtime::launch::plan::ImageSelection;
use crate::runtime::session::rootfs::task::BtrfsRootfsCommands;

use super::{
    BTRFS_IMAGE_CACHE_DIR, BtrfsImageCacheEntry, CACHE_METADATA_FILE, CACHE_ROOTFS_DIR,
    ImageSourceCacheStatus, ImageSourceRootfs, digest_from_digest_key_path_component,
    materialize_btrfs_source_rootfs, open_store, parse_cache_metadata, remove_cache_entry_tree,
    reset_cache_entry, safe_digest_key,
};

const STAGING_DIR: &str = ".staging";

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
    let metadata = fs::metadata(archive)
        .with_context(|| format!("failed to read image archive '{}'", archive.display()))?;
    if metadata.is_file() && metadata.len() == 0 {
        bail!("image archive '{}' is empty", archive.display());
    }
    let store = open_store(image_cache_root)?;
    let loaded = if metadata.is_dir() {
        import_directory(&store, archive, image_cache_root)?
    } else if metadata.is_file() {
        load_archive_file(&store, archive)
            .with_context(|| format!("failed to import image archive '{}'", archive.display()))?
    } else {
        bail!(
            "image archive '{}' is neither a file nor an OCI layout directory",
            archive.display()
        );
    };
    if loaded.is_empty() {
        bail!("image archive '{}' contained no images", archive.display());
    }
    if let Some(requested) = name {
        let parsed = kiri_image::Reference::parse(requested)
            .map_err(|err| anyhow!("invalid image reference '{requested}': {err}"))?;
        if loaded.len() > 1 {
            bail!(
                "image archive '{}' contains {} images; --name can name only one",
                archive.display(),
                loaded.len()
            );
        }
        let target = parsed.short();
        let tagged = loaded[0].tagged(target.clone());
        let old_name = loaded[0].name.clone();
        store.put_image(tagged.clone()).with_context(|| {
            format!("failed to record imported image '{target}' in cang's image store")
        })?;
        if old_name != target {
            let _ = store.remove_image(&old_name);
        }
        return Ok(ImageImportReport {
            reference: target,
            digest: tagged.digest,
            images: 1,
        });
    }
    let first = &loaded[0];
    Ok(ImageImportReport {
        reference: first.name.clone(),
        digest: first.digest.clone(),
        images: loaded.len(),
    })
}

fn load_archive_file(store: &kiri_image::Store, path: &Path) -> Result<Vec<kiri_image::Image>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let head = reader.fill_buf().context("failed to read archive header")?;
    let is_gzip = head.starts_with(&[0x1f, 0x8b]);
    let is_zstd = head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        || matches!(head.first(), Some(0x50..=0x5f)) && head.get(1..3) == Some(&[0x2a, 0x4d]);
    let result = if is_gzip {
        let decoder = flate2::read::MultiGzDecoder::new(reader);
        kiri_image::archive::load(store, decoder)
    } else if is_zstd {
        let decoder = kiri_zstd::Frames::new(reader);
        kiri_image::archive::load(store, decoder)
    } else {
        kiri_image::archive::load(store, reader)
    };
    result.map_err(anyhow::Error::from)
}

fn import_directory(
    store: &kiri_image::Store,
    dir: &Path,
    image_cache_root: &Path,
) -> Result<Vec<kiri_image::Image>> {
    let staging = ImageCacheStagingDir::create(image_cache_root)?;
    let tar_path = staging.path().join("oci-layout.tar");
    let file = File::create(&tar_path)
        .with_context(|| format!("failed to create '{}'", tar_path.display()))?;
    let mut builder = tar::Builder::new(file);
    append_directory(&mut builder, dir, Path::new(""))?;
    builder.finish()?;
    drop(builder);
    let loaded = load_archive_file(store, &tar_path);
    let cleanup = fs::remove_file(&tar_path)
        .and_then(|_| fs::remove_dir_all(staging.path()))
        .map_err(anyhow::Error::from);
    match (loaded, cleanup) {
        (Ok(images), Ok(())) => Ok(images),
        (Ok(_), Err(err)) => Err(err).context("failed to clean OCI layout import staging"),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(cleanup_err)) => Err(cleanup_err.context(format!(
            "failed to clean OCI layout import staging after error: {err:#}"
        ))),
    }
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
    let reference = resolve_sync_reference(reference, image_cache_root)?;

    let staging = ImageCacheStagingDir::create(image_cache_root)?;
    let staging_rootfs = staging.path().join(CACHE_ROOTFS_DIR);
    let materialized = materialize_btrfs_source_rootfs(
        &ImageSelection::Explicit {
            reference: reference.to_owned(),
        },
        &staging_rootfs,
        image_cache_root,
        btrfs,
    );
    let cleanup = staging.cleanup(btrfs);

    let rootfs = match (materialized, cleanup) {
        (Ok(rootfs), Ok(())) => rootfs,
        (Ok(_), Err(cleanup_err)) => return Err(cleanup_err),
        (Err(err), Ok(())) => return Err(err),
        (Err(err), Err(cleanup_err)) => {
            return Err(cleanup_err.context(format!(
                "failed to clean cang image cache staging after sync error: {err:#}"
            )));
        }
    };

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
            entries.push(read_list_entry(digest_key, dir_entry.path()));
        }
    }
    let store = open_store(image_cache_root)?;
    let store_images = store
        .images()
        .context("failed to read cang's shared image store index")?;
    for image in store_images {
        let already_cached = entries.iter().any(|entry| {
            entry.digest.as_deref() == Some(image.digest.as_str())
                || entry.selected_reference.as_deref() == Some(image.name.as_str())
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

fn resolve_sync_reference(reference: &str, image_cache_root: &Path) -> Result<String> {
    match resolve_local_selector(image_cache_root, reference)? {
        SelectorResolution::One(row) => row.sync_reference().ok_or_else(|| {
            anyhow!("image selector '{reference}' matched a row without a usable image reference")
        }),
        SelectorResolution::Multiple(rows) => bail!(
            "image selector '{reference}' matched multiple rows; refusing to sync; candidates: {}",
            format_selector_candidates(&rows)
        ),
        SelectorResolution::None => Ok(reference.to_owned()),
    }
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
    if target.starts_with("sha256:") {
        let store = open_store(image_cache_root)?;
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
    let store = open_store(image_cache_root)?;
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
    parse_cache_metadata(&metadata, &entry.rootfs_path).ok()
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
            let store = open_store(image_cache_root)?;
            let removed = store.remove_image(&name)?;
            if removed.is_some() {
                actions.push(format!("removed-store\t{name}\t{digest}"));
            } else {
                actions.push(format!(
                    "skipped-store\tstore image '{name}' disappeared before removal"
                ));
            }
        }
        StoreGuard::Skip { reason } => {
            actions.push(format!("skipped-store\t{reason}"));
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
        fs::create_dir_all(&path).with_context(|| {
            format!(
                "failed to create cang image cache staging directory '{}'",
                path.display()
            )
        })?;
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
}
