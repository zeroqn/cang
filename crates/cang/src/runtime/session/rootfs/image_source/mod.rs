use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use kiri_image::store::{Image as KiriImage, RunConfig};
use kiri_image::{Client as KiriClient, Platform, Reference, Store as KiriStore};
use kiri_proto::LayerFormat;

use crate::runtime::launch::plan::ImageSelection;
use crate::runtime::maintenance::namespace;
use crate::runtime::session::profile::{
    DisabledRootfsMaterializationRecorder, RootfsMaterializationRecorder,
};
use crate::runtime::session::rootfs::task::{
    BtrfsRootfsCommands, create_traversable_dir_all, ensure_traversable_dir,
    snapshot_mounted_rootfs,
};
use crate::{DEFAULT_FALLBACK_IMAGE, DEFAULT_IMAGE};
use progress::{SyncProgress, SyncProgressFn, SyncProgressReporter};

mod commands;
mod container_registry;
mod extract;
mod progress;
pub(crate) use commands::{ImageCacheCommand, run_image_cache_command};

pub(crate) const BTRFS_IMAGE_CACHE_DIR: &str = "btrfs-snapshots";
pub(crate) const INTERNAL_IMAGE_CACHE_DIRS: [&str; 2] = ["nix-lower", "root-images"];
pub(crate) const OCI_STORE_DIR: &str = "oci";
pub(crate) const CACHE_ROOTFS_DIR: &str = "rootfs";
pub(crate) const CACHE_METADATA_FILE: &str = "metadata";
const GUEST_INIT_BASENAME: &str = "cang-guest-init";
const INTERNAL_IMAGE_EXTRACT_COMMAND: &str = "image-extract";
const INTERNAL_IMAGE_REMOVE_TREE_COMMAND: &str = "image-remove-tree";
const KIRI_IMAGE_COMMIT: &str = "3d37e029730b0d939c4f1ccd3620c447530bab40";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImagePullPolicy {
    Never,
    Missing,
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageSourceAttempt {
    pub(crate) reference: String,
    pub(crate) pull_policy: ImagePullPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedImage {
    pub(crate) reference: String,
    pub(crate) digest: Option<String>,
    pub(crate) kiri_image: Option<KiriImage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageSourceRootfs {
    pub(crate) selected_reference: String,
    pub(crate) image_digest: Option<String>,
    pub(crate) rootfs_path: PathBuf,
    pub(crate) process_config: OciProcessConfig,
    pub(crate) cache_profile: ImageSourceCacheProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageSourceCacheProfile {
    pub(crate) status: ImageSourceCacheStatus,
    pub(crate) digest_key: Option<String>,
    pub(crate) cache_path: Option<PathBuf>,
    pub(crate) uncached_reason: Option<String>,
}

impl ImageSourceCacheProfile {
    fn hit(entry: &BtrfsImageCacheEntry) -> Self {
        Self {
            status: ImageSourceCacheStatus::Hit,
            digest_key: Some(entry.digest_key.clone()),
            cache_path: Some(entry.entry_dir.clone()),
            uncached_reason: None,
        }
    }

    fn populated(entry: &BtrfsImageCacheEntry, rebuilt: bool) -> Self {
        Self {
            status: if rebuilt {
                ImageSourceCacheStatus::MissRebuilt
            } else {
                ImageSourceCacheStatus::MissPopulated
            },
            digest_key: Some(entry.digest_key.clone()),
            cache_path: Some(entry.entry_dir.clone()),
            uncached_reason: None,
        }
    }

    pub(crate) fn direct_uncached(reason: &'static str) -> Self {
        Self {
            status: ImageSourceCacheStatus::DirectUncached,
            digest_key: None,
            cache_path: None,
            uncached_reason: Some(reason.to_owned()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageSourceCacheStatus {
    Hit,
    MissPopulated,
    MissRebuilt,
    DirectUncached,
}

impl ImageSourceCacheStatus {
    pub(crate) fn as_profile_value(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::MissPopulated => "miss-populated",
            Self::MissRebuilt => "miss-rebuilt",
            Self::DirectUncached => "direct-uncached",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OciProcessConfig {
    pub(crate) env: Vec<String>,
    pub(crate) cmd: Vec<String>,
    pub(crate) entrypoint: Vec<String>,
    pub(crate) working_dir: Option<String>,
}

/// The host-independent seam over cang's image source and layer extractor.
pub(crate) trait ImageSourceClient {
    fn version(&self) -> Result<String>;
    fn resolve(&self, selection: &ImageSelection, image_cache_root: &Path)
    -> Result<ResolvedImage>;
    fn resolve_with_progress(
        &self,
        selection: &ImageSelection,
        image_cache_root: &Path,
        progress: Option<&SyncProgressFn<'_>>,
    ) -> Result<ResolvedImage> {
        let _ = progress;
        self.resolve(selection, image_cache_root)
    }
    fn extract_layers(
        &self,
        image: &ResolvedImage,
        image_cache_root: &Path,
        destination: &Path,
    ) -> Result<OciProcessConfig>;
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostImageSource;

impl ImageSourceClient for HostImageSource {
    fn version(&self) -> Result<String> {
        Ok(format!("kiri-image {KIRI_IMAGE_COMMIT}"))
    }

    fn resolve(
        &self,
        selection: &ImageSelection,
        image_cache_root: &Path,
    ) -> Result<ResolvedImage> {
        resolve_host_image(selection, image_cache_root, None)
    }

    fn resolve_with_progress(
        &self,
        selection: &ImageSelection,
        image_cache_root: &Path,
        progress: Option<&SyncProgressFn<'_>>,
    ) -> Result<ResolvedImage> {
        resolve_host_image(selection, image_cache_root, progress)
    }

    fn extract_layers(
        &self,
        image: &ResolvedImage,
        image_cache_root: &Path,
        destination: &Path,
    ) -> Result<OciProcessConfig> {
        extract_host_layers(image, image_cache_root, destination)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BtrfsImageCacheEntry {
    pub(crate) digest: String,
    pub(crate) digest_key: String,
    pub(crate) entry_dir: PathBuf,
    pub(crate) rootfs_path: PathBuf,
    pub(crate) metadata_path: PathBuf,
}

impl BtrfsImageCacheEntry {
    pub(crate) fn new(cache_root: &Path, digest: &str) -> Result<Self> {
        let digest_key = safe_digest_key(digest)?;
        let entry_dir = cache_root.join(BTRFS_IMAGE_CACHE_DIR).join(&digest_key);
        Ok(Self {
            digest: digest.to_owned(),
            digest_key,
            entry_dir: entry_dir.clone(),
            rootfs_path: entry_dir.join(CACHE_ROOTFS_DIR),
            metadata_path: entry_dir.join(CACHE_METADATA_FILE),
        })
    }

    pub(crate) fn from_entry_dir(
        cache_root: &Path,
        entry_dir: &Path,
        digest_key: &str,
    ) -> Result<Self> {
        validate_digest_key_target(digest_key)?;
        let digest = digest_from_digest_key_path_component(digest_key).ok_or_else(|| {
            anyhow!("cang image cache digest key '{digest_key}' is not a valid digest key")
        })?;
        let entry_dir = if entry_dir.is_absolute() {
            entry_dir.to_path_buf()
        } else {
            cache_root.join(entry_dir)
        };
        Ok(Self {
            digest,
            digest_key: digest_key.to_owned(),
            rootfs_path: entry_dir.join(CACHE_ROOTFS_DIR),
            metadata_path: entry_dir.join(CACHE_METADATA_FILE),
            entry_dir,
        })
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.rootfs_path.is_dir() && self.metadata_path.is_file()
    }
}

pub(crate) fn store_root(image_cache_root: &Path) -> PathBuf {
    image_cache_root.join(OCI_STORE_DIR)
}

pub(crate) fn open_store(image_cache_root: &Path) -> Result<KiriStore> {
    let root = store_root(image_cache_root);
    KiriStore::open(root.clone()).with_context(|| {
        format!(
            "failed to open cang's shared image store '{}'",
            root.display()
        )
    })
}

/// Opens the shared image store for a read-only command without creating it:
/// `None` when no store index exists yet (a fresh or read-only state dir).
pub(crate) fn open_existing_store(image_cache_root: &Path) -> Result<Option<KiriStore>> {
    let root = store_root(image_cache_root);
    if !root.is_dir() || (!root.join("images.db").is_file() && !root.join("images.json").is_file())
    {
        return Ok(None);
    }
    KiriStore::open(root.clone()).map(Some).with_context(|| {
        format!(
            "failed to open cang's shared image store '{}'",
            root.display()
        )
    })
}

pub(crate) fn materialize_btrfs_source_rootfs(
    selection: &ImageSelection,
    destination: &Path,
    image_cache_root: &Path,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<ImageSourceRootfs> {
    let mut profile = DisabledRootfsMaterializationRecorder;
    let reporter = SyncProgressReporter::new();
    let progress = |event: SyncProgress| reporter.report(event);
    materialize_btrfs_source_rootfs_profiled(
        selection,
        destination,
        image_cache_root,
        &HostImageSource,
        btrfs,
        &mut profile,
        Some(&progress),
    )
}

pub(in crate::runtime::session) fn materialize_btrfs_source_rootfs_profiled(
    selection: &ImageSelection,
    destination: &Path,
    image_cache_root: &Path,
    source: &impl ImageSourceClient,
    btrfs: &impl BtrfsRootfsCommands,
    profile: &mut impl RootfsMaterializationRecorder,
    progress: Option<&SyncProgressFn<'_>>,
) -> Result<ImageSourceRootfs> {
    profile
        .measure_result("task_rootfs_materialization:image_source_version", || {
            source.version()
        })
        .context("failed to verify cang's image source")?;

    let resolved = profile.measure_result("task_rootfs_materialization:image_resolve", || {
        source.resolve_with_progress(selection, image_cache_root, progress)
    })?;
    let mut invalid_cached_entry = false;

    if let Some(digest) = resolved.digest.as_deref() {
        let (entry, cached_entry) =
            profile.measure_result("task_rootfs_materialization:cache_entry_read", || {
                let entry = BtrfsImageCacheEntry::new(image_cache_root, digest)?;
                let cached_entry = read_valid_cache_entry(&entry);
                Ok((entry, cached_entry))
            })?;
        match cached_entry {
            Ok(Some(cached)) => {
                emit_sync_stage(progress, "snapshotting cached rootfs");
                profile
                    .measure_result("task_rootfs_materialization:cache_snapshot", || {
                        snapshot_mounted_rootfs(&entry.rootfs_path, destination, btrfs)
                    })
                    .with_context(|| {
                        format!(
                            "failed to btrfs-snapshot cached image rootfs '{}' to task rootfs '{}'",
                            entry.rootfs_path.display(),
                            destination.display()
                        )
                    })?;
                return Ok(ImageSourceRootfs {
                    selected_reference: resolved.reference,
                    image_digest: Some(entry.digest.clone()),
                    rootfs_path: destination.to_path_buf(),
                    process_config: cached.process_config,
                    cache_profile: ImageSourceCacheProfile::hit(&entry),
                });
            }
            Ok(None) => invalid_cached_entry = entry.entry_dir.exists(),
            Err(err) => {
                invalid_cached_entry = true;
                tracing::debug!(
                    digest,
                    cache_entry = %entry.entry_dir.display(),
                    error = %format!("{err:#}"),
                    "ignoring invalid cang btrfs image-source cache entry"
                );
            }
        }
    }

    emit_sync_stage(progress, "extracting image layers into staging rootfs");
    let materialized =
        profile.measure_result("task_rootfs_materialization:image_materializer", || {
            materialize_task_rootfs_from_source(
                &resolved,
                destination,
                image_cache_root,
                source,
                btrfs,
            )
        })?;
    let Some(digest) = materialized.image_digest.as_deref() else {
        return Ok(ImageSourceRootfs {
            cache_profile: ImageSourceCacheProfile::direct_uncached("unknown-digest"),
            ..materialized
        });
    };

    emit_sync_stage(progress, "updating btrfs image cache");
    let (entry, rebuilt) =
        profile.measure_result("task_rootfs_materialization:cache_population", || {
            let entry = BtrfsImageCacheEntry::new(image_cache_root, digest)?;
            let rebuilt = invalid_cached_entry || entry.entry_dir.exists();
            populate_cache_entry(&entry, &materialized, btrfs).with_context(|| {
                format!(
                    "failed to populate cang btrfs image-source cache entry '{}' from task rootfs '{}'",
                    entry.entry_dir.display(),
                    materialized.rootfs_path.display()
                )
            })?;
            Ok((entry, rebuilt))
        })?;

    Ok(ImageSourceRootfs {
        cache_profile: ImageSourceCacheProfile::populated(&entry, rebuilt),
        ..materialized
    })
}

fn emit_sync_stage(progress: Option<&SyncProgressFn<'_>>, message: &str) {
    if let Some(report) = progress {
        report(SyncProgress::Stage(message.to_owned()));
    }
}

fn materialize_task_rootfs_from_source(
    resolved: &ResolvedImage,
    destination: &Path,
    image_cache_root: &Path,
    source: &impl ImageSourceClient,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<ImageSourceRootfs> {
    if resolved.kiri_image.is_none() {
        bail!(
            "image '{}' has an image-cache entry but no shared-store image record; re-import or pull the image before syncing it",
            resolved.reference
        );
    }
    if let Some(parent) = destination.parent() {
        create_traversable_dir_all(parent)?;
    }
    btrfs.create_btrfs_subvolume(destination).with_context(|| {
        format!(
            "failed to create btrfs rootfs subvolume '{}' for image '{}'",
            destination.display(),
            resolved.reference
        )
    })?;
    let process_config = source
        .extract_layers(resolved, image_cache_root, destination)
        .with_context(|| {
            format!(
                "failed to materialize image '{}' rootfs into '{}'",
                resolved.reference,
                destination.display()
            )
        })?;
    ensure_traversable_dir(destination)?;
    find_cang_guest_init(destination).with_context(|| {
        format!(
            "image '{}' rootfs '{}' is not cang-compatible",
            resolved.reference,
            destination.display()
        )
    })?;
    Ok(ImageSourceRootfs {
        selected_reference: resolved.reference.clone(),
        image_digest: resolved.digest.clone(),
        rootfs_path: destination.to_path_buf(),
        process_config,
        cache_profile: ImageSourceCacheProfile::direct_uncached("pending-cache-decision"),
    })
}

fn resolve_host_image(
    selection: &ImageSelection,
    image_cache_root: &Path,
    progress: Option<&SyncProgressFn<'_>>,
) -> Result<ResolvedImage> {
    let store = open_store(image_cache_root)?;
    let attempts = selection_attempts(selection);
    let mut last_error = None;
    for (index, attempt) in attempts.iter().enumerate() {
        match resolve_attempt(attempt, image_cache_root, &store, progress) {
            Ok(resolved) => return Ok(resolved),
            Err(err) => {
                let is_last = index + 1 == attempts.len();
                if is_last {
                    return Err(err);
                }
                if attempt.pull_policy == ImagePullPolicy::Always {
                    eprintln!(
                        "cang: warning: failed to pull image '{}' for refresh: {err:#}; falling back to a cached copy",
                        attempt.reference
                    );
                }
                tracing::debug!(
                    image = attempt.reference,
                    error = %format!("{err:#}"),
                    "image selection attempt failed; trying fallback"
                );
                last_error = Some(err);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("no image source selection attempt was made")))
}

fn selection_attempts(selection: &ImageSelection) -> Vec<ImageSourceAttempt> {
    match selection {
        ImageSelection::CanonicalWithRefresh => vec![ImageSourceAttempt {
            reference: DEFAULT_FALLBACK_IMAGE.to_owned(),
            pull_policy: ImagePullPolicy::Always,
        }],
        ImageSelection::Explicit { reference } => vec![ImageSourceAttempt {
            reference: reference.clone(),
            pull_policy: ImagePullPolicy::Missing,
        }],
        ImageSelection::ExplicitRefresh { reference } => vec![
            ImageSourceAttempt {
                reference: reference.clone(),
                pull_policy: ImagePullPolicy::Always,
            },
            ImageSourceAttempt {
                reference: reference.clone(),
                pull_policy: ImagePullPolicy::Missing,
            },
        ],
        ImageSelection::PreferLocalhostThenCanonical => vec![
            ImageSourceAttempt {
                reference: DEFAULT_IMAGE.to_owned(),
                pull_policy: ImagePullPolicy::Never,
            },
            ImageSourceAttempt {
                reference: DEFAULT_FALLBACK_IMAGE.to_owned(),
                pull_policy: ImagePullPolicy::Missing,
            },
        ],
    }
}

fn resolve_attempt(
    attempt: &ImageSourceAttempt,
    image_cache_root: &Path,
    store: &KiriStore,
    progress: Option<&SyncProgressFn<'_>>,
) -> Result<ResolvedImage> {
    if attempt.pull_policy == ImagePullPolicy::Always {
        let image = pull_reference(store, &attempt.reference, progress)?;
        return Ok(resolved_from_image(&attempt.reference, image));
    }
    if let Some(image) = store.find(&attempt.reference)? {
        return Ok(resolved_from_image(&attempt.reference, image));
    }
    if let Some((reference, digest)) = find_cache_reference(image_cache_root, &attempt.reference)? {
        return Ok(ResolvedImage {
            reference,
            digest: Some(digest),
            kiri_image: None,
        });
    }
    if let Some(digest) = digest_from_reference(&attempt.reference)
        && let Some(entry_digest) = cache_digest_if_complete(image_cache_root, digest)?
    {
        return Ok(ResolvedImage {
            reference: attempt.reference.clone(),
            digest: Some(entry_digest),
            kiri_image: None,
        });
    }
    match attempt.pull_policy {
        ImagePullPolicy::Never => bail!(
            "image '{}' is not present in cang's shared image store or rootfs cache and pull policy is never",
            attempt.reference
        ),
        ImagePullPolicy::Missing | ImagePullPolicy::Always => {
            let image = pull_reference(store, &attempt.reference, progress)?;
            Ok(resolved_from_image(&attempt.reference, image))
        }
    }
}

fn resolved_from_image(reference: &str, image: KiriImage) -> ResolvedImage {
    ResolvedImage {
        reference: reference.to_owned(),
        digest: Some(image.digest.clone()),
        kiri_image: Some(image),
    }
}

fn pull_reference(
    store: &KiriStore,
    reference: &str,
    progress: Option<&SyncProgressFn<'_>>,
) -> Result<KiriImage> {
    emit_sync_stage(progress, &format!("pulling {reference} from registry"));
    let pull_progress = |event: kiri_image::Progress| {
        if let Some(report) = progress {
            report(SyncProgress::Pull(event));
        }
    };
    let parsed = Reference::parse(reference)
        .map_err(|err| anyhow!("invalid image reference '{reference}': {err}"))?;
    let settings = container_registry::load_settings();
    for warning in &settings.warnings {
        eprintln!("cang: warning: {warning}");
    }
    let platform = Platform::host_linux();
    if let Some(blocked) = settings.blocked_registry_for(&parsed.registry) {
        bail!(
            "registry '{}' is blocked by containers registries.conf (entry '{}')",
            parsed.registry,
            blocked
        );
    }
    let credentials = settings.credentials_for(&parsed.registry);
    let mut mirror_error = None;
    for mirror in settings.mirrors_for(&parsed.registry) {
        let target = parsed.via(&mirror.host, mirror.prefix.as_deref());
        let mirror_credentials = settings
            .credentials_for(&target.registry)
            .or_else(|| credentials.clone());
        let client = KiriClient::new()
            .with_config(settings.config.clone())
            .with_credentials(mirror_credentials);
        match client.fetch_with(
            store,
            &target,
            &platform,
            &pull_progress,
            &kiri_image::Cancel::new(),
        ) {
            Ok(mut image) => {
                image.name = parsed.short();
                image.mirror = Some(mirror.host.clone());
                store.put_image(image.clone()).map_err(|err| {
                    anyhow!(
                        "failed to record image '{reference}' pulled from mirror '{}': {err}",
                        mirror.host
                    )
                })?;
                return Ok(image);
            }
            Err(err) => mirror_error = Some(err),
        }
    }
    let client = KiriClient::new()
        .with_config(settings.config)
        .with_credentials(credentials);
    client
        .pull(store, &parsed, &platform, &pull_progress)
        .map_err(|err| match mirror_error {
            Some(mirror_err) => anyhow!(
                "failed to pull image '{reference}': {err} (configured mirrors also failed: {mirror_err})"
            ),
            None => anyhow!("failed to pull image '{reference}': {err}"),
        })
}

fn digest_from_reference(reference: &str) -> Option<&str> {
    reference
        .split_once('@')
        .map(|(_, digest)| digest)
        .filter(|digest| digest_is_known(digest))
        .or_else(|| {
            reference
                .strip_prefix("sha256:")
                .filter(|hex| !hex.is_empty())
                .map(|_| reference)
        })
}

fn find_cache_reference(
    image_cache_root: &Path,
    reference: &str,
) -> Result<Option<(String, String)>> {
    let cache_dir = image_cache_root.join(BTRFS_IMAGE_CACHE_DIR);
    if !cache_dir.is_dir() {
        return Ok(None);
    }
    for dir_entry in fs::read_dir(&cache_dir)? {
        let dir_entry = dir_entry?;
        if !dir_entry.file_type()?.is_dir() {
            continue;
        }
        let digest_key = dir_entry.file_name().to_string_lossy().to_string();
        if INTERNAL_IMAGE_CACHE_DIRS.contains(&digest_key.as_str()) {
            continue;
        }
        let entry_dir = dir_entry.path();
        if !entry_dir.join(CACHE_ROOTFS_DIR).is_dir()
            || !entry_dir.join(CACHE_METADATA_FILE).is_file()
        {
            continue;
        }
        let metadata = match fs::read_to_string(entry_dir.join(CACHE_METADATA_FILE)) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let cached = match parse_cache_metadata(&metadata, &entry_dir.join(CACHE_ROOTFS_DIR)) {
            Ok(cached) => cached,
            Err(_) => continue,
        };
        if cached.selected_reference != reference {
            continue;
        }
        let digest = cached
            .image_digest
            .or_else(|| digest_from_digest_key_path_component(&digest_key));
        if let Some(digest) = digest {
            return Ok(Some((cached.selected_reference, digest)));
        }
    }
    Ok(None)
}

fn cache_digest_if_complete(image_cache_root: &Path, digest: &str) -> Result<Option<String>> {
    let entry = BtrfsImageCacheEntry::new(image_cache_root, digest)?;
    if entry.is_complete() {
        return Ok(Some(entry.digest));
    }
    Ok(None)
}

fn extract_host_layers(
    resolved: &ResolvedImage,
    image_cache_root: &Path,
    destination: &Path,
) -> Result<OciProcessConfig> {
    let image = resolved.kiri_image.as_ref().ok_or_else(|| {
        anyhow!(
            "image '{}' has no shared-store image record to extract",
            resolved.reference
        )
    })?;
    let store = open_store(image_cache_root)?;
    let mut manifest = String::new();
    for layer in &image.layers {
        let blob = store
            .verified_blob_path(&layer.digest)
            .with_context(|| format!("image layer blob '{}' is not usable", layer.digest))?;
        let blob_str = blob
            .to_str()
            .ok_or_else(|| anyhow!("layer blob path '{}' is not UTF-8", blob.display()))?;
        manifest.push_str(blob_str);
        manifest.push('\n');
    }
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let manifest_path = parent.join(format!(
        ".cang-extract-{}-{}.txt",
        std::process::id(),
        monotonic_nanos()
    ));
    fs::write(&manifest_path, manifest).with_context(|| {
        format!(
            "failed to write image extraction manifest '{}'",
            manifest_path.display()
        )
    })?;
    let extraction = (|| -> Result<()> {
        let exe = std::env::current_exe()
            .context("failed to resolve the cang executable for image extraction")?;
        let mut command = Command::new(exe);
        command
            .arg("internal")
            .arg(INTERNAL_IMAGE_EXTRACT_COMMAND)
            .arg(&manifest_path)
            .arg(destination);
        namespace::wrap(&mut command)?;
        let output = command.output().with_context(|| {
            format!(
                "failed to run cang's layer extractor for '{}'",
                resolved.reference
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "cang's layer extractor failed for '{}' ({}): {}",
                resolved.reference,
                output.status,
                stderr.trim()
            );
        }
        Ok(())
    })();
    let _ = fs::remove_file(&manifest_path);
    extraction?;
    Ok(process_config_from_kiri(&image.config))
}

fn process_config_from_kiri(config: &RunConfig) -> OciProcessConfig {
    OciProcessConfig {
        env: config.env.clone(),
        cmd: config.cmd.clone(),
        entrypoint: config.entrypoint.clone(),
        working_dir: (!config.working_dir.is_empty()).then(|| config.working_dir.clone()),
    }
}

fn read_valid_cache_entry(entry: &BtrfsImageCacheEntry) -> Result<Option<ImageSourceRootfs>> {
    if !entry.is_complete() {
        return Ok(None);
    }
    let metadata = fs::read_to_string(&entry.metadata_path).with_context(|| {
        format!(
            "failed to read cang btrfs image-source cache metadata '{}'",
            entry.metadata_path.display()
        )
    })?;
    let cached = parse_cache_metadata(&metadata, &entry.rootfs_path)?;
    if cached.image_digest.as_deref() != Some(entry.digest.as_str()) {
        bail!(
            "cache metadata digest mismatch: expected '{}', got '{:?}'",
            entry.digest,
            cached.image_digest
        );
    }
    find_cang_guest_init(&entry.rootfs_path).with_context(|| {
        format!(
            "cached image rootfs '{}' is not cang-compatible",
            entry.rootfs_path.display()
        )
    })?;
    Ok(Some(cached))
}

pub(crate) fn parse_cache_metadata(
    metadata: &str,
    rootfs_path: &Path,
) -> Result<ImageSourceRootfs> {
    let rootfs_path = rootfs_path
        .to_str()
        .ok_or_else(|| anyhow!("cang image-source cache rootfs path is not valid UTF-8"))?;
    parse_materializer_output(&format!("{metadata}rootfs_path={rootfs_path}\n"))
}

fn populate_cache_entry(
    entry: &BtrfsImageCacheEntry,
    source: &ImageSourceRootfs,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<()> {
    reset_cache_entry(entry, btrfs)?;
    create_traversable_dir_all(&entry.entry_dir).with_context(|| {
        format!(
            "failed to create cang btrfs image-source cache entry '{}'",
            entry.entry_dir.display()
        )
    })?;

    let result = (|| {
        snapshot_mounted_rootfs(&source.rootfs_path, &entry.rootfs_path, btrfs)?;
        ensure_traversable_dir(&entry.entry_dir)?;
        ensure_traversable_dir(&entry.rootfs_path)?;
        fs::write(&entry.metadata_path, format_cache_metadata(source)).with_context(|| {
            format!(
                "failed to write cang btrfs image-source cache metadata '{}'",
                entry.metadata_path.display()
            )
        })
    })();

    if let Err(err) = result {
        reset_cache_entry(entry, btrfs).with_context(|| {
            format!(
                "failed to clean incomplete cang btrfs image-source cache entry '{}' after error: {err:#}",
                entry.entry_dir.display()
            )
        })?;
        return Err(err);
    }
    Ok(())
}

pub(crate) fn reset_cache_entry(
    entry: &BtrfsImageCacheEntry,
    btrfs: &impl BtrfsRootfsCommands,
) -> Result<()> {
    if entry.rootfs_path.exists()
        && let Err(err) = btrfs.delete_btrfs_subvolume(&entry.rootfs_path)
    {
        tracing::debug!(
            path = %entry.rootfs_path.display(),
            error = %format!("{err:#}"),
            "btrfs subvolume delete did not succeed on cache entry; falling back to tree removal"
        );
    }
    if entry.entry_dir.exists() {
        remove_cache_entry_tree(&entry.entry_dir).with_context(|| {
            format!(
                "failed to remove stale cang btrfs image-source cache entry '{}'",
                entry.entry_dir.display()
            )
        })?;
    }
    Ok(())
}

pub(crate) fn remove_cache_entry_tree(path: &Path) -> Result<()> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    match remove_tree_direct(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            tracing::debug!(
                path = %path.display(),
                error = %format!("{err:#}"),
                "direct cache tree removal failed; retrying inside cang's keep-id namespace"
            );
            let exe = std::env::current_exe()
                .context("failed to resolve the cang executable for cache tree removal")?;
            let mut command = Command::new(exe);
            command
                .arg("internal")
                .arg(INTERNAL_IMAGE_REMOVE_TREE_COMMAND)
                .arg(path);
            namespace::wrap(&mut command)?;
            let output = command.output().with_context(|| {
                format!(
                    "failed to remove cache tree '{}' inside cang's keep-id namespace",
                    path.display()
                )
            })?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "failed to remove cache tree '{}' inside cang's keep-id namespace: {}",
                    path.display(),
                    stderr.trim()
                );
            }
            Ok(())
        }
    }
}

fn remove_tree_direct(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat '{}'", path.display()))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        make_directories_owner_writable(path)?;
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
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
                "failed to make cang cache directory writable '{}'",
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

pub(crate) fn format_cache_metadata(rootfs: &ImageSourceRootfs) -> String {
    let mut output = String::new();
    output.push_str(&format!("selected_image={}\n", rootfs.selected_reference));
    if let Some(digest) = &rootfs.image_digest {
        output.push_str(&format!("image_digest={digest}\n"));
    }
    output.push_str(&format_oci_process_config(&rootfs.process_config));
    output
}

pub(crate) fn safe_digest_key(digest: &str) -> Result<String> {
    let (algorithm, value) = digest
        .split_once(':')
        .ok_or_else(|| anyhow!("image digest '{digest}' must use algorithm:value form"))?;
    if algorithm.is_empty() || value.is_empty() || !digest_is_known(digest) {
        bail!("image digest '{digest}' must include non-empty algorithm and value");
    }
    for component in [algorithm, value] {
        if component == "."
            || component == ".."
            || component.contains('/')
            || component.contains('\\')
        {
            bail!("image digest '{digest}' is not safe for cache paths");
        }
        if !component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            bail!("image digest '{digest}' is not safe for cache paths");
        }
    }
    Ok(format!("{algorithm}-{value}"))
}

fn validate_digest_key_target(target: &str) -> Result<()> {
    if target == "."
        || target == ".."
        || target.contains('/')
        || target.contains('\\')
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        bail!("cang image cache digest key '{target}' is not safe");
    }
    Ok(())
}

pub(crate) fn digest_from_digest_key_path_component(key: &str) -> Option<String> {
    let (algorithm, value) = key.split_once('-')?;
    if algorithm.is_empty() || value.is_empty() {
        return None;
    }
    Some(format!("{algorithm}:{value}"))
}

pub(crate) fn parse_materializer_output(output: &str) -> Result<ImageSourceRootfs> {
    let mut selected_reference = None;
    let mut image_digest = None;
    let mut rootfs_path = None;
    let mut env = BTreeMap::new();
    let mut cmd = BTreeMap::new();
    let mut entrypoint = BTreeMap::new();
    let mut working_dir = None;

    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if let Some(index) = key.strip_prefix("oci_env.") {
            env.insert(parse_oci_index(key, index)?, decode_hex_field(key, value)?);
        } else if let Some(index) = key.strip_prefix("oci_cmd.") {
            cmd.insert(parse_oci_index(key, index)?, decode_hex_field(key, value)?);
        } else if let Some(index) = key.strip_prefix("oci_entrypoint.") {
            entrypoint.insert(parse_oci_index(key, index)?, decode_hex_field(key, value)?);
        } else {
            match key {
                "selected_image" if !value.is_empty() => {
                    selected_reference = Some(value.to_owned());
                }
                "image_digest" if digest_is_known(value) => image_digest = Some(value.to_owned()),
                "rootfs_path" if !value.is_empty() => rootfs_path = Some(PathBuf::from(value)),
                "oci_workdir" => {
                    if working_dir.is_some() {
                        bail!("image cache metadata repeated {key}");
                    }
                    working_dir = Some(decode_hex_field(key, value)?);
                }
                // Legacy cache metadata may carry removed image_id and
                // image_local_digest lines; ignore them for compatibility.
                _ => {}
            }
        }
    }

    Ok(ImageSourceRootfs {
        selected_reference: selected_reference
            .ok_or_else(|| anyhow!("image cache metadata did not report a selected image"))?,
        image_digest,
        rootfs_path: rootfs_path
            .ok_or_else(|| anyhow!("image cache metadata did not report a rootfs path"))?,
        process_config: OciProcessConfig {
            env: env.into_values().collect(),
            cmd: cmd.into_values().collect(),
            entrypoint: entrypoint.into_values().collect(),
            working_dir,
        },
        cache_profile: ImageSourceCacheProfile::direct_uncached("unclassified"),
    })
}

fn parse_oci_index(key: &str, value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .with_context(|| format!("image cache metadata field {key} has invalid index"))
}

fn decode_hex_field(key: &str, encoded: &str) -> Result<String> {
    if !encoded.len().is_multiple_of(2) {
        bail!("image cache metadata field {key} has odd-length hex");
    }
    let bytes = encoded
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = std::str::from_utf8(pair)?;
            Ok(u8::from_str_radix(text, 16)?)
        })
        .collect::<std::result::Result<Vec<_>, anyhow::Error>>()?;
    String::from_utf8(bytes)
        .with_context(|| format!("image cache metadata field {key} is not UTF-8"))
}

fn digest_is_known(value: &str) -> bool {
    !value.is_empty() && value != "<no value>"
}

pub(crate) fn run_internal(args: Vec<OsString>) -> Result<()> {
    let mut args = args.into_iter();
    let command = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .ok_or_else(|| anyhow!("missing internal command"))?;

    match command.as_str() {
        INTERNAL_IMAGE_EXTRACT_COMMAND => {
            let manifest = next_path_arg(&mut args, "extraction manifest")?;
            let destination = next_path_arg(&mut args, "destination rootfs")?;
            ensure_no_extra_args(args)?;
            run_image_extract_child(&manifest, &destination)
        }
        INTERNAL_IMAGE_REMOVE_TREE_COMMAND => {
            let path = next_path_arg(&mut args, "tree path")?;
            ensure_no_extra_args(args)?;
            remove_tree_direct(&path)
        }
        _ => bail!("unknown internal command '{command}'"),
    }
}

fn run_image_extract_child(manifest_path: &Path, destination: &Path) -> Result<()> {
    let manifest = fs::read_to_string(manifest_path).with_context(|| {
        format!(
            "failed to read image extraction manifest '{}'",
            manifest_path.display()
        )
    })?;
    let mut extractor = extract::LayerExtractor::new(destination);
    for line in manifest
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let blob_path = Path::new(line);
        let file = fs::File::open(blob_path)
            .with_context(|| format!("failed to open layer blob '{}'", blob_path.display()))?;
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let format = {
            let head = reader
                .fill_buf()
                .context("failed to sniff layer blob format")?;
            LayerFormat::sniff(head)
        };
        let mut layer_reader = kiri_zstd::tar_reader(format, reader);
        extractor
            .extract_layer(&mut layer_reader)
            .with_context(|| format!("failed to extract layer blob '{}'", blob_path.display()))?;
    }
    extractor.finish().with_context(|| {
        format!(
            "failed to finish image rootfs extraction in '{}'",
            destination.display()
        )
    })?;
    Ok(())
}

fn next_path_arg(args: &mut impl Iterator<Item = OsString>, label: &str) -> Result<PathBuf> {
    let arg = args
        .next()
        .ok_or_else(|| anyhow!("missing internal {label} argument"))?
        .into_string()
        .map_err(|_| anyhow!("internal {label} argument is not valid UTF-8"))?;
    Ok(PathBuf::from(arg))
}

fn ensure_no_extra_args(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    if args.next().is_some() {
        bail!("unexpected extra internal arguments");
    }
    Ok(())
}

pub(crate) fn format_oci_process_config(config: &OciProcessConfig) -> String {
    let mut output = String::new();
    for (index, value) in config.env.iter().enumerate() {
        output.push_str(&format!("oci_env.{index}={}\n", encode_hex(value)));
    }
    for (index, value) in config.cmd.iter().enumerate() {
        output.push_str(&format!("oci_cmd.{index}={}\n", encode_hex(value)));
    }
    for (index, value) in config.entrypoint.iter().enumerate() {
        output.push_str(&format!("oci_entrypoint.{index}={}\n", encode_hex(value)));
    }
    if let Some(working_dir) = &config.working_dir {
        output.push_str(&format!("oci_workdir={}\n", encode_hex(working_dir)));
    }
    output
}

fn encode_hex(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value.as_bytes() {
        encoded.push_str(&format!("{byte:02x}"));
    }
    encoded
}

pub(crate) fn find_cang_guest_init(rootfs: &Path) -> Result<PathBuf> {
    let store = rootfs.join("nix/store");
    let mut matches = Vec::new();
    if store.is_dir() {
        for entry in fs::read_dir(&store).with_context(|| {
            format!(
                "failed to read cang image rootfs store '{}'",
                store.display()
            )
        })? {
            let entry = entry?;
            let candidate = entry.path().join("bin").join(GUEST_INIT_BASENAME);
            if is_executable_file(&candidate) {
                matches.push(candidate);
            }
        }
    }

    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => bail!(
            "cang image is not compatible: no executable {GUEST_INIT_BASENAME} found under {}/nix/store/*/bin",
            rootfs.display()
        ),
        count => bail!(
            "cang image is ambiguous: found {count} executable {GUEST_INIT_BASENAME} binaries under {}/nix/store/*/bin",
            rootfs.display()
        ),
    }
}

fn is_executable_file(path: &Path) -> bool {
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn monotonic_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
