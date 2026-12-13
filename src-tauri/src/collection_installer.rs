use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::HashSet;
use tauri::{AppHandle, Emitter};
use tokio::sync::oneshot;
use tokio::sync::{Notify, Semaphore};

/// Cancellation state: a flag for polling plus a `Notify` so async waiters
/// (extraction waits, install-loop waits) wake immediately on cancel instead
/// of sleeping until some unrelated event fires.
struct CancelSignal {
    flag: AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        // Wakes every waiter that has already created + enabled a
        // `Notified` future; later waiters see the flag (see `wait_for_extraction`).
        self.notify.notify_waiters();
    }

    fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Global cancellation signal for collection installs.
static INSTALL_CANCEL: Lazy<CancelSignal> = Lazy::new(CancelSignal::new);

/// FOMOD selection channel type alias.
type FomodSelections = HashMap<String, Vec<String>>;

/// Registry of pending FOMOD selections from the frontend.
static FOMOD_PENDING: Lazy<std::sync::Mutex<HashMap<String, oneshot::Sender<FomodSelections>>>> =
    Lazy::new(|| std::sync::Mutex::new(HashMap::new()));

/// Request cancellation of the currently running collection install.
pub fn cancel_install() {
    INSTALL_CANCEL.cancel();
    // Drain any pending FOMOD wizard channels so blocked tasks unblock immediately
    drain_fomod_pending();
}

/// Check if install has been cancelled.
fn is_cancelled() -> bool {
    INSTALL_CANCEL.is_cancelled()
}

/// Wait until `pos` appears in `done` (extraction finished, success or
/// failure). Returns `true` when done, `false` if `cancel` fired first.
///
/// Both `Notified` futures are created and enabled BEFORE the state is
/// checked, so a `notify_waiters()` landing between the check and the await
/// cannot be lost (the previous check-then-`notified()` pattern could miss
/// the final wakeup and hang the install loop forever).
async fn wait_for_extraction(
    done: &std::sync::Mutex<HashSet<usize>>,
    extraction_notify: &Notify,
    pos: usize,
    cancel: &CancelSignal,
) -> bool {
    loop {
        let extracted = extraction_notify.notified();
        let cancelled = cancel.notify.notified();
        tokio::pin!(extracted, cancelled);
        extracted.as_mut().enable();
        cancelled.as_mut().enable();

        if done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pos)
        {
            return true;
        }
        if cancel.is_cancelled() {
            return false;
        }
        tokio::select! {
            _ = &mut extracted => {}
            _ = &mut cancelled => {}
        }
    }
}

/// Why a cancellable extraction did not produce a directory.
#[derive(Debug)]
enum ExtractFailure {
    /// The extractor (or archive validation) returned an error.
    Failed(String),
    /// The blocking task panicked.
    Panicked(String),
    TimedOut,
    Cancelled,
}

impl std::fmt::Display for ExtractFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(e) => write!(f, "{}", e),
            Self::Panicked(e) => write!(f, "Task panicked: {}", e),
            Self::TimedOut => write!(f, "Extraction timed out after 30 minutes"),
            // Must contain "cancelled" — see `is_retryable_extraction_error`.
            Self::Cancelled => write!(f, "Cancelled"),
        }
    }
}

/// Upper bound for a single archive extraction.
const EXTRACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// A fresh, never-reused extraction directory under `base` for mod `pos`.
///
/// A timed-out or cancelled extraction thread can keep running for a while
/// after its waiter gives up; giving each attempt its own directory means a
/// retry can never collide with (or be deleted by) that straggler.
fn unique_extract_dir(base: &Path, pos: usize) -> PathBuf {
    static ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = ATTEMPT.fetch_add(1, Ordering::Relaxed);
    base.join(format!(
        "corkscrew_extract_{}_{}_{}",
        pos,
        std::process::id(),
        n
    ))
}

/// Extract `archive` into `temp_dir` (from [`unique_extract_dir`]) on a
/// blocking thread, bounded by [`EXTRACTION_TIMEOUT`] and by install
/// cancellation. When `validate` is set the archive headers are checked
/// first (see [`validate_archive`]).
///
/// On cancel or timeout this returns immediately; the extractor is told to
/// stop via its cancel hook (native 7z child killed, Rust extractors bail at
/// the next entry/chunk) and removes its own partial output when it does.
async fn extract_cancellable(
    archive: PathBuf,
    temp_dir: PathBuf,
    validate: bool,
) -> Result<PathBuf, ExtractFailure> {
    let cancel: &'static CancelSignal = &INSTALL_CANCEL;
    // Per-attempt abort flag: set when the waiter gives up (timeout) so the
    // blocking extractor stops even though the install wasn't cancelled.
    let abort = Arc::new(AtomicBool::new(false));
    let abort_c = Arc::clone(&abort);

    let cancelled = cancel.notify.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();

    let mut handle = tokio::task::spawn_blocking(move || {
        let should_stop = move || cancel.is_cancelled() || abort_c.load(Ordering::SeqCst);
        if should_stop() {
            return Err(ExtractFailure::Cancelled);
        }
        if validate {
            if let Err(e) = validate_archive(&archive) {
                return Err(ExtractFailure::Failed(format!(
                    "Archive validation failed: {}",
                    e
                )));
            }
        }
        if temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&temp_dir);
        }
        let _ = std::fs::create_dir_all(&temp_dir);
        match crate::installer::extract_archive_cancellable(&archive, &temp_dir, &should_stop) {
            Ok(_) => Ok(temp_dir),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                Err(match e {
                    crate::installer::InstallerError::Cancelled => ExtractFailure::Cancelled,
                    other => ExtractFailure::Failed(other.to_string()),
                })
            }
        }
    });

    if cancel.is_cancelled() {
        abort.store(true, Ordering::SeqCst);
        return Err(ExtractFailure::Cancelled);
    }

    tokio::select! {
        res = tokio::time::timeout(EXTRACTION_TIMEOUT, &mut handle) => match res {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(join_err)) => Err(ExtractFailure::Panicked(join_err.to_string())),
            Err(_) => {
                abort.store(true, Ordering::SeqCst);
                Err(ExtractFailure::TimedOut)
            }
        },
        _ = &mut cancelled => {
            abort.store(true, Ordering::SeqCst);
            Err(ExtractFailure::Cancelled)
        }
    }
}

/// Submit FOMOD choices from the frontend for a pending request.
pub fn submit_fomod_choices(
    correlation_id: &str,
    selections: FomodSelections,
) -> Result<(), String> {
    let tx = FOMOD_PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(correlation_id)
        .ok_or_else(|| format!("No pending FOMOD request: {}", correlation_id))?;
    tx.send(selections)
        .map_err(|_| "FOMOD receiver dropped".to_string())
}

/// Drain all pending FOMOD channels (used on cancellation).
fn drain_fomod_pending() {
    let mut pending = FOMOD_PENDING.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in pending.drain() {
        drop(tx);
    }
}

use crate::bottles;
use crate::collections::{self, CollectionManifest, CollectionModEntry};
use crate::config;
use crate::conflict_resolver;
use crate::database::{self, ModDatabase};
use crate::deployer;
use crate::disk_budget;
use crate::downgrader;
use crate::download_queue::{DownloadQueue, DOWNLOAD_QUEUE_EVENT};
use crate::fomod;
use crate::games;
use crate::ini_manager;
use crate::nexus::NexusClient;
use crate::oauth;
use crate::plugins;
use crate::profiles;
use crate::progress::{InstallProgress, INSTALL_PROGRESS_EVENT};
use crate::skse;
use crate::staging;

/// Derive a meaningful `source_type` for the installed_mods DB from a
/// collection source entry.  Checks the manifest's declared type first,
/// then infers from the download URL.
fn classify_source_type(source: &collections::CollectionSource) -> String {
    match source.source_type.as_str() {
        "nexus" => "nexus".to_string(),
        "direct" | "browse" | "bundle" => {
            // Infer richer type from URL host
            if let Some(ref url) = source.url {
                let lower = url.to_lowercase();
                if lower.contains("loverslab.com") {
                    return "loverslab".to_string();
                } else if lower.contains("moddb.com") {
                    return "moddb".to_string();
                } else if lower.contains("curseforge.com") {
                    return "curseforge".to_string();
                } else if lower.contains("github.com") || lower.contains("github.io") {
                    return "github".to_string();
                } else if lower.contains("mega.nz") || lower.contains("mega.co.nz") {
                    return "mega".to_string();
                } else if lower.contains("drive.google.com") {
                    return "google_drive".to_string();
                } else if lower.contains("mediafire.com") {
                    return "mediafire".to_string();
                }
            }
            "direct".to_string()
        }
        other => other.to_string(),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CollectionInstallResult {
    pub installed: usize,
    pub already_installed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub details: Vec<ModInstallDetail>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModInstallDetail {
    pub name: String,
    pub status: String, // "installed", "already_installed", "user_action", "failed"
    pub error: Option<String>,
    pub url: Option<String>,
    pub instructions: Option<String>,
}

/// Result of a download-only operation (no extract/deploy).
#[derive(Debug)]
struct DownloadResult {
    archive_path: PathBuf,
    cached: bool,
}

/// Guard that cleans up tracked temp directories on drop.
/// Paths that are successfully consumed should be removed via `take()`.
struct TempDirGuard(Vec<PathBuf>);

impl TempDirGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn track(&mut self, path: PathBuf) {
        self.0.push(path);
    }

    /// Remove a path from the guard (it was consumed successfully).
    fn untrack(&mut self, path: &Path) {
        self.0.retain(|p| p != path);
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        for dir in &self.0 {
            if dir.exists() {
                log::info!("Cleaning up orphaned temp dir: {:?}", dir);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// Check if an extraction error is retryable (archive may be corrupted or incomplete download).
/// All extraction failures are retryable except user cancellation.
fn is_retryable_extraction_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    // Not retryable: user-cancelled
    if lower.contains("cancelled") || lower.contains("canceled") {
        return false;
    }
    true
}

/// Maximum number of re-download + re-extract attempts per mod.
const MAX_EXTRACTION_RETRIES: u32 = 2;

/// Pick a base directory for per-mod extraction temp folders.
///
/// On most Linux distros `/tmp` is `tmpfs` (RAM-backed, ~50% of physical
/// RAM); extracting a 12 GB texture pak there OOMs a 16 GB Steam Deck.
/// We instead extract under the install destination first, falling back
/// to `download_dir` if that path is read-only / not writable, and only
/// to the platform temp dir as a last resort. This mirrors the
/// `wabbajack_installer.rs::extraction_temp_base` pattern.
///
/// The chosen directory is created if missing. The `.collection_extraction_temp`
/// hidden subfolder isolates extraction scratch from real install
/// content and is cleaned up by the call sites once extraction succeeds.
fn pick_extraction_temp_base(data_dir: &Path, download_dir: &Path) -> PathBuf {
    let preferred = data_dir.join(".collection_extraction_temp");
    if std::fs::create_dir_all(&preferred).is_ok() {
        let probe = preferred.join(".write_probe");
        if std::fs::write(&probe, b"ok").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return preferred;
        }
        log::warn!(
            "Extraction temp at data_dir is not writable, falling back to download_dir"
        );
    } else {
        log::warn!(
            "Cannot create extraction temp at data_dir, falling back to download_dir"
        );
    }
    let fallback = download_dir.join(".collection_extraction_temp");
    if std::fs::create_dir_all(&fallback).is_ok() {
        return fallback;
    }
    log::warn!(
        "Cannot create extraction temp at download_dir either, falling back to system temp_dir"
    );
    std::env::temp_dir().join("corkscrew_collection_extract")
}

/// Quick-check that an archive file has valid headers before extraction.
fn validate_archive(path: &Path) -> Result<(), String> {
    // Quick size check — files under 100 bytes are likely error pages, not archives
    let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if file_len > 0 && file_len < 100 {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        return Err(format!(
            "Downloaded file is only {} bytes (likely an error page): {}",
            file_len,
            &content[..content.len().min(200)]
        ));
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "zip" | "fomod" => {
            let file =
                std::fs::File::open(path).map_err(|e| format!("Cannot open archive: {}", e))?;
            match zip::ZipArchive::new(file) {
                Ok(_) => Ok(()),
                Err(e) => {
                    // ZIP validation failed — check if the file is actually a different format
                    if let Some(actual) = crate::installer::detect_format_from_magic(path) {
                        if actual != "zip" {
                            log::info!(
                                "Archive '{}' has .zip extension but magic bytes indicate {} — will extract as {}",
                                path.display(), actual, actual
                            );
                            return Ok(()); // Allow extraction to proceed with magic byte fallback
                        }
                    }
                    Err(format!("Invalid ZIP archive: {}", e))
                }
            }
        }
        "7z" => {
            // Just verify the file is readable and non-empty.
            let meta =
                std::fs::metadata(path).map_err(|e| format!("Cannot read archive: {}", e))?;
            if meta.len() == 0 {
                return Err("Archive is empty (0 bytes)".into());
            }
            Ok(())
        }
        _ => {
            // Unknown extension — try magic byte detection to validate
            if let Some(detected) = crate::installer::detect_format_from_magic(path) {
                if detected == "zip" {
                    let file = std::fs::File::open(path)
                        .map_err(|e| format!("Cannot open archive: {}", e))?;
                    let _ = zip::ZipArchive::new(file)
                        .map_err(|e| format!("Invalid ZIP archive: {}", e))?;
                }
                // 7z/rar with unknown extension: will be handled by extract_archive magic byte fallback
            }
            Ok(())
        }
    }
}

/// Map internal game IDs to NexusMods domain slugs.
fn game_id_to_nexus_slug(game_id: &str) -> &str {
    match game_id {
        "skyrimse" => "skyrimspecialedition",
        "falloutnv" => "newvegas",
        "enderalse" => "enderalspecialedition",
        // These map 1:1
        "skyrim" | "fallout4" | "fallout3" | "oblivion" | "morrowind" | "starfield" | "enderal" => {
            game_id
        }
        other => other,
    }
}

/// Maximum retry attempts for transient collection download failures.
const COLLECTION_DOWNLOAD_RETRIES: u32 = 5;
/// Base delay in milliseconds for exponential backoff.
const COLLECTION_RETRY_BASE_MS: u64 = 3000;

/// Download a mod archive without extracting or deploying it.
///
/// Checks the dedup cache first; if found and the archive still exists on disk,
/// returns the cached path.  Otherwise performs the actual download and registers
/// the result in the dedup registry.  Retries transient network failures up to
/// 3 times with exponential backoff.
#[allow(clippy::too_many_arguments)]
async fn download_mod_archive(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    game_slug: &str,
    download_dir: &Path,
    auth_method: &oauth::AuthMethod,
    manifest_name: &str,
    game_id: &str,
    bottle_name: &str,
) -> Result<DownloadResult, InstallError> {
    let source_type = mod_entry.source.source_type.as_str();

    let mut last_err = None;
    for attempt in 0..COLLECTION_DOWNLOAD_RETRIES {
        if attempt > 0 {
            let delay = COLLECTION_RETRY_BASE_MS * (1 << (attempt - 1));
            log::warn!(
                "Retry {}/{} for '{}' after {}ms",
                attempt,
                COLLECTION_DOWNLOAD_RETRIES,
                mod_entry.name,
                delay,
            );
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }

        let result = match source_type {
            "nexus" => {
                download_nexus_archive(
                    app,
                    db,
                    queue,
                    mod_entry,
                    mod_index,
                    game_slug,
                    download_dir,
                    auth_method,
                    manifest_name,
                    game_id,
                    bottle_name,
                )
                .await
            }
            "direct" => {
                download_direct_archive(
                    app,
                    db,
                    queue,
                    mod_entry,
                    mod_index,
                    download_dir,
                    auth_method,
                    manifest_name,
                    game_id,
                    bottle_name,
                )
                .await
            }
            _ => {
                return Err(InstallError::Failed(format!(
                    "Cannot pre-download source type '{}' for '{}'",
                    source_type, mod_entry.name
                )));
            }
        };

        match result {
            Ok(dl) => return Ok(dl),
            Err(ref e)
                if is_transient_collection_error(e)
                    && attempt + 1 < COLLECTION_DOWNLOAD_RETRIES =>
            {
                log::warn!("Transient download error for '{}': {:?}", mod_entry.name, e);
                last_err = Some(result.unwrap_err());
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    Err(last_err.unwrap_or_else(|| InstallError::Failed("max retries exhausted".into())))
}

/// Returns true for transient errors worth retrying (network/IO failures).
/// Only permanent errors (404, 403, missing IDs, unsupported source types) are
/// NOT retried.  Everything else is assumed transient — this is deliberately
/// permissive because it's better to retry a few extra times than to stall a
/// 500-mod collection install on a single CDN hiccup.
fn is_transient_collection_error(e: &InstallError) -> bool {
    match e {
        InstallError::Failed(msg) => {
            // Never retry permanent HTTP errors or missing-resource errors
            let permanent = msg.contains("(404)")
                || msg.contains("(403)")
                || msg.contains("No Mod Found")
                || msg.contains("No Nexus mod ID")
                || msg.contains("No Nexus file ID")
                || msg.contains("No download URL")
                || msg.contains("Cannot pre-download source type")
                || msg.contains("No NexusMods auth configured")
                || msg.contains("premium");
            !permanent
        }
        _ => false,
    }
}

/// Download-only path for a Nexus mod.  Returns the archive path without
/// extracting or deploying anything.
#[allow(clippy::too_many_arguments)]
async fn download_nexus_archive(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    game_slug: &str,
    download_dir: &Path,
    auth_method: &oauth::AuthMethod,
    manifest_name: &str,
    game_id: &str,
    bottle_name: &str,
) -> Result<DownloadResult, InstallError> {
    let nexus_mod_id = mod_entry
        .source
        .mod_id
        .ok_or_else(|| InstallError::Failed(format!("No Nexus mod ID for '{}'", mod_entry.name)))?;
    let nexus_file_id = mod_entry.source.file_id.ok_or_else(|| {
        InstallError::Failed(format!("No Nexus file ID for '{}'", mod_entry.name))
    })?;

    // Check dedup cache
    if let Ok(Some(existing)) = db.find_download_by_nexus_ids(nexus_mod_id, nexus_file_id) {
        let path = PathBuf::from(&existing.archive_path);
        if path.exists() {
            // Verify file size matches the registered size to catch truncated/corrupt files.
            let size_ok = if existing.file_size > 0 {
                std::fs::metadata(&path)
                    .map(|m| m.len() as i64 == existing.file_size)
                    .unwrap_or(false)
            } else {
                true // No size recorded, trust the file exists
            };
            if size_ok {
                log::info!(
                    "Reusing cached download for '{}' (nexus {}:{})",
                    mod_entry.name,
                    nexus_mod_id,
                    nexus_file_id
                );
                let _ = db.add_download_collection_ref(
                    existing.id,
                    manifest_name,
                    game_id,
                    bottle_name,
                );
                return Ok(DownloadResult {
                    archive_path: path,
                    cached: true,
                });
            } else {
                log::warn!(
                    "Cached download for '{}' has wrong file size, will re-download",
                    mod_entry.name
                );
            }
        } else {
            log::info!(
                "Cached file missing from disk for '{}', will re-download",
                mod_entry.name
            );
        }
    }

    let client = NexusClient::from_auth_method(auth_method)
        .map_err(|e| InstallError::Failed(format!("No NexusMods auth configured: {}", e)))?;

    // Get download links
    let links = client
        .get_download_links(game_slug, nexus_mod_id, nexus_file_id, None, None)
        .await
        .map_err(|e| InstallError::Failed(format!("Download links failed: {}", e)))?;

    let download_url = &links
        .first()
        .ok_or_else(|| {
            InstallError::Failed("No download links returned by NexusMods API".to_string())
        })?
        .uri;

    // Enqueue in download queue for tracking
    let queue_id = queue.enqueue(
        &mod_entry.name,
        download_url.rsplit('/').next().unwrap_or(&mod_entry.name),
        Some(nexus_mod_id),
        Some(nexus_file_id),
        None,
        Some(game_slug),
    );
    queue.set_downloading(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Download with progress
    let last_emit = std::sync::Mutex::new(std::time::Instant::now());
    let app_clone = app.clone();
    let queue_clone = Arc::clone(queue);
    let archive_path = client
        .download_file(
            download_url,
            download_dir,
            Some(move |downloaded, total| {
                let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed().as_millis() >= 100 || downloaded == total {
                    queue_clone.set_progress(queue_id, downloaded, total);
                    let _ = app_clone.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadProgress {
                            mod_index,
                            downloaded,
                            total,
                        },
                    );
                    *last = std::time::Instant::now();
                }
            }),
        )
        .await
        .map_err(|e| {
            queue.set_failed(queue_id, &e.to_string());
            let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());
            InstallError::Failed(format!("Download failed: {}", e))
        })?;

    queue.set_completed(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Register in dedup registry — skip SHA-256 hashing during collection
    // installs to avoid blocking the download+extract pipeline.  The dedup
    // registry already uses filename + file_size + nexus IDs for matching.
    let archive_name = archive_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let file_size = std::fs::metadata(&archive_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    if let Ok(dl_id) = db.register_download(
        &archive_path.to_string_lossy(),
        &archive_name,
        Some(nexus_mod_id),
        Some(nexus_file_id),
        None,
        file_size,
    ) {
        let _ = db.add_download_collection_ref(dl_id, manifest_name, game_id, bottle_name);
    }

    Ok(DownloadResult {
        archive_path,
        cached: false,
    })
}

/// Download-only path for a direct-URL mod.
#[allow(clippy::too_many_arguments)]
async fn download_direct_archive(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    download_dir: &Path,
    auth_method: &oauth::AuthMethod,
    manifest_name: &str,
    game_id: &str,
    bottle_name: &str,
) -> Result<DownloadResult, InstallError> {
    let url =
        mod_entry.source.url.as_ref().ok_or_else(|| {
            InstallError::Failed(format!("No download URL for '{}'", mod_entry.name))
        })?;

    // Check dedup by filename
    let url_filename = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if !url_filename.is_empty() {
        if let Ok(Some(existing)) = db.find_download_by_name(url_filename) {
            let path = PathBuf::from(&existing.archive_path);
            if path.exists() {
                // Verify file size matches the registered size.
                let size_ok = if existing.file_size > 0 {
                    std::fs::metadata(&path)
                        .map(|m| m.len() as i64 == existing.file_size)
                        .unwrap_or(false)
                } else {
                    true
                };
                if size_ok {
                    log::info!(
                        "Reusing cached download for '{}' ({})",
                        mod_entry.name,
                        url_filename
                    );
                    return Ok(DownloadResult {
                        archive_path: path,
                        cached: true,
                    });
                } else {
                    log::warn!(
                        "Cached download for '{}' has wrong file size, will re-download",
                        mod_entry.name
                    );
                }
            } else {
                log::info!(
                    "Cached file missing from disk for '{}', will re-download",
                    mod_entry.name
                );
            }
        }
    }

    // Enqueue in download queue for tracking
    let queue_id = queue.enqueue(
        &mod_entry.name,
        url_filename,
        mod_entry.source.mod_id,
        mod_entry.source.file_id,
        Some(url),
        None,
    );
    queue.set_downloading(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Download — for direct URLs we just need a client with proper headers
    let client = NexusClient::from_auth_method(auth_method)
        .unwrap_or_else(|_| NexusClient::new(String::new()));

    let app_clone = app.clone();
    let last_emit = std::sync::Mutex::new(std::time::Instant::now());
    let queue_clone = Arc::clone(queue);
    let archive_path = client
        .download_file(
            url,
            download_dir,
            Some(move |downloaded, total| {
                let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed().as_millis() >= 100 || downloaded == total {
                    queue_clone.set_progress(queue_id, downloaded, total);
                    let _ = app_clone.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadProgress {
                            mod_index,
                            downloaded,
                            total,
                        },
                    );
                    *last = std::time::Instant::now();
                }
            }),
        )
        .await
        .map_err(|e| {
            queue.set_failed(queue_id, &e.to_string());
            let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());
            InstallError::Failed(format!("Download failed: {}", e))
        })?;

    queue.set_completed(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Register in dedup registry — skip SHA-256 to avoid blocking pipeline
    let archive_name = archive_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let file_size = std::fs::metadata(&archive_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    if let Ok(dl_id) = db.register_download(
        &archive_path.to_string_lossy(),
        &archive_name,
        mod_entry.source.mod_id,
        mod_entry.source.file_id,
        None,
        file_size,
    ) {
        let _ = db.add_download_collection_ref(dl_id, manifest_name, game_id, bottle_name);
    }

    Ok(DownloadResult {
        archive_path,
        cached: false,
    })
}

/// Install a NexusMods collection into the given game/bottle.
///
/// This orchestrates the full pipeline in two phases:
/// Phase 1: Concurrent downloads (nexus + direct mods only, guarded by semaphore)
/// Phase 2: Sequential install (extract, stage, deploy each mod in order)
/// Resume a previously interrupted collection install from its checkpoint.
pub async fn resume_collection_install(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    checkpoint_id: i64,
) -> Result<CollectionInstallResult, String> {
    let checkpoint = db
        .get_active_checkpoint_by_id(checkpoint_id)
        .map_err(|e| format!("Failed to load checkpoint: {}", e))?
        .ok_or_else(|| "Checkpoint not found or already completed".to_string())?;

    let manifest: CollectionManifest = serde_json::from_str(&checkpoint.manifest_json)
        .map_err(|e| format!("Failed to parse saved manifest: {}", e))?;

    let string_statuses: HashMap<String, String> =
        serde_json::from_str(&checkpoint.mod_statuses).unwrap_or_default();

    // Convert string keys to usize
    let completed: HashMap<usize, String> = string_statuses
        .into_iter()
        .filter_map(|(k, v)| k.parse::<usize>().ok().map(|idx| (idx, v)))
        .collect();

    install_collection(
        app,
        db,
        queue,
        &manifest,
        &checkpoint.game_id,
        &checkpoint.bottle_name,
        Some((checkpoint_id, completed)),
    )
    .await
}

/// Bundle-fetch failures that must stop the install instead of falling back
/// to default FOMOD choices. A rate limit is temporary, so installing wrong
/// variants now (when a retry later would get the real choices) is never
/// worth it. Returns the error to report, or `None` to fall back.
fn bundle_failure_stops_install(e: &collections::CollectionsError) -> Option<String> {
    match e {
        collections::CollectionsError::RateLimited { .. } => Some(format!(
            "Collection install stopped before installing anything: {e}. \
             Corkscrew needs the collection manifest for the right FOMOD choices."
        )),
        _ => None,
    }
}

pub async fn install_collection(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    manifest: &CollectionManifest,
    game_id: &str,
    bottle_name: &str,
    resume_checkpoint: Option<(i64, HashMap<usize, String>)>,
) -> Result<CollectionInstallResult, String> {
    // Reset cancellation flag at the start of each install
    INSTALL_CANCEL.reset();

    // Emit initialization progress so the UI shows something immediately
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::Initializing {
            message: "Resolving game and bottle paths...".to_string(),
        },
    );

    // Resolve game and paths
    let bottle = bottles::find_bottle_by_name(bottle_name)
        .ok_or_else(|| format!("Bottle '{}' not found", bottle_name))?;
    let detected_games = games::detect_games(&bottle);
    let game = detected_games
        .iter()
        .find(|g| g.game_id == game_id)
        .ok_or_else(|| format!("Game '{}' not found in bottle '{}'", game_id, bottle_name))?;

    let data_dir = PathBuf::from(&game.data_dir);
    let game_path = PathBuf::from(&game.game_path);

    // Get download directory
    let download_dir = config::get_config()
        .ok()
        .and_then(|c| c.download_dir.map(PathBuf::from))
        .unwrap_or_else(config::downloads_dir);

    if !download_dir.exists() {
        std::fs::create_dir_all(&download_dir)
            .map_err(|e| format!("Failed to create download dir: {}", e))?;
    }

    // Check premium status once upfront — supports both OAuth and API key auth
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::Initializing {
            message: "Checking NexusMods account status...".to_string(),
        },
    );
    let auth_method = oauth::get_auth_method_refreshed().await;

    let is_premium = match &auth_method {
        oauth::AuthMethod::ApiKey(key) => {
            let client = NexusClient::new(key.clone());
            client.is_premium().await
        }
        oauth::AuthMethod::OAuth(tokens) => oauth::parse_user_info(&tokens.access_token)
            .map(|u| u.is_premium)
            .unwrap_or(false),
        oauth::AuthMethod::None => false,
    };

    // Download collection bundle to get real FOMOD choices, patches, and mod rules
    let manifest = if let (Some(slug), Some(revision)) = (&manifest.slug, manifest.revision) {
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::Initializing {
                message: "Downloading collection manifest...".to_string(),
            },
        );

        let token = match &auth_method {
            oauth::AuthMethod::ApiKey(key) => Some(key.clone()),
            oauth::AuthMethod::OAuth(tokens) => Some(tokens.access_token.clone()),
            oauth::AuthMethod::None => None,
        };

        match collections::fetch_collection_bundle(token.as_deref(), slug, revision).await {
            Ok(bundle) => {
                log::info!(
                    "Downloaded collection bundle for {}/rev{}: {} mods with choices",
                    slug,
                    revision,
                    bundle.mods.iter().filter(|m| m.choices.is_some()).count()
                );
                merge_bundle_into_manifest(manifest, &bundle)
            }
            Err(e) => {
                if let Some(msg) = bundle_failure_stops_install(&e) {
                    log::error!("{}", msg);
                    return Err(msg);
                }
                log::error!(
                    "Failed to download collection bundle: {} — ALL FOMOD choices will use defaults (may install wrong DLL variants!)",
                    e
                );
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::Initializing {
                        message: format!(
                            "Warning: Could not download collection manifest — FOMOD options will use defaults. Error: {}",
                            e
                        ),
                    },
                );
                manifest.clone()
            }
        }
    } else {
        manifest.clone()
    };
    let manifest = &manifest;

    // Resolve install order (topological sort respecting mod rules)
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::Initializing {
            message: "Resolving install order...".to_string(),
        },
    );
    let install_order = collections::resolve_install_order(manifest);
    let total_mods = install_order.len();

    let mut installed = 0usize;
    let mut already_installed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut details: Vec<ModInstallDetail> = Vec::new();
    // Map manifest index → installed mod_id for dependency wiring
    let mut mod_index_to_id: HashMap<usize, i64> = HashMap::new();

    // Determine game slug for Nexus API
    let game_slug = game_id_to_nexus_slug(game_id);

    // Validate collection is for the correct game
    if !manifest.game_domain.is_empty() && manifest.game_domain != game_slug {
        return Err(format!(
            "Collection is for '{}' but target game is '{}' ({})",
            manifest.game_domain, game_slug, game_id
        ));
    }

    // Game version mismatch warning — check if the collection was built for
    // a different game version than what's installed.
    if !manifest.game_versions.is_empty() && game_id == "skyrimse" {
        let game_path = data_dir.parent().unwrap_or(&data_dir);
        if let Ok(status) = downgrader::detect_skyrim_version(game_path) {
            let detected = &status.current_version;
            let matches = manifest.game_versions.iter().any(|v| {
                v == detected
                    || v.starts_with(&format!("{}.", detected))
                    || detected.starts_with(&format!("{}.", v))
            });
            if !matches {
                log::warn!(
                    "Game version mismatch: collection expects [{}], installed game is {}",
                    manifest.game_versions.join(", "),
                    detected
                );
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::StepChanged {
                        mod_index: 0,
                        step: "version_warning".to_string(),
                        detail: Some(format!(
                            "Game version mismatch: collection was built for [{}] but your game is {}. Some mods may not work correctly.",
                            manifest.game_versions.join(", "),
                            detected
                        )),
                    },
                );
            } else {
                log::info!(
                    "Game version check passed: {} matches collection targets [{}]",
                    detected,
                    manifest.game_versions.join(", ")
                );
            }
        }
    }

    // Load existing mods for already-installed detection
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::Initializing {
            message: format!(
                "Loading existing mods for {} ({} in collection)...",
                game_id, total_mods
            ),
        },
    );
    let existing_mods = db.list_mods(game_id, bottle_name).unwrap_or_default();

    // ---------------------------------------------------------------
    // Checkpoint: create or resume
    // ---------------------------------------------------------------
    let (checkpoint_id, completed_statuses) = match resume_checkpoint {
        Some((id, statuses)) => {
            log::info!(
                "Resuming collection install from checkpoint {} ({}/{} completed)",
                id,
                statuses
                    .values()
                    .filter(|s| matches!(
                        s.as_str(),
                        "installed" | "already_installed" | "skipped" | "user_action"
                    ))
                    .count(),
                total_mods,
            );
            (id, statuses)
        }
        None => {
            let manifest_json = serde_json::to_string(manifest)
                .map_err(|e| format!("Failed to serialize manifest: {}", e))?;
            let id = db
                .create_collection_checkpoint(
                    &manifest.name,
                    game_id,
                    bottle_name,
                    &manifest_json,
                    total_mods,
                )
                .map_err(|e| format!("Failed to create checkpoint: {}", e))?;
            log::info!("Created collection install checkpoint {}", id);
            (id, HashMap::new())
        }
    };

    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::Initializing {
            message: format!(
                "Preparing download phase ({} mods, {} already installed)...",
                total_mods,
                existing_mods.len()
            ),
        },
    );

    // ---------------------------------------------------------------
    // Phase 1: Concurrent Downloads
    // ---------------------------------------------------------------
    // Only nexus/direct mods that are NOT already installed and (for
    // nexus) require premium are eligible for concurrent download.
    // browse/manual/bundled types are skipped here and handled in
    // Phase 2 as before.

    // Determine concurrency limit from config or platform heuristics.
    // Network downloads are IO-bound, so we can safely run more than CPU core count.
    let max_concurrent = config::get_config()
        .ok()
        .and_then(|c| c.extra.get("download_threads").and_then(|v| v.as_u64()))
        .map(|v| v as usize)
        .unwrap_or_else(|| {
            let cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            let is_apple_silicon = cfg!(target_arch = "aarch64") && cfg!(target_os = "macos");
            let is_steam_os = std::path::Path::new("/etc/steamos-release").exists();
            if is_steam_os {
                cores.clamp(4, 8)
            } else if is_apple_silicon {
                cores.clamp(6, 16)
            } else {
                cores.clamp(4, 12)
            }
        });

    // Build list of (order_position, manifest_index) pairs eligible for pre-download
    let mut downloadable: Vec<(usize, usize)> = Vec::new();
    for (i, &mod_idx) in install_order.iter().enumerate() {
        let entry = &manifest.mods[mod_idx];
        let stype = entry.source.source_type.as_str();

        // Skip types that cannot be pre-downloaded
        if !matches!(stype, "nexus" | "direct") {
            continue;
        }

        // Skip nexus mods when user is not premium (they need manual browser download)
        if stype == "nexus" && !is_premium {
            continue;
        }

        // Skip already-installed mods (check by nexus mod ID + file ID, or name).
        // When the manifest specifies a file_id, require it to match too —
        // the same NM mod can have multiple files (e.g. INI config + DLL).
        log::info!(
            "[pre-dl] Checking mod '{}' [{}]: source_type={}, mod_id={:?}, file_id={:?}, has_choices={}",
            entry.name, i, stype, entry.source.mod_id, entry.source.file_id, entry.choices.is_some()
        );
        let is_already = existing_mods.iter().any(|m| {
            if let Some(nexus_id) = entry.source.mod_id {
                if m.nexus_mod_id == Some(nexus_id)
                    && (entry.source.file_id.is_none() || m.nexus_file_id == entry.source.file_id)
                {
                    log::info!(
                        "[pre-dl] '{}' matched existing mod '{}' by mod_id={} file_id={:?}",
                        entry.name,
                        m.name,
                        nexus_id,
                        m.nexus_file_id
                    );
                    return true;
                }
            }
            if let Some(file_id) = entry.source.file_id {
                if m.nexus_file_id == Some(file_id) {
                    log::info!(
                        "[pre-dl] '{}' matched existing mod '{}' by file_id={}",
                        entry.name,
                        m.name,
                        file_id
                    );
                    return true;
                }
            }
            // Only fall back to name matching when there are no Nexus identifiers
            if entry.source.mod_id.is_none()
                && entry.source.file_id.is_none()
                && m.name.eq_ignore_ascii_case(&entry.name)
            {
                log::info!(
                    "[pre-dl] '{}' matched existing mod '{}' by name (no nexus IDs)",
                    entry.name,
                    m.name
                );
                return true;
            }
            false
        });
        if is_already {
            log::info!("[pre-dl] SKIPPING '{}' — already installed", entry.name);
            continue;
        }

        downloadable.push((i, mod_idx));
    }

    // ---------------------------------------------------------------
    // Disk space pre-check before downloading
    // ---------------------------------------------------------------
    // Sum expected download sizes from the archive specs. file_size is
    // optional per-entry, so we only check when we have *some* data.
    let estimated_download_bytes: u64 = downloadable
        .iter()
        .filter_map(|&(_, mod_idx)| manifest.mods[mod_idx].source.file_size)
        .sum();

    if estimated_download_bytes > 0 {
        // Archives need to be downloaded AND extracted (~3x expansion).
        // Use the same heuristic as disk_budget::estimate_install_impact.
        let estimated_total = estimated_download_bytes * 4; // archive + ~3x extracted

        if let Err(space_err) = disk_budget::check_space_guard(&download_dir, estimated_total) {
            let available = disk_budget::available_space(&download_dir);
            return Err(format!(
                "Not enough disk space: need ~{} (downloads + extraction), have {}. {}",
                disk_budget::format_bytes(estimated_total),
                disk_budget::format_bytes(available),
                space_err,
            ));
        }
    }

    let total_downloads = downloadable.len();

    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::DownloadPhaseStarted {
            total_downloads,
            max_concurrent,
        },
    );

    // ---------------------------------------------------------------
    // Set up extraction shared state BEFORE downloads so each download
    // task can immediately start extracting upon completion.
    // ---------------------------------------------------------------
    let max_extract = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 16);

    // Emit staging phase started early — extraction overlaps with downloads
    let total_staging_bytes_est: u64 = downloadable
        .iter()
        .filter_map(|&(_, mod_idx)| manifest.mods.get(mod_idx).and_then(|m| m.source.file_size))
        .sum();
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::StagingPhaseStarted {
            total_mods: downloadable.len(),
            max_concurrent: max_extract,
            total_bytes: total_staging_bytes_est,
        },
    );

    // Pre-compute which mods need extraction (not already installed).
    let current_mods_snapshot = db.list_mods(game_id, bottle_name).unwrap_or_default();
    let needs_extraction_set: Arc<HashSet<usize>> = Arc::new(
        downloadable
            .iter()
            .filter(|&&(_, mod_idx)| {
                let entry = &manifest.mods[mod_idx];
                !current_mods_snapshot.iter().any(|m| {
                    if let Some(nexus_id) = entry.source.mod_id {
                        if m.nexus_mod_id == Some(nexus_id)
                            && (entry.source.file_id.is_none()
                                || m.nexus_file_id == entry.source.file_id)
                        {
                            return true;
                        }
                    }
                    if let Some(file_id) = entry.source.file_id {
                        if m.nexus_file_id == Some(file_id) {
                            return true;
                        }
                    }
                    if entry.source.mod_id.is_none() && entry.source.file_id.is_none() {
                        return m.name.eq_ignore_ascii_case(&entry.name);
                    }
                    false
                })
            })
            .map(|&(order_pos, _)| order_pos)
            .collect(),
    );

    let extracted_map: Arc<std::sync::Mutex<HashMap<usize, PathBuf>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let extraction_done: Arc<std::sync::Mutex<HashSet<usize>>> =
        Arc::new(std::sync::Mutex::new(HashSet::new()));
    let extraction_notify = Arc::new(Notify::new());
    let extract_sem = Arc::new(Semaphore::new(max_extract));

    // Manifest data needed by extraction tasks
    let manifest_mods = Arc::new(manifest.mods.clone());

    let download_sem = Arc::new(Semaphore::new(max_concurrent));
    let mut handles = Vec::with_capacity(total_downloads);

    // Pick an on-disk extraction scratch base. Avoid the platform temp dir,
    // which on most Linux distros is `tmpfs` and OOMs when extracting
    // multi-GB texture paks on 16 GB Steam Decks.
    let extraction_temp_base = Arc::new(pick_extraction_temp_base(&data_dir, &download_dir));

    for &(order_pos, mod_idx) in &downloadable {
        // Check cancellation before spawning each download task
        if is_cancelled() {
            log::info!("Collection install cancelled during download phase");
            break;
        }

        let entry = manifest.mods[mod_idx].clone();
        let mod_name = entry.name.clone();

        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::DownloadQueued {
                mod_index: order_pos,
                mod_name: mod_name.clone(),
            },
        );

        // Clone what the spawned task needs
        let app_h = app.clone();
        let db_c = Arc::clone(db);
        let queue_c = Arc::clone(queue);
        let dl_sem_c = Arc::clone(&download_sem);
        let ext_sem_c = Arc::clone(&extract_sem);
        let game_slug_c = game_slug.to_string();
        let download_dir_c = download_dir.clone();
        let auth_method_c = auth_method.clone();
        let manifest_name_c = manifest.name.clone();
        let game_id_c = game_id.to_string();
        let bottle_name_c = bottle_name.to_string();
        let needs_ext = Arc::clone(&needs_extraction_set);
        let map_c = Arc::clone(&extracted_map);
        let done_c = Arc::clone(&extraction_done);
        let notify_c = Arc::clone(&extraction_notify);
        let manifest_mods_c = Arc::clone(&manifest_mods);
        let extract_base_c = Arc::clone(&extraction_temp_base);

        let handle = tokio::spawn(async move {
            // ---- Download Phase ----
            let _dl_permit = match dl_sem_c.acquire().await {
                Ok(permit) => permit,
                Err(_) => {
                    done_c.lock().unwrap_or_else(|e| e.into_inner()).insert(order_pos);
                    notify_c.notify_waiters();
                    return (order_pos, Err(InstallError::Failed("download semaphore closed".into())));
                }
            };

            if is_cancelled() {
                // Mark extraction done so install loop doesn't hang
                done_c
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(order_pos);
                notify_c.notify_waiters();
                return (
                    order_pos,
                    Err(InstallError::Failed("Cancelled".to_string())),
                );
            }

            let _ = app_h.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::DownloadModStarted {
                    mod_index: order_pos,
                    mod_name: mod_name.clone(),
                },
            );

            let result = download_mod_archive(
                &app_h,
                &db_c,
                &queue_c,
                &entry,
                order_pos,
                &game_slug_c,
                &download_dir_c,
                &auth_method_c,
                &manifest_name_c,
                &game_id_c,
                &bottle_name_c,
            )
            .await;

            // Release download permit — we're done with network I/O
            drop(_dl_permit);

            match &result {
                Ok(dl) => {
                    let _ = app_h.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadModCompleted {
                            mod_index: order_pos,
                            mod_name: mod_name.clone(),
                            cached: dl.cached,
                        },
                    );
                }
                Err(InstallError::Failed(err)) => {
                    let _ = app_h.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadModFailed {
                            mod_index: order_pos,
                            mod_name: mod_name.clone(),
                            error: err.clone(),
                        },
                    );
                    // Download failed — mark extraction as done (no archive to extract)
                    done_c
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(order_pos);
                    notify_c.notify_waiters();
                    return (order_pos, result);
                }
                Err(InstallError::UserAction { action, .. }) => {
                    let _ = app_h.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadModFailed {
                            mod_index: order_pos,
                            mod_name: mod_name.clone(),
                            error: action.clone(),
                        },
                    );
                    done_c
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(order_pos);
                    notify_c.notify_waiters();
                    return (order_pos, result);
                }
            }

            // ---- Inline Extraction Phase ----
            // Start extracting immediately after download completes.
            if let Ok(ref dl) = result {
                if needs_ext.contains(&order_pos) && !is_cancelled() {
                    let mut archive = dl.archive_path.clone();
                    // Use actual file size on disk (more accurate than manifest file_size)
                    let arc_size =
                        std::fs::metadata(&archive)
                            .map(|m| m.len())
                            .unwrap_or_else(|_| {
                                manifest_mods_c
                                    .get(mod_idx)
                                    .and_then(|m| m.source.file_size)
                                    .unwrap_or(0)
                            });

                    let _ = app_h.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::StagingModStarted {
                            mod_index: order_pos,
                            mod_name: mod_name.clone(),
                            archive_size: arc_size,
                        },
                    );

                    let _ext_permit = match ext_sem_c.acquire().await {
                        Ok(permit) => permit,
                        Err(_) => {
                            done_c.lock().unwrap_or_else(|e| e.into_inner()).insert(order_pos);
                            notify_c.notify_waiters();
                            return (order_pos, Err(InstallError::Failed("extract semaphore closed".into())));
                        }
                    };

                    if !is_cancelled() {
                        let extract_start = std::time::Instant::now();
                        let estimated_total = arc_size.saturating_mul(3);
                        // Extract under install destination (or download dir
                        // fallback) — `/tmp` on Linux is tmpfs and OOMs on
                        // multi-GB pak extracts. Cleaned up on success.
                        let temp_dir = unique_extract_dir(&extract_base_c, order_pos);

                        // Spawn dir-size poller for progress tracking
                        let poller_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let poller_stop_c = poller_stop.clone();
                        let poll_dir = temp_dir.clone();
                        let app_poll = app_h.clone();
                        let poller_handle = tokio::spawn(async move {
                            let mut prev_bytes = 0u64;
                            loop {
                                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                                if poller_stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                                    break;
                                }
                                let bytes = crate::disk_budget::dir_size(&poll_dir);
                                if bytes != prev_bytes {
                                    let _ = app_poll.emit(
                                        INSTALL_PROGRESS_EVENT,
                                        InstallProgress::StagingProgress {
                                            mod_index: order_pos,
                                            files_done: 0,
                                            files_total: 0,
                                            bytes_done: bytes,
                                            bytes_total: estimated_total,
                                        },
                                    );
                                    prev_bytes = bytes;
                                }
                            }
                        });

                        // Extract (30-minute timeout, returns promptly on cancel)
                        let ext_result =
                            extract_cancellable(archive.clone(), temp_dir.clone(), true).await;

                        // Stop poller
                        poller_stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        poller_handle.abort();

                        // Convert to a flat extraction outcome
                        let first_error = match ext_result {
                            Ok(dir) => {
                                // Success on first try
                                let duration_ms = extract_start.elapsed().as_millis() as u64;
                                let extracted_size: u64 = walkdir::WalkDir::new(&dir)
                                    .into_iter()
                                    .filter_map(|e| e.ok())
                                    .filter(|e| e.file_type().is_file())
                                    .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
                                    .sum();
                                let _ = app_h.emit(
                                    INSTALL_PROGRESS_EVENT,
                                    InstallProgress::StagingModCompleted {
                                        mod_index: order_pos,
                                        mod_name: mod_name.clone(),
                                        extracted_size,
                                        duration_ms,
                                    },
                                );
                                map_c
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(order_pos, dir);
                                None // no error
                            }
                            Err(failure) => Some(failure.to_string()),
                        };

                        // Retry loop: if first extraction failed and error is retryable,
                        // delete the archive, re-download, and re-extract (up to MAX_EXTRACTION_RETRIES times).
                        if let Some(first_err) = first_error {
                            if is_retryable_extraction_error(&first_err) {
                                let mut last_error = first_err.clone();
                                let mut succeeded = false;

                                for attempt in 1..=MAX_EXTRACTION_RETRIES {
                                    if is_cancelled() {
                                        last_error = ExtractFailure::Cancelled.to_string();
                                        break;
                                    }
                                    log::warn!(
                                        "Extraction failed for mod {} ({}): {} — retry {}/{}",
                                        order_pos,
                                        mod_name,
                                        last_error,
                                        attempt,
                                        MAX_EXTRACTION_RETRIES
                                    );
                                    let _ = app_h.emit(
                                        INSTALL_PROGRESS_EVENT,
                                        InstallProgress::StagingModFailed {
                                            mod_index: order_pos,
                                            mod_name: mod_name.clone(),
                                            error: format!(
                                                "Extraction failed, re-downloading (attempt {}/{})... ({})",
                                                attempt, MAX_EXTRACTION_RETRIES, last_error
                                            ),
                                        },
                                    );

                                    // Delete the failed archive
                                    if archive.exists() {
                                        log::info!("Deleting failed archive: {:?}", archive);
                                        let _ = std::fs::remove_file(&archive);
                                    }

                                    // Remove DB cache entry so re-download works
                                    if let (Some(mid), Some(fid)) =
                                        (entry.source.mod_id, entry.source.file_id)
                                    {
                                        if let Ok(Some(rec)) =
                                            db_c.find_download_by_nexus_ids(mid, fid)
                                        {
                                            let _ = db_c.delete_download_record(rec.id);
                                        }
                                    }

                                    // Re-download
                                    let _ = app_h.emit(
                                        INSTALL_PROGRESS_EVENT,
                                        InstallProgress::DownloadModStarted {
                                            mod_index: order_pos,
                                            mod_name: mod_name.clone(),
                                        },
                                    );
                                    let dl_result = download_mod_archive(
                                        &app_h,
                                        &db_c,
                                        &queue_c,
                                        &entry,
                                        order_pos,
                                        &game_slug_c,
                                        &download_dir_c,
                                        &auth_method_c,
                                        &manifest_name_c,
                                        &game_id_c,
                                        &bottle_name_c,
                                    )
                                    .await;

                                    match dl_result {
                                        Ok(dl2) => {
                                            log::info!(
                                                "Re-downloaded '{}' (attempt {}), retrying extraction",
                                                mod_name, attempt
                                            );
                                            let retry_archive = dl2.archive_path.clone();
                                            // Update archive path for next retry iteration
                                            archive = dl2.archive_path;
                                            let retry_temp =
                                                unique_extract_dir(&extract_base_c, order_pos);
                                            let retry_result = extract_cancellable(
                                                retry_archive,
                                                retry_temp,
                                                false,
                                            )
                                            .await;

                                            match retry_result {
                                                Ok(dir) => {
                                                    log::info!(
                                                        "Retry extraction succeeded for mod {} on attempt {}",
                                                        order_pos, attempt
                                                    );
                                                    let extracted_size: u64 =
                                                        walkdir::WalkDir::new(&dir)
                                                            .into_iter()
                                                            .filter_map(|e| e.ok())
                                                            .filter(|e| e.file_type().is_file())
                                                            .map(|e| {
                                                                e.metadata()
                                                                    .map(|m| m.len())
                                                                    .unwrap_or(0)
                                                            })
                                                            .sum();
                                                    let _ = app_h.emit(
                                                        INSTALL_PROGRESS_EVENT,
                                                        InstallProgress::StagingModCompleted {
                                                            mod_index: order_pos,
                                                            mod_name: mod_name.clone(),
                                                            extracted_size,
                                                            duration_ms: extract_start
                                                                .elapsed()
                                                                .as_millis()
                                                                as u64,
                                                        },
                                                    );
                                                    map_c
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .insert(order_pos, dir);
                                                    succeeded = true;
                                                    break;
                                                }
                                                Err(
                                                    e2 @ (ExtractFailure::Panicked(_)
                                                    | ExtractFailure::Cancelled),
                                                ) => {
                                                    last_error = e2.to_string();
                                                    break; // Don't retry panics or cancels
                                                }
                                                Err(e2) => {
                                                    last_error = e2.to_string();
                                                    // Continue to next retry
                                                }
                                            }
                                        }
                                        Err(e2) => {
                                            last_error = format!("Re-download failed: {:?}", e2);
                                            break; // Don't retry if download itself fails
                                        }
                                    }
                                }

                                if !succeeded {
                                    log::error!(
                                        "All extraction attempts exhausted for mod {} ({}): {}",
                                        order_pos,
                                        mod_name,
                                        last_error
                                    );
                                    let _ = app_h.emit(
                                        INSTALL_PROGRESS_EVENT,
                                        InstallProgress::StagingModFailed {
                                            mod_index: order_pos,
                                            mod_name: mod_name.clone(),
                                            error: format!(
                                                "Extraction failed after {} attempts: {}",
                                                MAX_EXTRACTION_RETRIES + 1,
                                                last_error
                                            ),
                                        },
                                    );
                                }
                            } else {
                                // Non-retryable (e.g. cancelled)
                                let _ = app_h.emit(
                                    INSTALL_PROGRESS_EVENT,
                                    InstallProgress::StagingModFailed {
                                        mod_index: order_pos,
                                        mod_name: mod_name.clone(),
                                        error: first_err,
                                    },
                                );
                            }
                        }
                    }
                }
            }

            // Always mark extraction as done and wake install loop
            done_c
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(order_pos);
            notify_c.notify_waiters();

            (order_pos, result)
        });

        handles.push(handle);
    }

    // Wait for all download+extract tasks
    let download_results = futures::future::join_all(handles).await;

    // Collect successful downloads into a map: order_position -> archive path
    let mut pre_downloaded: HashMap<usize, PathBuf> = HashMap::new();
    let mut dl_downloaded = 0usize;
    let mut dl_cached = 0usize;
    let mut dl_failed_count = 0usize;
    let dl_skipped = total_mods - total_downloads; // browse/manual/bundled/non-premium/already-installed

    // Track which downloads failed so we can retry them as a batch
    let mut failed_entries: Vec<(usize, usize)> = Vec::new(); // (order_pos, mod_idx)

    for join_result in download_results {
        match join_result {
            Ok((order_pos, Ok(dl))) => {
                if dl.cached {
                    dl_cached += 1;
                } else {
                    dl_downloaded += 1;
                }
                pre_downloaded.insert(order_pos, dl.archive_path);
            }
            Ok((order_pos, Err(e))) => {
                // Find the mod_idx for this order_pos
                if let Some(&(_, mod_idx)) = downloadable.iter().find(|&&(op, _)| op == order_pos) {
                    // Only retry transient errors
                    if is_transient_collection_error(&e) {
                        failed_entries.push((order_pos, mod_idx));
                    } else {
                        dl_failed_count += 1;
                    }
                } else {
                    dl_failed_count += 1;
                }
            }
            Err(join_err) => {
                log::error!("Download task panicked: {}", join_err);
                dl_failed_count += 1;
            }
        }
    }

    // ---------------------------------------------------------------
    // Retry pass: re-attempt failed transient downloads sequentially
    // ---------------------------------------------------------------
    // If any downloads failed with transient errors despite per-mod retries,
    // wait a bit and try them again.  CDN/API hiccups often resolve within
    // 15-30 seconds, so a second wave of attempts frequently succeeds.
    if !failed_entries.is_empty() && !is_cancelled() {
        let retry_count = failed_entries.len();
        log::info!(
            "Retrying {} failed downloads after 10s cooldown",
            retry_count
        );
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::DownloadRetryStarted { count: retry_count },
        );

        tokio::time::sleep(std::time::Duration::from_secs(10)).await;

        for (order_pos, mod_idx) in failed_entries {
            if is_cancelled() {
                dl_failed_count += 1;
                continue;
            }

            let entry = &manifest.mods[mod_idx];
            log::info!("Retry-pass: re-attempting download for '{}'", entry.name);

            let result = download_mod_archive(
                app,
                db,
                queue,
                entry,
                order_pos,
                game_slug,
                &download_dir,
                &auth_method,
                &manifest.name,
                game_id,
                bottle_name,
            )
            .await;

            match result {
                Ok(dl) => {
                    log::info!("Retry-pass succeeded for '{}'", entry.name);
                    if dl.cached {
                        dl_cached += 1;
                    } else {
                        dl_downloaded += 1;
                    }
                    pre_downloaded.insert(order_pos, dl.archive_path.clone());
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadModCompleted {
                            mod_index: order_pos,
                            mod_name: entry.name.clone(),
                            cached: dl.cached,
                        },
                    );

                    // Inline extraction for retried downloads
                    if needs_extraction_set.contains(&order_pos) && !is_cancelled() {
                        let archive = dl.archive_path.clone();
                        // Use actual file size on disk (more accurate than manifest file_size)
                        let arc_size = std::fs::metadata(&archive)
                            .map(|m| m.len())
                            .unwrap_or_else(|_| entry.source.file_size.unwrap_or(0));
                        let mod_name_ext = entry.name.clone();

                        let _ = app.emit(
                            INSTALL_PROGRESS_EVENT,
                            InstallProgress::StagingModStarted {
                                mod_index: order_pos,
                                mod_name: mod_name_ext.clone(),
                                archive_size: arc_size,
                            },
                        );

                        let estimated_total = arc_size.saturating_mul(3);
                        // Avoid /tmp on Linux (tmpfs OOM on multi-GB paks).
                        let temp_dir = unique_extract_dir(&extraction_temp_base, order_pos);

                        let poller_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let poller_stop_c = poller_stop.clone();
                        let poll_dir = temp_dir.clone();
                        let app_poll = app.clone();
                        let poller_handle = tokio::spawn(async move {
                            let mut prev_bytes = 0u64;
                            loop {
                                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                                if poller_stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                                    break;
                                }
                                let bytes = crate::disk_budget::dir_size(&poll_dir);
                                if bytes != prev_bytes {
                                    let _ = app_poll.emit(
                                        INSTALL_PROGRESS_EVENT,
                                        InstallProgress::StagingProgress {
                                            mod_index: order_pos,
                                            files_done: 0,
                                            files_total: 0,
                                            bytes_done: bytes,
                                            bytes_total: estimated_total,
                                        },
                                    );
                                    prev_bytes = bytes;
                                }
                            }
                        });

                        let extract_start = std::time::Instant::now();
                        let ext_result =
                            extract_cancellable(archive.clone(), temp_dir.clone(), true).await;

                        poller_stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        poller_handle.abort();

                        match ext_result {
                            Ok(dir) => {
                                let duration_ms = extract_start.elapsed().as_millis() as u64;
                                let extracted_size: u64 = walkdir::WalkDir::new(&dir)
                                    .into_iter()
                                    .filter_map(|e| e.ok())
                                    .filter(|e| e.file_type().is_file())
                                    .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
                                    .sum();
                                let _ = app.emit(
                                    INSTALL_PROGRESS_EVENT,
                                    InstallProgress::StagingModCompleted {
                                        mod_index: order_pos,
                                        mod_name: mod_name_ext,
                                        extracted_size,
                                        duration_ms,
                                    },
                                );
                                extracted_map
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(order_pos, dir);
                            }
                            Err(failure) => {
                                log::warn!(
                                    "Retry extraction failed for mod {}: {}",
                                    order_pos,
                                    failure
                                );
                                let _ = app.emit(
                                    INSTALL_PROGRESS_EVENT,
                                    InstallProgress::StagingModFailed {
                                        mod_index: order_pos,
                                        mod_name: mod_name_ext,
                                        error: failure.to_string(),
                                    },
                                );
                            }
                        }

                        extraction_done
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(order_pos);
                        extraction_notify.notify_waiters();
                    }
                }
                Err(e) => {
                    log::warn!("Retry-pass failed for '{}': {:?}", entry.name, e);
                    dl_failed_count += 1;
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadModFailed {
                            mod_index: order_pos,
                            mod_name: entry.name.clone(),
                            error: format!("{:?}", e),
                        },
                    );
                    // Mark extraction done for failed retries so install loop doesn't hang
                    extraction_done
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(order_pos);
                    extraction_notify.notify_waiters();
                }
            }
        }
    }

    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::AllDownloadsCompleted {
            downloaded: dl_downloaded,
            cached: dl_cached,
            failed: dl_failed_count,
            skipped: dl_skipped,
        },
    );

    // Check for cancellation before install phase
    if is_cancelled() {
        log::info!("Collection install cancelled before install phase");
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::CollectionCompleted {
                installed: 0,
                skipped: total_mods,
                failed: 0,
            },
        );
        return Ok(CollectionInstallResult {
            installed: 0,
            already_installed: 0,
            skipped: total_mods,
            failed: 0,
            details,
        });
    }

    // ---------------------------------------------------------------
    // Phase 2: Sequential Install (overlaps with ongoing extractions)
    // ---------------------------------------------------------------
    // Install starts immediately — the loop waits only for each
    // individual mod's extraction, not all of them.
    let mut temp_guard = TempDirGuard::new();
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::InstallPhaseStarted { total_mods },
    );

    // Inject bundled mod archives from the collection bundle into pre_downloaded
    // so they are available as pre-downloaded files during install.
    for (i, &mod_idx) in install_order.iter().enumerate() {
        let mod_entry = &manifest.mods[mod_idx];
        if mod_entry.source.source_type == "bundle" || mod_entry.source.source_type == "bundled" {
            if let Some(bundled_path) = manifest.bundled_files.get(&mod_entry.name) {
                if bundled_path.exists() {
                    pre_downloaded.insert(i, bundled_path.clone());
                    log::info!(
                        "Bundled mod '{}' mapped to pre-downloaded: {}",
                        mod_entry.name,
                        bundled_path.display()
                    );
                }
            }
        }
    }

    // Deduplicate mod names: when multiple collection entries share the same
    // name (common when a NexusMods mod page has multiple files), build a
    // mapping of mod_idx → display name with suffixes to distinguish them.
    let deduped_names: std::collections::HashMap<usize, String> = {
        let mut name_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for &mod_idx in &install_order {
            let name = &manifest.mods[mod_idx].name;
            *name_counts.entry(name.clone()).or_insert(0) += 1;
        }
        let mut result = std::collections::HashMap::new();
        let mut name_seen: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for &mod_idx in &install_order {
            let entry = &manifest.mods[mod_idx];
            let count = name_counts.get(&entry.name).copied().unwrap_or(1);
            if count > 1 {
                let seen = name_seen.entry(entry.name.clone()).or_insert(0);
                *seen += 1;
                let suffix = if let Some(fid) = entry.source.file_id {
                    format!(" (file {})", fid)
                } else {
                    format!(" ({})", seen)
                };
                result.insert(mod_idx, format!("{}{}", entry.name, suffix));
            }
        }
        result
    };

    // Deferred mods whose extraction wasn't done yet during the first pass.
    // After pass 1 completes, these are retried (extractions will be done by then).
    let mut deferred: Vec<(usize, usize)> = Vec::new(); // (order_pos, mod_idx)

    for (i, &mod_idx) in install_order.iter().enumerate() {
        // Check for cancellation at the top of each iteration
        if is_cancelled() {
            log::info!(
                "Collection install cancelled by user at mod {}/{}",
                i,
                total_mods
            );
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::CollectionCompleted {
                    installed,
                    skipped: skipped + (total_mods - i - installed - already_installed - failed),
                    failed,
                },
            );
            return Ok(CollectionInstallResult {
                installed,
                already_installed,
                skipped: skipped + (total_mods - i - installed - already_installed - failed),
                failed,
                details,
            });
        }

        let mod_entry = &manifest.mods[mod_idx];
        let mod_name = &mod_entry.name;

        // Check if this mod was already completed in a previous run (resume)
        if let Some(prev_status) = completed_statuses.get(&i) {
            match prev_status.as_str() {
                "installed" | "already_installed" | "skipped" | "user_action" => {
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::ModCompleted {
                            mod_index: i,
                            mod_name: mod_name.clone(),
                            mod_id: 0,
                            deployed_size: 0,
                            duration_ms: 0,
                        },
                    );
                    match prev_status.as_str() {
                        "installed" | "already_installed" => already_installed += 1,
                        "skipped" | "user_action" => skipped += 1,
                        _ => {}
                    }
                    details.push(ModInstallDetail {
                        name: mod_name.clone(),
                        status: prev_status.clone(),
                        error: None,
                        url: None,
                        instructions: None,
                    });
                    continue;
                }
                _ => {
                    // "failed" or "pending" — retry this mod
                }
            }
        }

        // Skip mods still extracting — defer to pass 2 so we don't stall
        // the entire install pipeline waiting for a few slow archives.
        if needs_extraction_set.contains(&i) {
            let is_done = extraction_done
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&i);
            if !is_done {
                log::info!(
                    "Deferring install of '{}' — extraction not done yet",
                    mod_name
                );
                deferred.push((i, mod_idx));
                continue;
            }
        }

        // Emit: mod started
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::ModStarted {
                mod_index: i,
                total_mods,
                mod_name: mod_name.clone(),
            },
        );

        // Check if this mod is already installed — query DB live to catch mods
        // installed earlier in this same run (existing_mods is a stale snapshot).
        // When file_id is specified, require it to match too — same NM mod can
        // have multiple files (e.g. INI config + DLL).
        let current_mods = db.list_mods(game_id, bottle_name).unwrap_or_default();
        log::info!(
            "[checkpoint] Processing '{}' [{}]: source_type={}, mod_id={:?}, file_id={:?}, has_choices={}",
            mod_name, i, mod_entry.source.source_type, mod_entry.source.mod_id,
            mod_entry.source.file_id, mod_entry.choices.is_some()
        );
        let is_already = current_mods.iter().any(|m| {
            if let Some(nexus_id) = mod_entry.source.mod_id {
                if m.nexus_mod_id == Some(nexus_id)
                    && (mod_entry.source.file_id.is_none()
                        || m.nexus_file_id == mod_entry.source.file_id)
                {
                    log::info!(
                        "[checkpoint] '{}' matched existing '{}' by mod_id={} file_id={:?}",
                        mod_name,
                        m.name,
                        nexus_id,
                        m.nexus_file_id
                    );
                    return true;
                }
            }
            if let Some(file_id) = mod_entry.source.file_id {
                if m.nexus_file_id == Some(file_id) {
                    return true;
                }
            }
            if mod_entry.source.mod_id.is_none() && mod_entry.source.file_id.is_none() {
                return m.name.eq_ignore_ascii_case(mod_name);
            }
            false
        });

        if is_already {
            // Tag the existing mod with this collection name so delete-collection
            // can find and remove it later (handles mods from previous cancelled installs
            // that may not have been tagged).
            if let Some(existing) = current_mods.iter().find(|m| {
                if let Some(nexus_id) = mod_entry.source.mod_id {
                    if m.nexus_mod_id == Some(nexus_id)
                        && (mod_entry.source.file_id.is_none()
                            || m.nexus_file_id == mod_entry.source.file_id)
                    {
                        return true;
                    }
                }
                if let Some(file_id) = mod_entry.source.file_id {
                    if m.nexus_file_id == Some(file_id) {
                        return true;
                    }
                }
                if mod_entry.source.mod_id.is_none() && mod_entry.source.file_id.is_none() {
                    return m.name.eq_ignore_ascii_case(mod_name);
                }
                false
            }) {
                let _ = db.set_collection_name(existing.id, &manifest.name);
                if mod_entry.optional {
                    let _ = db.set_collection_optional(existing.id, true);
                }
            }

            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::ModCompleted {
                    mod_index: i,
                    mod_name: mod_name.clone(),
                    mod_id: 0,
                    deployed_size: 0,
                    duration_ms: 0,
                },
            );
            already_installed += 1;
            let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "already_installed");
            details.push(ModInstallDetail {
                name: mod_name.clone(),
                status: "already_installed".to_string(),
                error: None,
                url: None,
                instructions: None,
            });
            continue;
        }

        // Look up pre-downloaded archive for this position
        let pre_dl = pre_downloaded.get(&i).map(|p| p.as_path());

        // Wait for this mod's extraction if it's in the extraction pipeline.
        // This blocks only until THIS mod is ready, not all of them.
        let pre_ext = if needs_extraction_set.contains(&i) {
            // Wait for extraction (success or failure) — or cancellation,
            // which the next iteration's top-of-loop check reports.
            if !wait_for_extraction(&extraction_done, &extraction_notify, i, &INSTALL_CANCEL).await
            {
                continue;
            }
            // Take the extracted dir if extraction succeeded
            let dir = extracted_map
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&i);
            if let Some(ref d) = dir {
                temp_guard.track(d.clone());
            }
            dir
        } else {
            None
        };
        if let Some(ref dir) = pre_ext {
            temp_guard.untrack(dir);
        }

        let install_start = std::time::Instant::now();
        let result = install_single_mod(
            app,
            db,
            queue,
            mod_entry,
            i,
            game_id,
            bottle_name,
            game_slug,
            &data_dir,
            &game_path,
            &download_dir,
            &auth_method,
            is_premium,
            &manifest.name,
            pre_dl,
            pre_ext,
        )
        .await;

        match result {
            Ok((mod_id, deployed_size)) => {
                let install_duration_ms = install_start.elapsed().as_millis() as u64;
                // Tag this mod with the collection name and optional status
                let _ = db.set_collection_name(mod_id, &manifest.name);
                if mod_entry.optional {
                    let _ = db.set_collection_optional(mod_id, true);
                }

                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::ModCompleted {
                        mod_index: i,
                        mod_name: mod_name.clone(),
                        mod_id,
                        deployed_size,
                        duration_ms: install_duration_ms,
                    },
                );
                installed += 1;
                let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "installed");
                details.push(ModInstallDetail {
                    name: mod_name.clone(),
                    status: "installed".to_string(),
                    error: None,
                    url: None,
                    instructions: None,
                });
            }
            Err(InstallError::UserAction {
                action,
                url,
                instructions,
            }) => {
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::UserActionRequired {
                        mod_index: i,
                        mod_name: mod_name.clone(),
                        action: action.clone(),
                        url: url.clone(),
                        instructions: instructions.clone(),
                    },
                );
                skipped += 1;
                let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "user_action");
                details.push(ModInstallDetail {
                    name: mod_name.clone(),
                    status: "user_action".to_string(),
                    error: Some(action),
                    url,
                    instructions,
                });
            }
            Err(InstallError::Failed(error)) => {
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::ModFailed {
                        mod_index: i,
                        mod_name: mod_name.clone(),
                        error: error.clone(),
                    },
                );
                failed += 1;
                let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "failed");
                details.push(ModInstallDetail {
                    name: mod_name.clone(),
                    status: "failed".to_string(),
                    error: Some(error),
                    url: None,
                    instructions: None,
                });
            }
        }
    }

    // ---------------------------------------------------------------
    // Pass 2: install deferred mods (extraction should be done now)
    // ---------------------------------------------------------------
    if !deferred.is_empty() && !is_cancelled() {
        log::info!(
            "Pass 2: installing {} deferred mods whose extractions were slow",
            deferred.len()
        );
        for (i, mod_idx) in deferred {
            if is_cancelled() {
                break;
            }

            let mod_entry = &manifest.mods[mod_idx];
            let mod_name = &mod_entry.name;

            // Wait for extraction to complete (it should be done by now, but be safe)
            let pre_ext = if needs_extraction_set.contains(&i) {
                if !wait_for_extraction(&extraction_done, &extraction_notify, i, &INSTALL_CANCEL)
                    .await
                {
                    break; // cancelled
                }
                let dir = extracted_map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&i);
                if let Some(ref d) = dir {
                    temp_guard.track(d.clone());
                }
                dir
            } else {
                None
            };
            if let Some(ref dir) = pre_ext {
                temp_guard.untrack(dir);
            }

            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::ModStarted {
                    mod_index: i,
                    total_mods,
                    mod_name: mod_name.clone(),
                },
            );

            // Check already-installed (live DB query).
            // Require file_id match when specified — same mod can have multiple files.
            let current_mods = db.list_mods(game_id, bottle_name).unwrap_or_default();
            log::info!(
                "[install] Processing '{}' [{}]: source_type={}, mod_id={:?}, file_id={:?}, has_choices={}, pre_dl={}, pre_ext={}",
                mod_name, i, mod_entry.source.source_type, mod_entry.source.mod_id,
                mod_entry.source.file_id, mod_entry.choices.is_some(),
                pre_downloaded.contains_key(&i), extracted_map.lock().map(|m| m.contains_key(&i)).unwrap_or(false)
            );
            let is_already = current_mods.iter().any(|m| {
                if let Some(nexus_id) = mod_entry.source.mod_id {
                    if m.nexus_mod_id == Some(nexus_id)
                        && (mod_entry.source.file_id.is_none()
                            || m.nexus_file_id == mod_entry.source.file_id)
                    {
                        log::info!(
                            "[install] '{}' matched existing '{}' by mod_id={} file_id={:?}",
                            mod_name,
                            m.name,
                            nexus_id,
                            m.nexus_file_id
                        );
                        return true;
                    }
                }
                if let Some(file_id) = mod_entry.source.file_id {
                    if m.nexus_file_id == Some(file_id) {
                        log::info!(
                            "[install] '{}' matched existing '{}' by file_id={}",
                            mod_name,
                            m.name,
                            file_id
                        );
                        return true;
                    }
                }
                if mod_entry.source.mod_id.is_none()
                    && mod_entry.source.file_id.is_none()
                    && m.name.eq_ignore_ascii_case(mod_name)
                {
                    log::info!(
                        "[install] '{}' matched existing '{}' by name (no nexus IDs)",
                        mod_name,
                        m.name
                    );
                    return true;
                }
                false
            });

            if is_already {
                log::info!("[install] SKIPPING '{}' — already installed", mod_name);
                if let Some(existing) = current_mods.iter().find(|m| {
                    if let Some(nexus_id) = mod_entry.source.mod_id {
                        if m.nexus_mod_id == Some(nexus_id)
                            && (mod_entry.source.file_id.is_none()
                                || m.nexus_file_id == mod_entry.source.file_id)
                        {
                            return true;
                        }
                    }
                    if let Some(file_id) = mod_entry.source.file_id {
                        if m.nexus_file_id == Some(file_id) {
                            return true;
                        }
                    }
                    if mod_entry.source.mod_id.is_none() && mod_entry.source.file_id.is_none() {
                        return m.name.eq_ignore_ascii_case(mod_name);
                    }
                    false
                }) {
                    let _ = db.set_collection_name(existing.id, &manifest.name);
                    if mod_entry.optional {
                        let _ = db.set_collection_optional(existing.id, true);
                    }
                    mod_index_to_id.insert(mod_idx, existing.id);
                }
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::ModCompleted {
                        mod_index: i,
                        mod_name: mod_name.clone(),
                        mod_id: 0,
                        deployed_size: 0,
                        duration_ms: 0,
                    },
                );
                already_installed += 1;
                let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "already_installed");
                details.push(ModInstallDetail {
                    name: mod_name.clone(),
                    status: "already_installed".to_string(),
                    error: None,
                    url: None,
                    instructions: None,
                });
                continue;
            }

            let pre_dl = pre_downloaded.get(&i).map(|p| p.as_path());
            let install_start = std::time::Instant::now();
            let result = install_single_mod(
                app,
                db,
                queue,
                mod_entry,
                i,
                game_id,
                bottle_name,
                game_slug,
                &data_dir,
                &game_path,
                &download_dir,
                &auth_method,
                is_premium,
                &manifest.name,
                pre_dl,
                pre_ext,
            )
            .await;

            match result {
                Ok((mod_id, deployed_size)) => {
                    mod_index_to_id.insert(mod_idx, mod_id);
                    let install_duration_ms = install_start.elapsed().as_millis() as u64;
                    let _ = db.set_collection_name(mod_id, &manifest.name);
                    if mod_entry.optional {
                        let _ = db.set_collection_optional(mod_id, true);
                    }
                    // Apply deduped name if this mod had a duplicate name
                    let display_name = if let Some(deduped) = deduped_names.get(&mod_idx) {
                        if let Ok(conn) = db.conn() {
                            let _ = conn.execute(
                                "UPDATE installed_mods SET name = ?1 WHERE id = ?2",
                                rusqlite::params![deduped, mod_id],
                            );
                        }
                        deduped.clone()
                    } else {
                        mod_name.clone()
                    };
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::ModCompleted {
                            mod_index: i,
                            mod_name: display_name,
                            mod_id,
                            deployed_size,
                            duration_ms: install_duration_ms,
                        },
                    );
                    installed += 1;
                    let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "installed");
                    details.push(ModInstallDetail {
                        name: mod_name.clone(),
                        status: "installed".to_string(),
                        error: None,
                        url: None,
                        instructions: None,
                    });
                }
                Err(InstallError::UserAction {
                    action,
                    url,
                    instructions,
                }) => {
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::UserActionRequired {
                            mod_index: i,
                            mod_name: mod_name.clone(),
                            action: action.clone(),
                            url: url.clone(),
                            instructions: instructions.clone(),
                        },
                    );
                    skipped += 1;
                    let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "user_action");
                    details.push(ModInstallDetail {
                        name: mod_name.clone(),
                        status: "user_action".to_string(),
                        error: Some(action),
                        url,
                        instructions,
                    });
                }
                Err(InstallError::Failed(error)) => {
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::ModFailed {
                            mod_index: i,
                            mod_name: mod_name.clone(),
                            error: error.clone(),
                        },
                    );
                    failed += 1;
                    let _ = db.update_checkpoint_mod_status(checkpoint_id, i, "failed");
                    details.push(ModInstallDetail {
                        name: mod_name.clone(),
                        status: "failed".to_string(),
                        error: Some(error),
                        url: None,
                        instructions: None,
                    });
                }
            }
        }
    }

    // Clean up any remaining pre-extracted temp dirs (for skipped/failed mods).
    // The TempDirGuard also handles this on drop, but explicit cleanup is clearer.
    {
        let remaining = extracted_map.lock().unwrap_or_else(|e| e.into_inner());
        for dir in remaining.values() {
            temp_guard.untrack(dir);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // Tear down the extraction scratch parent itself (best-effort). Only
    // removes if empty, so any per-mod directories still in use by the
    // active install (already cleaned above) are preserved against races.
    let _ = std::fs::remove_dir(extraction_temp_base.as_path());

    // Apply plugin load order from manifest (works for any game with plugin support)
    if !manifest.plugins.is_empty() {
        let has_plugin_support = games::with_plugin(game_id, |plugin| {
            plugin.get_plugins_file(Path::new(&game.game_path), &bottle)
        })
        .flatten()
        .is_some();

        if has_plugin_support {
            apply_collection_plugin_order(&manifest.plugins, game, &bottle);
        }
    }

    // Sync plugins for games that support them
    {
        let game_path = Path::new(&game.game_path);
        let plugins_file = games::with_plugin(game_id, |plugin| {
            plugin.get_plugins_file(game_path, &bottle)
        })
        .flatten();

        if let Some(pf) = plugins_file {
            let loadorder_file = pf
                .parent()
                .map(|p| p.join("loadorder.txt"))
                .unwrap_or_else(|| pf.with_file_name("loadorder.txt"));
            let implicit = plugins::skyrim_plugins::implicit_plugins_for_game(game_id);
            let _ = plugins::skyrim_plugins::sync_plugins(
                Path::new(&game.data_dir),
                &pf,
                &loadorder_file,
                implicit,
            );
        }
    }

    // Save collection metadata for My Collections view + diff system
    let manifest_json = serde_json::to_string(&manifest).ok();
    let _ = db.save_collection_metadata(&database::CollectionMetadata {
        id: 0,
        collection_name: manifest.name.clone(),
        game_id: game_id.to_string(),
        bottle_name: bottle_name.to_string(),
        slug: manifest.slug.clone(),
        author: Some(manifest.author.clone()),
        description: Some(manifest.description.clone()),
        game_domain: Some(manifest.game_domain.clone()),
        image_url: manifest.image_url.clone(),
        installed_revision: manifest.revision,
        total_mods: Some(manifest.mods.len()),
        installed_at: chrono::Utc::now().to_rfc3339(),
        manifest_json,
    });

    // Auto-create a profile snapshot for the installed collection
    let profile_name = format!("{} (auto)", manifest.name);
    if let Ok(profile_id) = profiles::create_profile(db, game_id, bottle_name, &profile_name) {
        // Try to find plugins file for snapshot (any game with plugin support)
        let plugins_file = {
            let snapshot_bottle = bottles::detect_bottles()
                .into_iter()
                .find(|b| b.name == bottle_name);
            snapshot_bottle.and_then(|b| {
                games::with_plugin(game_id, |plugin| {
                    plugin.get_plugins_file(Path::new(&game.game_path), &b)
                })
                .flatten()
            })
        };
        let _ = profiles::snapshot_current_state(
            db,
            profile_id,
            game_id,
            bottle_name,
            plugins_file.as_deref(),
        );
        log::info!("Auto-created profile '{}' for collection", profile_name);
    }

    // Post-install deployment verification
    let manifest_count = db
        .get_deployment_manifest(game_id, bottle_name)
        .map(|m| m.len())
        .unwrap_or(0);
    if installed > 0 && manifest_count == 0 {
        log::error!(
            "DEPLOYMENT BUG: {} mods installed but deployment manifest is empty! \
             Mods are staged but not linked to the game directory. \
             data_dir={}, staging_root={}",
            installed,
            data_dir.display(),
            staging::staging_base_dir(game_id, bottle_name).display(),
        );
        // Try an emergency redeploy to fix the situation
        log::info!(
            "Attempting emergency redeploy for {}/{}",
            game_id,
            bottle_name
        );
        match deployer::redeploy_all(db, game_id, bottle_name, &data_dir, &game_path) {
            Ok(result) => {
                log::info!(
                    "Emergency redeploy succeeded: {} files deployed",
                    result.deployed_count
                );
            }
            Err(e) => {
                log::error!("Emergency redeploy failed: {}", e);
            }
        }
    } else {
        log::info!(
            "Post-install check: {} mods installed, {} deployment manifest entries",
            installed,
            manifest_count
        );
    }

    // Auto-resolve file conflicts using heuristics (collection priority order,
    // identical-content detection, patch naming, etc.) so the user doesn't see
    // hundreds of unresolved conflicts after a one-click collection install.
    match db.find_all_conflicts(game_id, bottle_name) {
        Ok(conflicts) if !conflicts.is_empty() => {
            let mods = db.list_mods(game_id, bottle_name).unwrap_or_default();
            let mod_ids: Vec<i64> = conflicts
                .iter()
                .flat_map(|c| c.mods.iter().map(|m| m.mod_id))
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            let file_hashes = db.get_file_hashes_bulk(&mod_ids).unwrap_or_default();
            let (suggestions, _) =
                conflict_resolver::analyze_conflicts(&conflicts, &mods, None, &file_hashes);
            match conflict_resolver::apply_suggestions(db, game_id, bottle_name, &suggestions) {
                Ok(result) => {
                    // Record resolved conflicts so they don't show in the UI
                    for suggestion in &suggestions {
                        let winner = match suggestion.status {
                            conflict_resolver::ConflictStatus::AuthorResolved
                            | conflict_resolver::ConflictStatus::IdenticalContent => {
                                suggestion.current_winner_id
                            }
                            conflict_resolver::ConflictStatus::Suggested => {
                                suggestion.suggested_winner_id
                            }
                            conflict_resolver::ConflictStatus::Manual => continue,
                        };
                        for m in &suggestion.mods {
                            if m.mod_id != winner {
                                let _ =
                                    db.add_conflict_rule(game_id, bottle_name, winner, m.mod_id);
                            }
                        }
                    }
                    log::info!(
                        "Auto-resolved conflicts: {} total, {} author, {} suggested, {} identical, {} manual, {} priorities changed",
                        result.total_conflicts,
                        result.author_resolved,
                        result.auto_suggested,
                        result.identical_content,
                        result.manual_needed,
                        result.priorities_changed,
                    );
                    // Redeploy if priorities changed
                    if result.priorities_changed > 0 {
                        let _ =
                            deployer::redeploy_all(db, game_id, bottle_name, &data_dir, &game_path);
                    }
                }
                Err(e) => {
                    log::warn!("Auto-conflict resolution failed: {}", e);
                }
            }
        }
        _ => {}
    }

    // SKSE plugin version compatibility auto-fix
    // After all mods are deployed and conflicts resolved, check if any SKSE plugin
    // DLLs are incompatible with the game version and swap them for compatible
    // alternatives from other installed mods' staging directories.
    if game_id == "skyrimse" {
        let skse_fixes =
            skse::fix_skse_plugin_conflicts(db, game_id, bottle_name, &data_dir, &game_path);
        if skse_fixes > 0 {
            log::info!(
                "SKSE plugin fix: swapped {} incompatible DLL(s) for compatible alternatives",
                skse_fixes
            );
        }
    }

    // Undo the retired SSE Engine Fixes for Wine integration (stock Engine
    // Fixes works under Wine), then disable Wine-incompatible SKSE plugins
    // (CrashLogger, etc.). Same steps as launch and redeploy.
    if game_id == "skyrimse" {
        let migration =
            skse::migrate_from_engine_fixes_wine(db, game_id, bottle_name, &data_dir, &game_path);
        for msg in migration.into_messages() {
            log::info!("Engine Fixes: {}", msg);
        }

        let wine_disabled =
            skse::disable_wine_incompatible_plugins(&data_dir, db, game_id, bottle_name);
        for (name, reason) in &wine_disabled {
            log::info!("Wine compat: disabled {} — {}", name, reason);
        }
    }

    // Hogwarts Legacy post-install: PakChunk conflict detection + UE4SS auto-deploy
    if game_id == "hogwartslegacy" {
        use crate::plugins::hogwarts_legacy;

        // PakChunk conflict scan
        let conflicts = hogwarts_legacy::scan_pakchunk_conflicts(&data_dir);
        if !conflicts.is_empty() {
            log::warn!(
                "HL post-install: {} pakchunk conflict(s) detected",
                conflicts.len()
            );
            for c in &conflicts {
                log::warn!("  Chunk {}: {:?}", c.chunk_number, c.files);
            }
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::HlPakChunkWarning {
                    conflicts: conflicts.clone(),
                },
            );
        }

        // Auto-merge PhoenixShipData.sqlite from conflicting PAK mods
        {
            use crate::plugins::hl_merger;
            let paks_with_sqlite = hl_merger::find_paks_with_sqlite(&data_dir);
            if paks_with_sqlite.len() > 1 {
                log::info!(
                    "HL post-install: {} PAKs contain SQLite — auto-merging",
                    paks_with_sqlite.len()
                );
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::StepChanged {
                        mod_index: total_mods,
                        step: "hl_merge".to_string(),
                        detail: Some(format!(
                            "Merging {} mod databases...",
                            paks_with_sqlite.len()
                        )),
                    },
                );
                match hl_merger::merge_databases(&paks_with_sqlite, &data_dir) {
                    Ok(result) => {
                        log::info!(
                            "HL post-install: merged {} PAKs ({} rows across {} tables) → {}",
                            result.merged_paks,
                            result.rows_merged,
                            result.tables_modified,
                            result.output_file,
                        );
                        let _ = app.emit(
                            INSTALL_PROGRESS_EVENT,
                            InstallProgress::HlMergeCompleted {
                                merged_paks: result.merged_paks,
                                output_file: result.output_file,
                            },
                        );
                    }
                    Err(e) => {
                        log::warn!("HL post-install: auto-merge failed: {}", e);
                    }
                }
            } else if paks_with_sqlite.len() == 1 {
                log::info!("HL post-install: only 1 PAK contains SQLite — no merge needed");
            }
        }

        // UE4SS auto-deploy if Lua/Logic mods are present
        // Check installed files for Lua mod patterns (Scripts/main.lua) or
        // Logic mod patterns (.logicmod, LogicMods/)
        let has_lua_or_logic = db
            .list_mods(game_id, bottle_name)
            .unwrap_or_default()
            .iter()
            .filter(|m| m.collection_name.as_deref() == Some(&manifest.name))
            .any(|m| {
                m.installed_files.iter().any(|f| {
                    let fl = f.to_lowercase();
                    fl.contains("scripts/main.lua")
                        || fl.contains("logicmods/")
                        || fl.ends_with(".logicmod")
                        || fl.ends_with(".ue4sslogicmod")
                })
            });
        if has_lua_or_logic && !hogwarts_legacy::is_ue4ss_installed(&game_path) {
            log::info!("HL post-install: Lua/Logic mods detected but UE4SS missing — auto-installing");
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::StepChanged {
                    mod_index: total_mods,
                    step: "ue4ss_deploy".to_string(),
                    detail: Some("Installing RE-UE4SS framework...".to_string()),
                },
            );
            // UE4SS must be deployed to the exe directory (Phoenix/Binaries/Win64).
            // install_tool extracts to a Tools/ subdirectory, so we install using
            // the exe dir as base and then copy the DLLs up to Win64/.
            //
            // CRITICAL: UE4SS must NEVER be placed under Paks/ — the game scans
            // Paks/ subdirectories and loads any DLLs it finds, causing crashes.
            // A previous version incorrectly used data_dir (Paks/~mods) as the
            // base, creating Paks/Tools/ue4ss/. Clean up if present.
            let toxic_tools = data_dir.parent().unwrap_or(&data_dir).join("Tools");
            if toxic_tools.exists() && toxic_tools.to_string_lossy().to_lowercase().contains("paks") {
                log::warn!(
                    "HL: removing toxic Tools/ directory under Paks/: {}",
                    toxic_tools.display()
                );
                let _ = std::fs::remove_dir_all(&toxic_tools);
            }
            let win64_dir = game_path.join("Phoenix").join("Binaries").join("Win64");
            match crate::mod_tools::install_tool("ue4ss", &win64_dir, app).await {
                Ok(installed_path) => {
                    // Copy UE4SS files from the tool subdir to Win64/ where the
                    // game actually loads them from.
                    let tool_dir = std::path::Path::new(&installed_path)
                        .parent()
                        .unwrap_or(std::path::Path::new(&installed_path));
                    if tool_dir != win64_dir {
                        // Only copy essential UE4SS runtime files to Win64.
                        // Skip: .version (version marker), Changelog.md, README.md
                        let ue4ss_essential = ["dwmapi.dll", "ue4ss.dll", "ue4ss-settings.ini"];
                        if let Ok(entries) = std::fs::read_dir(tool_dir) {
                            for entry in entries.flatten() {
                                let src = entry.path();
                                let name_lower = entry.file_name().to_string_lossy().to_lowercase();
                                if src.is_file() {
                                    // Only copy DLLs and settings
                                    if ue4ss_essential.iter().any(|e| name_lower == *e) {
                                        let dest = win64_dir.join(entry.file_name());
                                        if let Err(e) = std::fs::copy(&src, &dest) {
                                            log::warn!(
                                                "HL post-install: failed to copy UE4SS file {} to Win64: {}",
                                                src.display(), e
                                            );
                                        }
                                    }
                                } else if src.is_dir() && name_lower == "mods" {
                                    // Copy Mods/ directory (UE4SS built-in mods)
                                    let dest_dir = win64_dir.join(entry.file_name());
                                    if !dest_dir.exists() {
                                        let _ = crate::skse::copy_dir_recursive(&src, &dest_dir);
                                    }
                                }
                            }
                        }
                    }
                    log::info!("HL post-install: UE4SS deployed to {}", win64_dir.display());
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::HlUe4ssDeployed {
                            version: "latest".to_string(),
                        },
                    );
                }
                Err(e) => {
                    log::warn!("HL post-install: UE4SS install failed: {}", e);
                }
            }
            // Sync Mods.txt for Lua mods
            hogwarts_legacy::sync_mods_txt(&game_path);
        }
    }

    // Apply INI tweaks from collection bundle (if any)
    if !manifest.ini_tweaks.is_empty() {
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index: total_mods,
                step: "ini_tweaks".to_string(),
                detail: Some(format!(
                    "Applying {} INI tweaks...",
                    manifest.ini_tweaks.len()
                )),
            },
        );
        let tweak_count = apply_collection_ini_tweaks(&manifest.ini_tweaks, &bottle, game_id);
        if tweak_count > 0 {
            log::info!(
                "Applied {} INI settings from {} collection tweaks",
                tweak_count,
                manifest.ini_tweaks.len()
            );
        }
    }

    // Wire up mod dependencies from collection mod_rules
    if !manifest.mod_rules.is_empty() && !mod_index_to_id.is_empty() {
        // Build lookup tables matching collections::resolve_install_order
        let name_to_idx: HashMap<String, usize> = manifest
            .mods
            .iter()
            .enumerate()
            .map(|(i, m)| (m.name.to_lowercase(), i))
            .collect();
        let mut md5_to_idx: HashMap<String, usize> = HashMap::new();
        for (i, m) in manifest.mods.iter().enumerate() {
            if let Some(ref md5) = m.source.md5 {
                md5_to_idx.insert(md5.to_lowercase(), i);
            }
        }
        let resolve_ref = |r: &collections::ModReference| -> Option<usize> {
            if let Some(ref md5) = r.file_md5 {
                if let Some(&idx) = md5_to_idx.get(&md5.to_lowercase()) {
                    return Some(idx);
                }
            }
            if let Some(ref name) = r.logical_file_name {
                if let Some(&idx) = name_to_idx.get(&name.to_lowercase()) {
                    return Some(idx);
                }
            }
            if let Some(ref hint) = r.id_hint {
                if let Some(&idx) = name_to_idx.get(&hint.to_lowercase()) {
                    return Some(idx);
                }
            }
            if let Some(ref tag) = r.tag {
                if let Some(&idx) = name_to_idx.get(&tag.to_lowercase()) {
                    return Some(idx);
                }
            }
            None
        };

        let mut dep_count = 0usize;
        for rule in &manifest.mod_rules {
            let src_idx = resolve_ref(&rule.source);
            let dst_idx = resolve_ref(&rule.reference);
            if let (Some(s), Some(d)) = (src_idx, dst_idx) {
                if s == d {
                    continue;
                }
                let src_mod_id = mod_index_to_id.get(&s);
                let dst_mod_id = mod_index_to_id.get(&d);
                if let (Some(&src_id), Some(&dst_id)) = (src_mod_id, dst_mod_id) {
                    let relationship = match rule.rule_type.as_str() {
                        "requires" | "before" | "after" => "requires",
                        "conflicts" => "conflicts",
                        "recommends" => continue, // Don't track weak recommendations
                        _ => continue,
                    };
                    let dep_name = &manifest.mods[d].name;
                    let nexus_dep_id = manifest.mods[d].source.mod_id;
                    let _ = crate::mod_dependencies::add_dependency(
                        db,
                        game_id,
                        bottle_name,
                        src_id,
                        Some(dst_id),
                        nexus_dep_id,
                        dep_name,
                        relationship,
                    );
                    dep_count += 1;
                }
            }
        }
        if dep_count > 0 {
            log::info!(
                "Wired {} dependency relationships from collection mod_rules",
                dep_count
            );
        }
    }

    // Mark checkpoint as completed
    let _ = db.complete_checkpoint(checkpoint_id);

    // Emit collection completed summary
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::CollectionCompleted {
            installed,
            skipped,
            failed,
        },
    );

    Ok(CollectionInstallResult {
        installed,
        already_installed,
        skipped,
        failed,
        details,
    })
}

/// Post-deployment SKSE plugin compatibility fix.
/// Apply INI tweaks from a collection bundle to the game's INI files.
///
/// Each tweak is a partial INI document with `[Section]` blocks.  For each
/// section+key in the tweak, we find the matching game INI file(s) and write
/// the value using `ini_manager::set_setting`.  Returns the total number of
/// individual settings applied.
fn apply_collection_ini_tweaks(
    tweaks: &[collections::CollectionIniTweak],
    bottle: &bottles::Bottle,
    game_id: &str,
) -> usize {
    let ini_files = ini_manager::find_ini_files(bottle, game_id);
    if ini_files.is_empty() {
        log::warn!(
            "No game INI files found for '{}' in bottle '{}' — cannot apply INI tweaks",
            game_id,
            bottle.name
        );
        return 0;
    }

    let mut applied = 0usize;

    for tweak in tweaks {
        for (section, keys) in &tweak.settings {
            for (key, value) in keys {
                // Try to apply to each game INI file — set_setting handles
                // creating new sections/keys if they don't exist.
                let mut set_any = false;
                for ini_path in &ini_files {
                    match ini_manager::set_setting(ini_path, section, key, value) {
                        Ok(()) => {
                            log::debug!(
                                "INI tweak '{}': [{}] {}={} → {}",
                                tweak.name,
                                section,
                                key,
                                value,
                                ini_path.display()
                            );
                            applied += 1;
                            set_any = true;
                            // Only apply to the first matching INI file to
                            // avoid duplicating settings across INI files.
                            break;
                        }
                        Err(e) => {
                            log::debug!(
                                "INI tweak '{}': [{}] {}={} skipped for {}: {}",
                                tweak.name,
                                section,
                                key,
                                value,
                                ini_path.display(),
                                e
                            );
                        }
                    }
                }
                if !set_any {
                    log::warn!(
                        "INI tweak '{}': could not apply [{}] {}={} to any INI file",
                        tweak.name,
                        section,
                        key,
                        value
                    );
                }
            }
        }
    }

    applied
}

#[derive(Debug)]
enum InstallError {
    UserAction {
        action: String,
        url: Option<String>,
        instructions: Option<String>,
    },
    Failed(String),
}

/// Install a single mod from a collection entry.
///
/// If `pre_downloaded` is `Some`, the archive at that path is used directly
/// (skipping the download step).  Otherwise the mod is downloaded as before.
#[allow(clippy::too_many_arguments)]
async fn install_single_mod(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    game_id: &str,
    bottle_name: &str,
    game_slug: &str,
    data_dir: &Path,
    game_path: &Path,
    download_dir: &Path,
    auth_method: &oauth::AuthMethod,
    is_premium: bool,
    manifest_name: &str,
    pre_downloaded: Option<&Path>,
    pre_extracted: Option<PathBuf>,
) -> Result<(i64, u64), InstallError> {
    let source_type = mod_entry.source.source_type.as_str();

    match source_type {
        "nexus" => {
            install_nexus_mod(
                app,
                db,
                queue,
                mod_entry,
                mod_index,
                game_id,
                bottle_name,
                game_slug,
                data_dir,
                game_path,
                download_dir,
                auth_method,
                is_premium,
                manifest_name,
                pre_downloaded,
                pre_extracted,
            )
            .await
        }
        "direct" => {
            install_direct_mod(
                app,
                db,
                queue,
                mod_entry,
                mod_index,
                game_id,
                bottle_name,
                data_dir,
                game_path,
                download_dir,
                auth_method,
                manifest_name,
                pre_downloaded,
                pre_extracted,
            )
            .await
        }
        "browse" | "manual" => Err(InstallError::UserAction {
            action: format!("Manual download required for '{}'", mod_entry.name),
            url: mod_entry.source.url.clone(),
            instructions: mod_entry
                .instructions
                .clone()
                .or_else(|| mod_entry.source.instructions.clone()),
        }),
        "bundle" | "bundled" => {
            // Bundled mods are extracted from the collection .7z during bundle parsing.
            // Check if we have a pre-extracted archive for this mod.
            if let Some(bundled_path) = pre_downloaded {
                if bundled_path.exists() {
                    log::info!(
                        "Installing bundled mod '{}' from extracted archive: {}",
                        mod_entry.name,
                        bundled_path.display()
                    );
                    // Stage + deploy the bundled archive directly
                    stage_and_deploy(
                        app,
                        db,
                        bundled_path,
                        mod_entry,
                        mod_index,
                        game_id,
                        bottle_name,
                        data_dir,
                        game_path,
                        pre_extracted,
                    )
                    .await
                } else {
                    Err(InstallError::UserAction {
                        action: format!(
                            "'{}' is bundled in the collection archive but the extracted file was not found.",
                            mod_entry.name
                        ),
                        url: None,
                        instructions: Some(
                            "This mod is embedded in the collection archive. Try re-downloading the collection."
                                .to_string(),
                        ),
                    })
                }
            } else {
                Err(InstallError::UserAction {
                    action: format!(
                        "'{}' is bundled in the collection archive. Download the full collection .7z from NexusMods to include bundled mods.",
                        mod_entry.name
                    ),
                    url: None,
                    instructions: Some(
                        "This mod is embedded in the collection archive and cannot be downloaded separately."
                            .to_string(),
                    ),
                })
            }
        }
        _ => Err(InstallError::Failed(format!(
            "Unsupported source type '{}' for mod '{}'",
            source_type, mod_entry.name
        ))),
    }
}

/// Install a mod from Nexus Mods (premium only for API downloads).
///
/// When `pre_downloaded` is provided the download step is skipped entirely and
/// the archive at that path is used for staging + deployment.
#[allow(clippy::too_many_arguments)]
async fn install_nexus_mod(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    game_id: &str,
    bottle_name: &str,
    game_slug: &str,
    data_dir: &Path,
    game_path: &Path,
    download_dir: &Path,
    auth_method: &oauth::AuthMethod,
    is_premium: bool,
    manifest_name: &str,
    pre_downloaded: Option<&Path>,
    pre_extracted: Option<PathBuf>,
) -> Result<(i64, u64), InstallError> {
    let nexus_mod_id = mod_entry
        .source
        .mod_id
        .ok_or_else(|| InstallError::Failed(format!("No Nexus mod ID for '{}'", mod_entry.name)))?;

    let nexus_file_id = mod_entry.source.file_id.ok_or_else(|| {
        InstallError::Failed(format!("No Nexus file ID for '{}'", mod_entry.name))
    })?;

    if !is_premium {
        // Free users: emit user action with NexusMods URL
        let url = format!(
            "https://www.nexusmods.com/{}/mods/{}?tab=files&file_id={}",
            game_slug, nexus_mod_id, nexus_file_id
        );
        return Err(InstallError::UserAction {
            action: format!(
                "Free users must download '{}' from NexusMods website",
                mod_entry.name
            ),
            url: Some(url),
            instructions: Some("Click 'Slow Download' on the NexusMods page, then install the downloaded archive via the Mods tab.".to_string()),
        });
    }

    // If we already have a pre-downloaded archive from Phase 1, skip straight
    // to staging + deployment.
    if let Some(archive) = pre_downloaded {
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index,
                step: "pre-downloaded".to_string(),
                detail: Some(format!(
                    "Using pre-downloaded archive for '{}'",
                    mod_entry.name
                )),
            },
        );

        let (mod_id, deployed_size) = stage_and_deploy(
            app,
            db,
            archive,
            mod_entry,
            mod_index,
            game_id,
            bottle_name,
            data_dir,
            game_path,
            pre_extracted,
        )
        .await?;

        let _ = db.set_nexus_ids(mod_id, nexus_mod_id, Some(nexus_file_id));
        let nexus_url = format!(
            "https://www.nexusmods.com/{}/mods/{}",
            game_slug, nexus_mod_id
        );
        let _ = db.set_mod_source(mod_id, "nexus", Some(&nexus_url));
        return Ok((mod_id, deployed_size));
    }

    // Fallback: no pre-downloaded archive — download now (shouldn't normally
    // happen in the two-phase flow, but handles edge cases).

    // Check download registry for existing archive (dedup)
    if let Ok(Some(existing)) = db.find_download_by_nexus_ids(nexus_mod_id, nexus_file_id) {
        let path = std::path::Path::new(&existing.archive_path);
        if path.exists() {
            // Verify file size matches the registered size.
            let size_ok = if existing.file_size > 0 {
                std::fs::metadata(path)
                    .map(|m| m.len() as i64 == existing.file_size)
                    .unwrap_or(false)
            } else {
                true
            };
            if size_ok {
                log::info!(
                    "Reusing cached download for '{}' (nexus {}:{})",
                    mod_entry.name,
                    nexus_mod_id,
                    nexus_file_id
                );
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::StepChanged {
                        mod_index,
                        step: "cached".to_string(),
                        detail: Some(format!("Reusing cached download for '{}'", mod_entry.name)),
                    },
                );

                let (mod_id, deployed_size) = stage_and_deploy(
                    app,
                    db,
                    path,
                    mod_entry,
                    mod_index,
                    game_id,
                    bottle_name,
                    data_dir,
                    game_path,
                    None,
                )
                .await?;

                let _ = db.set_nexus_ids(mod_id, nexus_mod_id, Some(nexus_file_id));
                let nexus_url = format!(
                    "https://www.nexusmods.com/{}/mods/{}",
                    game_slug, nexus_mod_id
                );
                let _ = db.set_mod_source(mod_id, "nexus", Some(&nexus_url));

                // Add collection ref for the reused download
                let _ = db.add_download_collection_ref(
                    existing.id,
                    manifest_name,
                    game_id,
                    bottle_name,
                );

                return Ok((mod_id, deployed_size));
            } else {
                log::warn!(
                    "Cached download for '{}' has wrong file size, will re-download",
                    mod_entry.name
                );
            }
        } else {
            log::info!(
                "Cached file missing from disk for '{}', will re-download",
                mod_entry.name
            );
        }
    }

    let client = NexusClient::from_auth_method(auth_method)
        .map_err(|e| InstallError::Failed(format!("No NexusMods auth configured: {}", e)))?;

    // Step: get download links
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::StepChanged {
            mod_index,
            step: "downloading".to_string(),
            detail: Some(format!(
                "Getting download links for '{}'...",
                mod_entry.name
            )),
        },
    );

    let links = client
        .get_download_links(game_slug, nexus_mod_id, nexus_file_id, None, None)
        .await
        .map_err(|e| InstallError::Failed(format!("Download links failed: {}", e)))?;

    let download_url = &links
        .first()
        .ok_or_else(|| {
            InstallError::Failed("No download links returned by NexusMods API".to_string())
        })?
        .uri;

    // Enqueue in download queue for tracking
    let queue_id = queue.enqueue(
        &mod_entry.name,
        download_url.rsplit('/').next().unwrap_or(&mod_entry.name),
        Some(nexus_mod_id),
        Some(nexus_file_id),
        None,
        Some(game_slug),
    );
    queue.set_downloading(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Step: download with progress
    let last_emit = std::sync::Mutex::new(std::time::Instant::now());
    let app_clone = app.clone();
    let queue_clone = Arc::clone(queue);
    let archive_path = client
        .download_file(
            download_url,
            download_dir,
            Some(move |downloaded, total| {
                let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed().as_millis() >= 100 || downloaded == total {
                    queue_clone.set_progress(queue_id, downloaded, total);
                    let _ = app_clone.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadProgress {
                            mod_index,
                            downloaded,
                            total,
                        },
                    );
                    *last = std::time::Instant::now();
                }
            }),
        )
        .await
        .map_err(|e| {
            queue.set_failed(queue_id, &e.to_string());
            let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());
            InstallError::Failed(format!("Download failed: {}", e))
        })?;

    queue.set_completed(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Register download in dedup registry — skip SHA-256 to avoid blocking pipeline
    let archive_name = archive_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let file_size = std::fs::metadata(&archive_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    if let Ok(dl_id) = db.register_download(
        &archive_path.to_string_lossy(),
        &archive_name,
        Some(nexus_mod_id),
        Some(nexus_file_id),
        None,
        file_size,
    ) {
        let _ = db.add_download_collection_ref(dl_id, manifest_name, game_id, bottle_name);
    }

    // Stage and deploy the downloaded archive
    let (mod_id, deployed_size) = stage_and_deploy(
        app,
        db,
        &archive_path,
        mod_entry,
        mod_index,
        game_id,
        bottle_name,
        data_dir,
        game_path,
        None,
    )
    .await?;

    // Set Nexus IDs for tracking
    let _ = db.set_nexus_ids(mod_id, nexus_mod_id, Some(nexus_file_id));
    let nexus_url = format!(
        "https://www.nexusmods.com/{}/mods/{}",
        game_slug, nexus_mod_id
    );
    let _ = db.set_mod_source(mod_id, "nexus", Some(&nexus_url));

    Ok((mod_id, deployed_size))
}

/// Install a mod from a direct download URL.
///
/// When `pre_downloaded` is provided the download step is skipped entirely.
#[allow(clippy::too_many_arguments)]
async fn install_direct_mod(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    queue: &Arc<DownloadQueue>,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    game_id: &str,
    bottle_name: &str,
    data_dir: &Path,
    game_path: &Path,
    download_dir: &Path,
    auth_method: &oauth::AuthMethod,
    manifest_name: &str,
    pre_downloaded: Option<&Path>,
    pre_extracted: Option<PathBuf>,
) -> Result<(i64, u64), InstallError> {
    // If we already have a pre-downloaded archive from Phase 1, skip straight
    // to staging + deployment.
    if let Some(archive) = pre_downloaded {
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index,
                step: "pre-downloaded".to_string(),
                detail: Some(format!(
                    "Using pre-downloaded archive for '{}'",
                    mod_entry.name
                )),
            },
        );

        let (mod_id, deployed_size) = stage_and_deploy(
            app,
            db,
            archive,
            mod_entry,
            mod_index,
            game_id,
            bottle_name,
            data_dir,
            game_path,
            pre_extracted,
        )
        .await?;

        let source_type = classify_source_type(&mod_entry.source);
        let _ = db.set_mod_source(mod_id, &source_type, mod_entry.source.url.as_deref());
        return Ok((mod_id, deployed_size));
    }

    // Fallback: no pre-downloaded archive — download now.
    let url =
        mod_entry.source.url.as_ref().ok_or_else(|| {
            InstallError::Failed(format!("No download URL for '{}'", mod_entry.name))
        })?;

    // Check download registry for existing archive (dedup by filename)
    let url_filename = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if !url_filename.is_empty() {
        if let Ok(Some(existing)) = db.find_download_by_name(url_filename) {
            let path = std::path::Path::new(&existing.archive_path);
            if path.exists() {
                // Verify file size matches the registered size.
                let size_ok = if existing.file_size > 0 {
                    std::fs::metadata(path)
                        .map(|m| m.len() as i64 == existing.file_size)
                        .unwrap_or(false)
                } else {
                    true
                };
                if size_ok {
                    log::info!(
                        "Reusing cached download for '{}' ({})",
                        mod_entry.name,
                        url_filename
                    );
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::StepChanged {
                            mod_index,
                            step: "cached".to_string(),
                            detail: Some(format!(
                                "Reusing cached download for '{}'",
                                mod_entry.name
                            )),
                        },
                    );

                    let (mod_id, deployed_size) = stage_and_deploy(
                        app,
                        db,
                        path,
                        mod_entry,
                        mod_index,
                        game_id,
                        bottle_name,
                        data_dir,
                        game_path,
                        None,
                    )
                    .await?;

                    let source_type = classify_source_type(&mod_entry.source);
                    let _ =
                        db.set_mod_source(mod_id, &source_type, mod_entry.source.url.as_deref());

                    return Ok((mod_id, deployed_size));
                } else {
                    log::warn!(
                        "Cached download for '{}' has wrong file size, will re-download",
                        mod_entry.name
                    );
                }
            } else {
                log::info!(
                    "Cached file missing from disk for '{}', will re-download",
                    mod_entry.name
                );
            }
        }
    }

    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::StepChanged {
            mod_index,
            step: "downloading".to_string(),
            detail: Some(format!("Downloading '{}'...", mod_entry.name)),
        },
    );

    // Enqueue in download queue for tracking
    let queue_id = queue.enqueue(
        &mod_entry.name,
        url_filename,
        mod_entry.source.mod_id,
        mod_entry.source.file_id,
        Some(url),
        None,
    );
    queue.set_downloading(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Use NexusClient for HTTP downloads (it has a proper user-agent)
    let client = NexusClient::from_auth_method(auth_method)
        .unwrap_or_else(|_| NexusClient::new(String::new()));

    let app_clone = app.clone();
    let last_emit = std::sync::Mutex::new(std::time::Instant::now());
    let queue_clone = Arc::clone(queue);
    let archive_path = client
        .download_file(
            url,
            download_dir,
            Some(move |downloaded, total| {
                let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed().as_millis() >= 100 || downloaded == total {
                    queue_clone.set_progress(queue_id, downloaded, total);
                    let _ = app_clone.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DownloadProgress {
                            mod_index,
                            downloaded,
                            total,
                        },
                    );
                    *last = std::time::Instant::now();
                }
            }),
        )
        .await
        .map_err(|e| {
            queue.set_failed(queue_id, &e.to_string());
            let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());
            InstallError::Failed(format!("Download failed: {}", e))
        })?;

    queue.set_completed(queue_id);
    let _ = app.emit(DOWNLOAD_QUEUE_EVENT, queue.get_all());

    // Register download in dedup registry — skip SHA-256 to avoid blocking pipeline
    let archive_name = archive_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let file_size = std::fs::metadata(&archive_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    if let Ok(dl_id) = db.register_download(
        &archive_path.to_string_lossy(),
        &archive_name,
        mod_entry.source.mod_id,
        mod_entry.source.file_id,
        None,
        file_size,
    ) {
        let _ = db.add_download_collection_ref(dl_id, manifest_name, game_id, bottle_name);
    }

    let (mod_id, deployed_size) = stage_and_deploy(
        app,
        db,
        &archive_path,
        mod_entry,
        mod_index,
        game_id,
        bottle_name,
        data_dir,
        game_path,
        None,
    )
    .await?;

    let source_type = classify_source_type(&mod_entry.source);
    let _ = db.set_mod_source(mod_id, &source_type, mod_entry.source.url.as_deref());

    Ok((mod_id, deployed_size))
}

/// Common staging and deployment pipeline for an already-downloaded archive.
///
/// Runs extraction and deployment on blocking threads via `spawn_blocking`
/// so the tokio runtime stays free for other Tauri commands (app remains
/// usable during installs). When `pre_extracted` is provided, the archive
/// extraction step is skipped entirely.
#[allow(clippy::too_many_arguments)]
async fn stage_and_deploy(
    app: &AppHandle,
    db: &Arc<ModDatabase>,
    archive_path: &Path,
    mod_entry: &CollectionModEntry,
    mod_index: usize,
    game_id: &str,
    bottle_name: &str,
    data_dir: &Path,
    game_path: &Path,
    pre_extracted: Option<PathBuf>,
) -> Result<(i64, u64), InstallError> {
    let mod_name = &mod_entry.name;

    // Step: extract
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::StepChanged {
            mod_index,
            step: if pre_extracted.is_some() {
                "staging".to_string()
            } else {
                "extracting".to_string()
            },
            detail: Some(format!(
                "{} '{}'...",
                if pre_extracted.is_some() {
                    "Staging"
                } else {
                    "Extracting"
                },
                mod_name
            )),
        },
    );

    // Reserve DB record (brief lock, fine on tokio thread)
    let next_priority = db
        .get_next_priority(game_id, bottle_name)
        .map_err(|e| InstallError::Failed(e.to_string()))?;
    let mod_id = db
        .add_mod(
            game_id,
            bottle_name,
            None,
            mod_name,
            &mod_entry.version,
            &archive_path.to_string_lossy(),
            &[],
        )
        .map_err(|e| InstallError::Failed(e.to_string()))?;
    db.set_mod_priority(mod_id, next_priority)
        .map_err(|e| InstallError::Failed(e.to_string()))?;

    // Stage: heavy I/O — run on a dedicated blocking thread so the tokio
    // runtime remains free for other commands (app stays usable).
    let staging_result = {
        let archive = archive_path.to_path_buf();
        let gid = game_id.to_string();
        let bn = bottle_name.to_string();
        let mn = mod_name.clone();

        let cancelled = INSTALL_CANCEL.notify.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();

        let mut handle = tokio::task::spawn_blocking(move || {
            if let Some(extracted_dir) = pre_extracted {
                // Fast path: skip SHA-256 hashing for collection installs
                let result = staging::stage_mod_from_extracted_opts(
                    &extracted_dir,
                    &gid,
                    &bn,
                    mod_id,
                    &mn,
                    true,
                );
                // Clean up pre-extracted temp dir
                let _ = std::fs::remove_dir_all(&extracted_dir);
                result
            } else {
                // Fallback: direct extraction + staging (also skip hash for collections)
                staging::stage_mod_extract_direct(&archive, &gid, &bn, mod_id, &mn, true, &is_cancelled)
            }
        });

        let joined = if is_cancelled() {
            None
        } else {
            tokio::select! {
                res = &mut handle => Some(res),
                _ = &mut cancelled => None,
            }
        };
        match joined {
            Some(res) => res
                .map_err(|e| {
                    let _ = db.remove_mod(mod_id);
                    InstallError::Failed(format!("Staging join error: {}", e))
                })?
                .map_err(|e| {
                    let _ = db.remove_mod(mod_id);
                    InstallError::Failed(format!("Staging failed: {}", e))
                })?,
            None => {
                // Cancelled: don't block on the staging thread (it stops at
                // its next cancel checkpoint); clean its output up once it
                // has actually finished so nothing races the removal.
                let _ = db.remove_mod(mod_id);
                let staging_dir = staging::mod_staging_dir(game_id, bottle_name, mod_id, mod_name);
                tokio::spawn(async move {
                    let _ = handle.await;
                    let _ = staging::remove_staging(&staging_dir);
                });
                return Err(InstallError::Failed("Cancelled".to_string()));
            }
        }
    };

    log::info!(
        "[stage_deploy] Staged '{}': {} files in {}, choices={:?}",
        mod_name,
        staging_result.files.len(),
        staging_result.staging_path.display(),
        mod_entry
            .choices
            .as_ref()
            .map(|c| c.to_string().chars().take(200).collect::<String>())
    );

    if staging_result.files.is_empty() {
        let _ = staging::remove_staging(&staging_result.staging_path);
        let _ = db.remove_mod(mod_id);
        return Err(InstallError::Failed(format!(
            "No installable files were extracted from the archive for '{}'",
            mod_name
        )));
    }

    // Check for MO2-style "Root" folder in staging. If present, the files
    // inside it should be deployed to game_path (root), not data_dir.
    // We flatten Root/* up into staging root so they deploy correctly.
    let has_root_folder = {
        let root_candidate = staging_result.staging_path.join("Root");
        let root_candidate_lc = staging_result.staging_path.join("root");
        if root_candidate.is_dir() {
            Some(root_candidate)
        } else if root_candidate_lc.is_dir() {
            Some(root_candidate_lc)
        } else {
            None
        }
    };
    let mut root_files: Vec<String> = Vec::new();
    if let Some(ref root_dir) = has_root_folder {
        // Collect files from Root/ and move them up to staging root.
        // These will be deployed to game_path instead of data_dir.
        for entry in walkdir::WalkDir::new(root_dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
        {
            if let Ok(rel) = entry.path().strip_prefix(root_dir) {
                let dest = staging_result.staging_path.join(rel);
                if let Some(parent) = dest.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::rename(entry.path(), &dest).is_ok()
                    || std::fs::copy(entry.path(), &dest).map(|_| ()).is_ok()
                {
                    root_files.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        // Clean up the Root/ folder after flattening
        let _ = std::fs::remove_dir_all(root_dir);
        if !root_files.is_empty() {
            log::info!(
                "[stage_deploy] Flattened {} files from Root/ folder for '{}': {:?}",
                root_files.len(),
                mod_name,
                &root_files,
            );
        }
    }

    // Detect game version for FOMOD gameDependency evaluation.
    // For Skyrim SE, this determines whether SE (1.5.97) or AE (1.6.x) DLL
    // variants are selected by version-conditional FOMOD steps.
    let game_version: Option<String> = if game_id == "skyrimse" {
        // data_dir is e.g. ".../Skyrim Special Edition/Data" — parent is game root.
        let game_path = data_dir.parent().unwrap_or(data_dir);
        match downgrader::detect_skyrim_version(game_path) {
            Ok(status) => {
                log::info!(
                    "[stage_deploy] Detected Skyrim version: {} (for FOMOD gameDependency)",
                    status.current_version
                );
                Some(status.current_version)
            }
            Err(e) => {
                log::warn!(
                    "[stage_deploy] Failed to detect Skyrim version: {} — FOMOD gameDependency conditions will be permissive",
                    e
                );
                None
            }
        }
    } else {
        None
    };
    let game_version_ref = game_version.as_deref();

    // Handle FOMOD if present and manifest provides choices
    let files_to_deploy = if let Ok(Some(fomod_installer)) =
        fomod::parse_fomod(&staging_result.staging_path)
    {
        log::info!(
                "[stage_deploy] FOMOD detected for '{}' — {} steps, {} conditionalFileInstalls, game_version={:?}, data_dir={}",
                mod_name, fomod_installer.steps.len(),
                fomod_installer.conditional_file_installs.len(),
                game_version_ref, data_dir.display()
            );
        if fomod_installer.module_dependencies.is_some() {
            log::info!("[stage_deploy] FOMOD has moduleDependencies (top-level prerequisites)");
        }
        // Log step visibility with dependency info
        for (i, step) in fomod_installer.steps.iter().enumerate() {
            let vis_info = step.visible.as_ref().map_or("none".to_string(), |v| {
                format!(
                    "op={}, flags={}, game_deps={}, file_deps={}, children={}",
                    v.operator,
                    v.flags.len(),
                    v.game_dependencies.len(),
                    v.file_dependencies.len(),
                    v.children.len()
                )
            });
            log::info!(
                "[stage_deploy] FOMOD step {}: '{}' — visible=[{}], groups=[{}]",
                i,
                step.name,
                vis_info,
                step.groups
                    .iter()
                    .map(|g| g.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let selections = if let Some(ref choices) = mod_entry.choices {
            match parse_fomod_choices(choices) {
                Some(parsed) => {
                    log::info!(
                        "[stage_deploy] FOMOD using COLLECTION AUTHOR choices for '{}': {} groups",
                        mod_name,
                        parsed.len()
                    );
                    for (group, opts) in &parsed {
                        log::info!("[stage_deploy]   group '{}': [{}]", group, opts.join(", "));
                    }
                    parsed
                }
                None => {
                    log::warn!(
                        "FOMOD choices present but unparseable for '{}': {}",
                        mod_name,
                        choices,
                    );
                    fomod::get_default_selections(
                        &fomod_installer,
                        game_version_ref,
                        Some(data_dir),
                    )
                }
            }
        } else {
            // No manifest choices — check saved recipe, then use defaults.
            // Collection curators omit choices when defaults are correct;
            // prompting the user would stall the entire pipeline.
            if let Ok(Some(recipe)) = crate::fomod_recipes::get_recipe(db, mod_id) {
                log::info!(
                    "FOMOD auto-applying saved recipe ({} selections) for '{}'",
                    recipe.selections.len(),
                    mod_name
                );
                recipe.selections
            } else {
                log::info!(
                    "FOMOD using defaults for '{}' — no choices in manifest, no saved recipe",
                    mod_name
                );
                fomod::get_default_selections(&fomod_installer, game_version_ref, Some(data_dir))
            }
        };

        // Check module-level prerequisites and warn if not met.
        {
            let flags = HashMap::new();
            let ctx = fomod::FomodContext {
                flags: &flags,
                game_version: game_version_ref,
                data_dir: Some(data_dir),
                skse_version: None,
            };
            if let Some(warning) = fomod::check_module_dependencies(&fomod_installer, &ctx) {
                log::warn!(
                    "[stage_deploy] FOMOD module dependency warning for '{}': {}",
                    mod_name,
                    warning
                );
            }
        }

        let fomod_files = fomod::get_files_for_selections(
            &fomod_installer,
            &selections,
            game_version_ref,
            Some(data_dir),
        );
        log::info!(
            "[stage_deploy] FOMOD selections for '{}': {} groups, {} files to install",
            mod_name,
            selections.len(),
            fomod_files.len()
        );
        // A FOMOD whose options carry payload but whose selections resolved
        // to nothing beyond requiredInstallFiles almost always means the
        // variant files were missed (e.g. stale choices) — the shared files
        // alone rarely work (MCM Helper: no .esp, no DLL).
        let options_have_payload = fomod_installer.steps.iter().any(|s| {
            s.groups
                .iter()
                .any(|g| g.options.iter().any(|o| !o.files.is_empty()))
        });
        if options_have_payload && fomod_files.len() <= fomod_installer.required_files.len() {
            log::warn!(
                "[stage_deploy] FOMOD for '{}' resolved to only its {} required file(s) — \
                 no option payload selected",
                mod_name,
                fomod_installer.required_files.len()
            );
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::StepChanged {
                    mod_index,
                    step: "warning".to_string(),
                    detail: Some(format!(
                        "FOMOD for '{}' selected no optional files — only shared files will be installed. Reinstall it and pick options if it doesn't work.",
                        mod_name
                    )),
                },
            );
        }
        for ff in &fomod_files {
            log::debug!(
                "[stage_deploy] FOMOD file: src={}, dst={}",
                ff.source,
                ff.destination
            );
        }
        // Log SKSE plugin DLLs specifically — these are the most
        // version-sensitive files and the most common cause of CTDs
        // when the wrong variant is selected.
        for ff in &fomod_files {
            let dst_lower = ff.destination.to_lowercase();
            if dst_lower.contains("skse") && dst_lower.ends_with(".dll") {
                log::info!(
                        "[stage_deploy] SKSE plugin DLL selected for '{}': {} -> {} (game_version={:?})",
                        mod_name, ff.source, ff.destination, game_version_ref
                    );
            }
        }

        let result = apply_fomod_to_staging(&staging_result.staging_path, &fomod_files)
            .unwrap_or_else(|| {
                // FOMOD produced no valid moves — fall back to all staged
                // files but filter out packaging junk.
                staging_result
                    .files
                    .iter()
                    .filter(|f| !crate::installer::is_deploy_junk(Path::new(f)))
                    .cloned()
                    .collect()
            });
        log::info!(
            "[stage_deploy] FOMOD applied for '{}': {} files after FOMOD filtering",
            mod_name,
            result.len()
        );
        // Log files containing "po3" or "tweaks" for debugging
        for f in &result {
            let fl = f.to_lowercase();
            if fl.contains("po3") || fl.contains("tweak") || fl.contains("fiss") {
                log::info!("[stage_deploy] FOMOD kept notable file: {}", f);
            }
        }
        result
    } else {
        // No FOMOD — deploy all staged files, filtering packaging junk.
        let files: Vec<String> = staging_result
            .files
            .iter()
            .filter(|f| !crate::installer::is_deploy_junk(Path::new(f)))
            .cloned()
            .collect();
        log::info!(
            "[stage_deploy] No FOMOD for '{}' — deploying {} of {} staged files (junk filtered)",
            mod_name,
            files.len(),
            staging_result.files.len()
        );
        files
    };

    // Apply collection patches (BSDiff) if any
    if let Some(ref patches) = mod_entry.patches {
        let mut patch_failures = 0u32;
        for (rel_path, b64_patch) in patches {
            // Reject path traversal attempts (e.g. "../../.env")
            if !crate::staging::is_safe_relative_path(rel_path) {
                log::warn!("Skipping patch with unsafe path: {}", rel_path);
                patch_failures += 1;
                continue;
            }
            let file_path = staging_result.staging_path.join(rel_path);
            if !file_path.exists() {
                log::warn!("Collection patch target not found: {}", file_path.display());
                patch_failures += 1;
                continue;
            }
            let patch_bytes =
                match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64_patch)
                {
                    Ok(b) => b,
                    Err(e) => {
                        log::warn!("Failed to decode patch for {}: {}", rel_path, e);
                        patch_failures += 1;
                        continue;
                    }
                };
            let source_data = match std::fs::read(&file_path) {
                Ok(d) => d,
                Err(e) => {
                    log::warn!("Failed to read patch target {}: {}", rel_path, e);
                    patch_failures += 1;
                    continue;
                }
            };
            // Log source file CRC32 for diagnostics when patches fail.
            let source_crc = crc32fast::hash(&source_data);
            log::info!(
                "BSDiff patching '{}': source size={}, CRC32={:08x}",
                rel_path,
                source_data.len(),
                source_crc,
            );
            match qbsdiff::Bspatch::new(&patch_bytes) {
                Ok(patcher) => {
                    let target_size = patcher.hint_target_size() as usize;
                    let mut target_data = Vec::with_capacity(target_size);
                    if let Err(e) = patcher.apply(&source_data, &mut target_data) {
                        log::warn!(
                            "Failed to apply patch for {} (source CRC32={:08x}, size={}): {}",
                            rel_path,
                            source_crc,
                            source_data.len(),
                            e
                        );
                        patch_failures += 1;
                        continue;
                    }
                    if let Err(e) = std::fs::write(&file_path, &target_data) {
                        log::warn!("Failed to write patched file {}: {}", rel_path, e);
                        patch_failures += 1;
                    }
                }
                Err(e) => {
                    log::warn!("Invalid BSDiff patch for {}: {}", rel_path, e);
                    patch_failures += 1;
                }
            }
        }
        if patch_failures > 0 {
            log::warn!(
                "{} of {} patches failed for mod '{}'",
                patch_failures,
                patches.len(),
                mod_name
            );
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::StepChanged {
                    mod_index,
                    step: "warning".to_string(),
                    detail: Some(format!(
                        "{} patch(es) failed to apply for '{}'",
                        patch_failures, mod_name
                    )),
                },
            );
        }
    }

    // fileOverrides — files to SKIP from this mod's deployment so that the
    // other (conflicting) mod's version wins. This matches Vortex's semantics:
    // the collection author marks specific files to exclude from a mod when
    // those files conflict with another mod that should provide them instead.
    let mut files_to_deploy = if !mod_entry.file_overrides.is_empty() {
        let before = files_to_deploy.len();
        let filtered: Vec<String> = files_to_deploy
            .into_iter()
            .filter(|f| {
                let staging_prefix = staging_result.staging_path.to_string_lossy();
                let rel = f
                    .strip_prefix(staging_prefix.as_ref())
                    .unwrap_or(f)
                    .trim_start_matches('/')
                    .trim_start_matches('\\')
                    .replace('\\', "/");
                let should_skip = mod_entry.file_overrides.iter().any(|ov| {
                    let norm_ov = ov.replace('\\', "/");
                    rel == norm_ov || rel.ends_with(&format!("/{}", norm_ov))
                });
                if should_skip {
                    log::info!(
                        "fileOverride: skipping '{}' from mod '{}' (other mod wins)",
                        rel,
                        mod_name
                    );
                }
                !should_skip
            })
            .collect();
        log::info!(
            "fileOverrides: excluded {} of {} files from mod '{}'",
            before - filtered.len(),
            before,
            mod_name
        );
        filtered
    } else {
        files_to_deploy
    };

    // Include flattened Root/ files in the deploy list (they were moved
    // into staging root above, so the deployer can find them).
    if !root_files.is_empty() {
        let mut merged = files_to_deploy;
        for rf in &root_files {
            if !merged.iter().any(|f| f == rf) {
                merged.push(rf.clone());
            }
        }
        files_to_deploy = merged;
    }

    // Unreal Engine PAK game filter: when the data directory is a PAK-based
    // mod folder (contains "Paks" in path), filter out files that should NOT
    // be deployed alongside PAK files. This catches mods that bundle READMEs,
    // images, batch files, executables, DLLs, and ReShade alongside PAK content.
    //
    // DLLs, ASI loaders, and ReShade files are routed to the game's exe
    // directory instead. This applies to Hogwarts Legacy, Palworld, Ready or
    // Not, and any future UE4/5 game that uses PAK mods.
    let data_dir_str = data_dir.to_string_lossy().to_lowercase();
    let is_ue_pak_game = data_dir_str.contains("/paks/")
        || data_dir_str.contains("\\paks\\")
        || data_dir_str.ends_with("/paks")
        || data_dir_str.ends_with("\\paks");

    if is_ue_pak_game {
        let staging_path = &staging_result.staging_path;

        // Find the exe directory for engine root file routing
        let exe_dir = {
            let candidates = [
                game_path.join("Phoenix").join("Binaries").join("Win64"),
                game_path.join("Binaries").join("Win64"),
                game_path.join("Engine").join("Binaries").join("Win64"),
            ];
            candidates
                .iter()
                .find(|c| c.exists())
                .cloned()
                .unwrap_or_else(|| {
                    walkdir::WalkDir::new(game_path)
                        .max_depth(4)
                        .into_iter()
                        .filter_map(|e| e.ok())
                        .find(|e| {
                            e.file_type().is_dir()
                                && e.file_name()
                                    .to_string_lossy()
                                    .eq_ignore_ascii_case("Win64")
                        })
                        .map(|e| e.into_path())
                        .unwrap_or_else(|| game_path.join("Binaries").join("Win64"))
                })
        };

        // Categorize every file into its correct destination:
        //   - PAK/UCAS/UTOC → ~mods/ (flattened to root)
        //   - Lua mods (Mods/*/Scripts/main.lua) → Win64/Mods/
        //   - DLLs, ASI, ReShade → Win64/
        //   - Junk (README, images, batch, exe, MANIFEST) → drop
        let mut exe_dir_files: Vec<(String, PathBuf)> = Vec::new(); // (rel_path, dest)
        let mut flattened_count = 0usize;
        let mut dropped_count = 0usize;

        files_to_deploy = files_to_deploy
            .into_iter()
            .filter(|f| {
                let lower = f.to_lowercase();
                let fname = lower.rsplit('/').next().unwrap_or(&lower);

                // PAK/UCAS/UTOC → keep for data_dir deployment (flattened below)
                if fname.ends_with(".pak")
                    || fname.ends_with(".ucas")
                    || fname.ends_with(".utoc")
                {
                    return true;
                }

                // Lua mods: files matching Mods/*/Scripts/main.lua pattern
                // These go to Win64/Mods/ for UE4SS to find them
                if lower.contains("/scripts/main.lua")
                    || (lower.starts_with("mods/") && fname.ends_with(".lua"))
                {
                    let dest = exe_dir.join(&*f);
                    exe_dir_files.push((f.clone(), dest));
                    return false;
                }

                // DLLs and ASI loaders → Win64/ (flat, not in subdirs)
                if fname.ends_with(".dll") || fname.ends_with(".asi") {
                    let dest = exe_dir.join(fname);
                    exe_dir_files.push((f.clone(), dest));
                    return false;
                }

                // ReShade shaders → Win64/reshade-shaders/ (preserve structure)
                if lower.starts_with("reshade-shaders/") || fname == "reshade.ini" {
                    let dest = exe_dir.join(&*f);
                    exe_dir_files.push((f.clone(), dest));
                    return false;
                }

                // Engine config → Win64/
                if fname == "engine.ini" {
                    let dest = exe_dir.join(fname);
                    exe_dir_files.push((f.clone(), dest));
                    return false;
                }

                // Drop: MANIFEST/, Content/, junk files
                if lower.starts_with("manifest/")
                    || lower.starts_with("content/")
                    || [
                        ".txt", ".md", ".html", ".pdf", ".png", ".jpg", ".jpeg",
                        ".gif", ".bat", ".exe", ".py", ".json", ".csv",
                    ]
                    .iter()
                    .any(|ext| fname.ends_with(ext))
                {
                    log::debug!("UE deploy filter: dropping '{}'", f);
                    dropped_count += 1;
                    return false;
                }

                true
            })
            .collect();

        // Flatten PAK/UCAS/UTOC paths to root level
        files_to_deploy = files_to_deploy
            .into_iter()
            .map(|f| {
                if f.contains('/') {
                    let filename = f.rsplit('/').next().unwrap_or(&f).to_string();
                    let src = staging_path.join(&f);
                    let dest = staging_path.join(&filename);
                    if src.exists() && src != dest {
                        let _ = std::fs::create_dir_all(dest.parent().unwrap_or(staging_path));
                        if std::fs::rename(&src, &dest).is_err() {
                            let _ = std::fs::copy(&src, &dest);
                        }
                    }
                    flattened_count += 1;
                    filename
                } else {
                    f
                }
            })
            .collect();

        // Deploy exe-dir files (DLLs, Lua mods, ReShade, etc.)
        let mut deployed_exe = 0usize;
        for (rel_path, dest) in &exe_dir_files {
            let src = staging_path.join(rel_path);
            if !src.exists() {
                continue;
            }
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&src, dest).is_ok() {
                deployed_exe += 1;
            }
        }

        log::info!(
            "UE deploy filter: {} PAKs flattened, {} files → exe dir, {} dropped",
            flattened_count,
            deployed_exe,
            dropped_count,
        );
    }

    // Update DB with staging info (brief locks)
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::StepChanged {
            mod_index,
            step: "registering".to_string(),
            detail: Some(format!("Recording {} files...", files_to_deploy.len())),
        },
    );

    db.set_staging_path(mod_id, &staging_result.staging_path.to_string_lossy())
        .map_err(|e| InstallError::Failed(e.to_string()))?;
    db.update_installed_files(mod_id, &files_to_deploy)
        .map_err(|e| InstallError::Failed(e.to_string()))?;
    db.store_file_hashes(mod_id, &staging_result.hashes)
        .map_err(|e| InstallError::Failed(e.to_string()))?;

    // Deploy: heavy I/O — run on a blocking thread
    let _ = app.emit(
        INSTALL_PROGRESS_EVENT,
        InstallProgress::StepChanged {
            mod_index,
            step: "deploying".to_string(),
            detail: Some(format!("Deploying '{}' to game...", mod_name)),
        },
    );

    // Determine if this is a root mod (deploy to game root vs Data folder).
    // Detection priority (OR'd — first match wins):
    //   1. Collection metadata (mod_type == "dinput"/"enb"/"rootmod")
    //   2. Archive had a "Root" folder (MO2 convention, flattened above)
    //   3. File heuristic (all staged files are known root DLLs like d3dx9_42.dll)
    let is_root_metadata = crate::collections::is_root_mod(mod_entry);
    let is_root_archive = !root_files.is_empty();
    let is_root_heuristic = crate::collections::looks_like_root_files(&files_to_deploy);
    let is_root = is_root_metadata || is_root_archive || is_root_heuristic;
    // Look up vortex mod-type routing once; we use it both to compute the
    // canonical deploy_target for the manifest and to choose effective_dir
    // below. (`resolve_vortex_mod_type` is a cheap registry lookup.)
    let vortex_dir = resolve_vortex_mod_type(game_id, mod_entry, game_path);
    let deploy_target_str = if is_root {
        "root"
    } else if vortex_dir.is_some() {
        "custom"
    } else {
        "data"
    };
    if is_root {
        log::info!(
            "Mod '{}' detected as root mod (metadata={}, archive_root={}, heuristic={}, type={:?}, files={:?}) — deploying to game root",
            mod_name,
            is_root_metadata,
            is_root_archive,
            is_root_heuristic,
            mod_entry.mod_type,
            &files_to_deploy,
        );
    }

    {
        let db_c = Arc::clone(db);
        let gid = game_id.to_string();
        let bn = bottle_name.to_string();
        let sp = staging_result.staging_path.clone();
        let (effective_dir, deploy_target_for_cb) = if is_root {
            (game_path.to_path_buf(), "root".to_string())
        } else if let Some(ref vdir) = vortex_dir {
            (vdir.clone(), "custom".to_string())
        } else {
            (data_dir.to_path_buf(), "data".to_string())
        };
        let gp = game_path.to_path_buf();
        let files = files_to_deploy.clone();
        let app_deploy = app.clone();

        let deploy_result = tokio::task::spawn_blocking(move || {
            let last_emit = std::sync::Mutex::new(
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or_else(std::time::Instant::now),
            );
            let progress_cb = move |files_done: u64, files_total: u64| {
                let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed().as_millis() >= 200 || files_done == files_total {
                    let _ = app_deploy.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::DeployProgress {
                            mod_index,
                            files_done,
                            files_total,
                            bytes_done: 0,
                            bytes_total: 0,
                        },
                    );
                    *last = std::time::Instant::now();
                }
            };
            deployer::deploy_mod_atomic_with_progress(
                &db_c,
                &gid,
                &bn,
                mod_id,
                &sp,
                &effective_dir,
                &files,
                &progress_cb,
                &gp,
                &deploy_target_for_cb,
            )
        })
        .await
        .map_err(|e| InstallError::Failed(format!("Deploy join error: {}", e)))?;

        match deploy_result {
            Ok(res) => {
                // Nothing deployed and files were missing from staging: the
                // staged layout doesn't match the file list (e.g. archive
                // entries that couldn't be mapped to real paths). Reporting
                // this as "installed" leaves an enabled mod that does nothing.
                // Files skipped because a higher-priority mod owns them are
                // NOT counted as missing, so legitimate full overrides pass.
                if res.deployed_count == 0 && res.missing_count > 0 {
                    log::error!(
                        "Deploy placed 0 of {} files for mod {} ('{}'); {} missing from staging",
                        files_to_deploy.len(),
                        mod_id,
                        mod_name,
                        res.missing_count
                    );
                    let _ = staging::remove_staging(&staging_result.staging_path);
                    let _ = db.remove_mod(mod_id);
                    return Err(InstallError::Failed(format!(
                        "Deploy placed 0 of {} files for '{}' ({} missing from staging)",
                        files_to_deploy.len(),
                        mod_name,
                        res.missing_count
                    )));
                }
                if res.missing_count > 0 {
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::StepChanged {
                            mod_index,
                            step: "warning".to_string(),
                            detail: Some(format!(
                                "{} file(s) of '{}' were missing from staging and not deployed",
                                res.missing_count, mod_name
                            )),
                        },
                    );
                }
            }
            Err(e) => {
                let _ = staging::remove_staging(&staging_result.staging_path);
                let _ = db.remove_mod(mod_id);
                return Err(InstallError::Failed(format!("Deploy failed: {}", e)));
            }
        }
    }

    // Record deploy target for every mod, not just root mods. This is the
    // single source of truth toggle / redeploy uses to put files back in
    // the right place.
    let _ = db.set_deploy_target_for_mod(mod_id, deploy_target_str);

    // If the collection manifest marks this mod as disabled, disable it after deploy
    if mod_entry.install_disabled {
        let _ = db.set_enabled(mod_id, false);
    }

    // Calculate deployed size from staging files
    let deployed_size: u64 = files_to_deploy
        .iter()
        .map(|f| {
            let path = staging_result.staging_path.join(f);
            path.metadata().map(|m| m.len()).unwrap_or(0)
        })
        .sum();

    Ok((mod_id, deployed_size))
}

/// Parse FOMOD choices from a collection manifest's JSON value into the
/// HashMap<GroupName, Vec<OptionName>> format expected by `get_files_for_selections`.
///
/// NexusMods collection.json uses the format:
/// ```json
/// { "type": "fomod", "options": [
///   { "name": "StepName", "groups": [
///     { "name": "GroupName", "choices": [
///       { "name": "OptionName", "idx": 2 }
///     ]}
///   ]}
/// ]}
/// ```
fn parse_fomod_choices(choices: &serde_json::Value) -> Option<HashMap<String, Vec<String>>> {
    let obj = choices.as_object()?;

    // Check for NexusMods nested format: { "type": "fomod", "options": [...] }
    if obj.get("type").and_then(|v| v.as_str()) == Some("fomod") {
        let options = obj.get("options").and_then(|v| v.as_array())?;
        let mut result = HashMap::new();

        for step in options {
            // Skip steps without groups (e.g. informational/welcome pages)
            let groups = match step.get("groups").and_then(|v| v.as_array()) {
                Some(arr) => arr,
                None => continue,
            };
            for group in groups {
                let group_name = match group.get("name").and_then(|v| v.as_str()) {
                    Some(n) => n,
                    None => continue,
                };
                let group_choices = match group.get("choices").and_then(|v| v.as_array()) {
                    Some(arr) => arr,
                    None => continue,
                };
                let selected: Vec<String> = group_choices
                    .iter()
                    .filter_map(|c| c.get("name").and_then(|v| v.as_str()).map(String::from))
                    .collect();
                if !selected.is_empty() {
                    result.insert(group_name.to_string(), selected);
                }
            }
        }

        if result.is_empty() {
            return None;
        }
        return Some(result);
    }

    // Fallback: flat format { "GroupName": ["Option1", "Option2"] }
    let mut result = HashMap::new();
    for (key, value) in obj {
        if let Some(arr) = value.as_array() {
            let selections: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            result.insert(key.clone(), selections);
        }
    }
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// Merge FOMOD choices, patches, rules, and plugins from the downloaded
/// collection bundle into the frontend-built manifest.
fn merge_bundle_into_manifest(
    frontend: &collections::CollectionManifest,
    bundle: &collections::CollectionManifest,
) -> collections::CollectionManifest {
    let mut merged = frontend.clone();

    // Build lookup by (mod_id, file_id) from bundle manifest
    let mut bundle_lookup: HashMap<(i64, i64), &CollectionModEntry> = HashMap::new();
    for entry in &bundle.mods {
        if let (Some(mod_id), Some(file_id)) = (entry.source.mod_id, entry.source.file_id) {
            bundle_lookup.insert((mod_id, file_id), entry);
        }
    }

    // Also build a name-based fallback lookup
    let mut bundle_name_lookup: HashMap<String, &CollectionModEntry> = HashMap::new();
    for entry in &bundle.mods {
        bundle_name_lookup.insert(entry.name.to_lowercase(), entry);
    }

    let mut merged_count = 0usize;
    let mut unmatched = Vec::new();
    for mod_entry in &mut merged.mods {
        // Try (mod_id, file_id) match first, then name fallback
        let bundle_entry = if let (Some(mod_id), Some(file_id)) =
            (mod_entry.source.mod_id, mod_entry.source.file_id)
        {
            bundle_lookup.get(&(mod_id, file_id)).copied()
        } else {
            None
        }
        .or_else(|| {
            bundle_name_lookup
                .get(&mod_entry.name.to_lowercase())
                .copied()
        });

        if bundle_entry.is_none() {
            unmatched.push(mod_entry.name.clone());
        }

        if let Some(be) = bundle_entry {
            if mod_entry.choices.is_none() {
                mod_entry.choices = be.choices.clone();
            }
            if mod_entry.patches.is_none() {
                mod_entry.patches = be.patches.clone();
            }
            if mod_entry.phase.is_none() {
                mod_entry.phase = be.phase;
            }
            if mod_entry.file_overrides.is_empty() {
                mod_entry.file_overrides = be.file_overrides.clone();
            }
            if mod_entry.choices.is_some() || mod_entry.patches.is_some() {
                merged_count += 1;
            }
        }
    }

    // Copy mod rules, plugins, and INI tweaks from bundle if frontend didn't provide them
    if merged.mod_rules.is_empty() {
        merged.mod_rules = bundle.mod_rules.clone();
    }
    if merged.plugins.is_empty() {
        merged.plugins = bundle.plugins.clone();
    }
    if merged.ini_tweaks.is_empty() {
        merged.ini_tweaks = bundle.ini_tweaks.clone();
    }
    if merged.game_versions.is_empty() {
        merged.game_versions = bundle.game_versions.clone();
    }

    let bundle_choices_count = bundle.mods.iter().filter(|m| m.choices.is_some()).count();
    let merged_choices_count = merged.mods.iter().filter(|m| m.choices.is_some()).count();
    log::info!(
        "Bundle merge: {} frontend mods, {} bundle mods ({} with choices), {} matched ({} now have choices), {} rules, {} plugins",
        merged.mods.len(),
        bundle.mods.len(),
        bundle_choices_count,
        merged_count,
        merged_choices_count,
        merged.mod_rules.len(),
        merged.plugins.len()
    );
    if !unmatched.is_empty() {
        log::warn!(
            "Bundle merge: {} mods unmatched (no bundle entry found): {:?}",
            unmatched.len(),
            &unmatched[..unmatched.len().min(10)]
        );
    }

    merged
}

/// Check if a mod's type matches a Vortex-registered mod type and return
/// the corresponding deployment directory.
fn resolve_vortex_mod_type(
    game_id: &str,
    mod_entry: &CollectionModEntry,
    game_path: &Path,
) -> Option<PathBuf> {
    let mod_type_id = mod_entry
        .mod_type
        .as_deref()
        .or_else(|| mod_entry.details.as_ref()?.get("type")?.as_str())?;

    let mod_types = crate::games::with_plugin(game_id, |p| p.vortex_mod_types())?;

    let matched = mod_types.iter().find(|mt| mt.id == mod_type_id)?;

    if matched.target_path.is_empty() || matched.target_path == "." {
        return None; // Default path, let normal routing handle it
    }

    // Safety: reject paths that could escape the game directory
    if matched.target_path.contains("..") || matched.target_path.starts_with('/') {
        log::warn!(
            "Vortex mod type '{}' has unsafe target_path '{}', ignoring",
            mod_type_id,
            matched.target_path
        );
        return None;
    }

    let target = game_path.join(&matched.target_path);

    // Double-check the resolved path is still under game_path
    if !target.starts_with(game_path) {
        log::warn!(
            "Vortex mod type '{}' resolved to path outside game directory: {}",
            mod_type_id,
            target.display()
        );
        return None;
    }

    log::info!(
        "Vortex mod type '{}' routing to: {}",
        mod_type_id,
        target.display()
    );
    Some(target)
}

/// Check if a path component is safe (no traversal or absolute paths).
/// Re-export shared path safety check.
fn is_safe_relative_path(path: &str) -> bool {
    crate::staging::is_safe_relative_path(path)
}

/// Apply FOMOD selections to staging by physically rearranging files in the
/// staging directory to match FOMOD destination layout, then returning the
/// list of relative paths to deploy.
///
/// This is necessary because `deploy_mod` uses `staging_path.join(rel_path)`
/// to find source files — if FOMOD remaps `source → destination`, we must
/// move the files so that the destination paths actually exist in staging.
fn apply_fomod_to_staging(
    staging_path: &Path,
    fomod_files: &[fomod::FomodFile],
) -> Option<Vec<String>> {
    // Phase 1: Collect (source_abs, dest_rel) pairs
    let mut moves: Vec<(std::path::PathBuf, String)> = Vec::new();

    for f in fomod_files {
        // Validate source and destination paths to prevent path traversal
        if !is_safe_relative_path(&f.source) {
            log::warn!("Skipping FOMOD file with unsafe source path: {}", f.source);
            continue;
        }
        if !f.destination.is_empty() && !is_safe_relative_path(&f.destination) {
            log::warn!(
                "Skipping FOMOD file with unsafe destination path: {}",
                f.destination
            );
            continue;
        }

        // Resolve source path case-insensitively (critical on Linux/SteamOS
        // where the filesystem is case-sensitive but FOMOD XMLs use arbitrary casing).
        let src = fomod::resolve_path_case_insensitive(staging_path, &f.source)
            .unwrap_or_else(|| staging_path.join(&f.source));
        if f.is_folder {
            if src.is_dir() {
                for entry in walkdir::WalkDir::new(&src)
                    .into_iter()
                    .filter_map(|e| e.ok())
                {
                    if entry.file_type().is_file() {
                        if let Ok(rel) = entry.path().strip_prefix(&src) {
                            let dest_rel = if f.destination.is_empty() {
                                rel.to_string_lossy().to_string()
                            } else {
                                format!("{}/{}", f.destination, rel.to_string_lossy())
                            };
                            moves.push((entry.path().to_path_buf(), dest_rel));
                        }
                    }
                }
            }
        } else if src.exists() {
            let dest_rel = if f.destination.is_empty() {
                f.source.clone()
            } else {
                f.destination.clone()
            };
            moves.push((src, dest_rel));
        }
    }

    if moves.is_empty() {
        return None;
    }

    // Phase 2: Copy files to a temp layout dir inside staging, then swap
    let layout_dir = staging_path.join(".fomod_layout");
    if layout_dir.exists() {
        let _ = std::fs::remove_dir_all(&layout_dir);
    }

    let mut files = Vec::with_capacity(moves.len());

    for (src_abs, dest_rel) in &moves {
        let dest_abs = layout_dir.join(dest_rel);
        if let Some(parent) = dest_abs.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::warn!(
                    "FOMOD layout: failed to create dir {}: {}",
                    parent.display(),
                    e
                );
                continue;
            }
        }
        // Skip packaging junk even if the FOMOD XML referenced it
        let normalised = dest_rel.replace('\\', "/");
        if crate::installer::is_deploy_junk(Path::new(&normalised)) {
            log::debug!("FOMOD layout: skipping junk dest: {}", normalised);
            continue;
        }
        // Copy (not move) because sources may overlap or be referenced multiple times
        if let Err(e) = std::fs::copy(src_abs, &dest_abs) {
            log::warn!(
                "FOMOD layout: failed to copy {} → {}: {}",
                src_abs.display(),
                dest_abs.display(),
                e
            );
            continue;
        }
        files.push(normalised);
    }

    if files.is_empty() {
        let _ = std::fs::remove_dir_all(&layout_dir);
        return None;
    }

    // Phase 3: Remove old staging contents (except the layout dir) and move
    // layout contents to staging root
    if let Ok(entries) = std::fs::read_dir(staging_path) {
        for entry in entries.flatten() {
            if entry.path() != layout_dir {
                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    let _ = std::fs::remove_dir_all(entry.path());
                } else {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    // Move layout contents to staging root
    fn move_contents(from: &std::path::Path, to: &std::path::Path) {
        if let Ok(entries) = std::fs::read_dir(from) {
            for entry in entries.flatten() {
                let dest = to.join(entry.file_name());
                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    let _ = std::fs::create_dir_all(&dest);
                    move_contents(&entry.path(), &dest);
                    let _ = std::fs::remove_dir_all(entry.path());
                } else {
                    let _ = std::fs::rename(entry.path(), &dest);
                }
            }
        }
    }
    move_contents(&layout_dir, staging_path);
    let _ = std::fs::remove_dir_all(&layout_dir);

    log::info!(
        "FOMOD: rearranged staging to {} files at {}",
        files.len(),
        staging_path.display()
    );

    Some(files)
}

/// Apply the plugin load order from a collection manifest.
///
/// The collection manifest marks some plugins as `enabled: false` — typically
/// patches for mods outside the collection.  However, if a plugin file is
/// actually deployed to the Data directory it should be active, so we override
/// `enabled` to `true` for any plugin present on disk.
fn apply_collection_plugin_order(
    collection_plugins: &[collections::CollectionPlugin],
    game: &games::DetectedGame,
    bottle: &bottles::Bottle,
) {
    let game_path = Path::new(&game.game_path);

    let plugins_file = games::with_plugin(&game.game_id, |plugin| {
        plugin.get_plugins_file(game_path, bottle)
    })
    .flatten();

    if let Some(pf) = plugins_file {
        let loadorder_file = pf
            .parent()
            .map(|p| p.join("loadorder.txt"))
            .unwrap_or_else(|| pf.with_file_name("loadorder.txt"));

        // Build a case-insensitive set of plugin files actually on disk.
        let data_dir = Path::new(&game.data_dir);
        let on_disk: std::collections::HashSet<String> = std::fs::read_dir(data_dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let lower = name.to_lowercase();
                if lower.ends_with(".esp") || lower.ends_with(".esm") || lower.ends_with(".esl") {
                    Some(lower)
                } else {
                    None
                }
            })
            .collect();

        let entries: Vec<plugins::skyrim_plugins::PluginEntry> = collection_plugins
            .iter()
            .map(|p| {
                // If the plugin file exists on disk, enable it regardless of
                // what the collection manifest says.  The manifest's
                // enabled=false is only meaningful for plugins that aren't
                // deployed (e.g. patches for mods outside this collection).
                let file_on_disk = on_disk.contains(&p.name.to_lowercase());
                plugins::skyrim_plugins::PluginEntry {
                    filename: p.name.clone(),
                    enabled: if file_on_disk { true } else { p.enabled },
                }
            })
            .collect();

        let _ = plugins::skyrim_plugins::apply_load_order(&pf, &loadorder_file, &entries);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limited_bundle_fetch_stops_install_instead_of_defaulting() {
        let rate_limited = collections::CollectionsError::RateLimited { retry_after: 120 };
        let msg = bundle_failure_stops_install(&rate_limited).expect("must stop the install");
        assert!(msg.contains("rate limit"), "{msg}");
        // Other failures keep the existing fall-back-to-defaults behavior.
        let other = collections::CollectionsError::GraphQL("No downloadLink in response".into());
        assert!(bundle_failure_stops_install(&other).is_none());
    }

    #[test]
    fn test_parse_fomod_choices_valid() {
        let json = serde_json::json!({
            "Textures": ["4K", "Parallax"],
            "Patches": ["USSEP Patch"]
        });
        let result = parse_fomod_choices(&json).unwrap();
        assert_eq!(result["Textures"], vec!["4K", "Parallax"]);
        assert_eq!(result["Patches"], vec!["USSEP Patch"]);
    }

    #[test]
    fn test_parse_fomod_choices_empty() {
        let json = serde_json::json!({});
        // Empty choices → None (no selections configured)
        assert!(parse_fomod_choices(&json).is_none());
    }

    #[test]
    fn test_parse_fomod_choices_non_object() {
        let json = serde_json::json!("not an object");
        assert!(parse_fomod_choices(&json).is_none());
    }

    #[test]
    fn test_parse_fomod_choices_nexus_format() {
        let json = serde_json::json!({
            "type": "fomod",
            "options": [
                {
                    "name": "Texture Resolution",
                    "groups": [
                        {
                            "name": "Resolution",
                            "choices": [
                                { "name": "4K", "idx": 0 },
                                { "name": "Parallax", "idx": 2 }
                            ]
                        }
                    ]
                },
                {
                    "name": "Patches",
                    "groups": [
                        {
                            "name": "Compatibility",
                            "choices": [
                                { "name": "USSEP Patch", "idx": 1 }
                            ]
                        }
                    ]
                }
            ]
        });
        let result = parse_fomod_choices(&json).unwrap();
        assert_eq!(result["Resolution"], vec!["4K", "Parallax"]);
        assert_eq!(result["Compatibility"], vec!["USSEP Patch"]);
    }

    // -----------------------------------------------------------------------
    // Cancellation of extraction waits (bug #2)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn wait_for_extraction_returns_promptly_on_cancel() {
        // An extraction that never finishes: nothing is ever inserted into
        // `done` and `extraction_notify` is never fired.
        let done = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let extraction_notify = Arc::new(Notify::new());
        let cancel = Arc::new(CancelSignal::new());

        let waiter = {
            let (done, n, c) = (done.clone(), extraction_notify.clone(), cancel.clone());
            tokio::spawn(async move { wait_for_extraction(&done, &n, 7, &c).await })
        };
        // Let the waiter park on its Notified futures first.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "must block while extraction is pending");

        cancel.cancel();
        let finished = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("wait must return within 1s of cancel")
            .unwrap();
        assert!(!finished, "cancelled wait reports not-done");
    }

    #[tokio::test]
    async fn wait_for_extraction_sees_cancel_issued_before_waiting() {
        let done = std::sync::Mutex::new(HashSet::new());
        let extraction_notify = Notify::new();
        let cancel = CancelSignal::new();
        cancel.cancel(); // no waiter registered yet — must not be lost
        let finished = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_extraction(&done, &extraction_notify, 0, &cancel),
        )
        .await
        .expect("must not hang");
        assert!(!finished);
    }

    #[tokio::test]
    async fn wait_for_extraction_wakes_on_completion() {
        let done = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let extraction_notify = Arc::new(Notify::new());
        let cancel = Arc::new(CancelSignal::new());

        let waiter = {
            let (done, n, c) = (done.clone(), extraction_notify.clone(), cancel.clone());
            tokio::spawn(async move { wait_for_extraction(&done, &n, 3, &c).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // Unrelated completion: must keep waiting.
        done.lock().unwrap().insert(1);
        extraction_notify.notify_waiters();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());

        done.lock().unwrap().insert(3);
        extraction_notify.notify_waiters();
        let finished = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("must wake on completion")
            .unwrap();
        assert!(finished);
    }

    /// The only test that touches the process-global signal: checks that
    /// `cancel_install()` wakes waiters on `INSTALL_CANCEL` and makes
    /// `extract_cancellable` bail without extracting.
    #[tokio::test]
    async fn cancel_install_wakes_global_waiters_and_stops_extraction() {
        INSTALL_CANCEL.reset();
        let done = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let extraction_notify = Arc::new(Notify::new());
        let waiter = {
            let (done, n) = (done.clone(), extraction_notify.clone());
            tokio::spawn(async move { wait_for_extraction(&done, &n, 0, &INSTALL_CANCEL).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        cancel_install();
        let finished = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("cancel_install must wake the wait within 1s")
            .unwrap();
        assert!(!finished);

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("never_read.zip");
        std::fs::write(&archive, b"not really a zip").unwrap();
        let out = unique_extract_dir(tmp.path(), 0);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            extract_cancellable(archive, out.clone(), true),
        )
        .await
        .expect("cancelled extraction must return promptly");
        assert!(matches!(res, Err(ExtractFailure::Cancelled)), "{:?}", res);
        assert!(!is_retryable_extraction_error(&ExtractFailure::Cancelled.to_string()));

        INSTALL_CANCEL.reset();
    }

    #[test]
    fn unique_extract_dir_never_repeats() {
        let base = Path::new("/tmp/x");
        let a = unique_extract_dir(base, 4);
        let b = unique_extract_dir(base, 4);
        assert_ne!(a, b);
        assert!(a.starts_with(base));
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("corkscrew_extract_4_"));
    }

    // -----------------------------------------------------------------------
    // FOMOD payload (bug #15): MCM Helper (Nexus 53000) shape
    // -----------------------------------------------------------------------

    const MCM_HELPER_XML: &str = r#"<?xml version="1.0" encoding="utf-16"?>
<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="http://qconsulting.ca/fo3/ModConfig5.0.xsd">
    <moduleName>MCM Helper</moduleName>
    <requiredInstallFiles>
        <folder source="Data" destination="" />
    </requiredInstallFiles>
    <installSteps order="Explicit">
        <installStep name="Options">
            <optionalFileGroups order="Explicit">
                <group name="Game" type="SelectExactlyOne">
                    <plugins order="Explicit">
                        <plugin name="Skyrim Special Edition">
                            <description>SSE / AE</description>
                            <files>
                                <folder source="SkyrimSE" destination="" />
                            </files>
                            <typeDescriptor><type name="Recommended" /></typeDescriptor>
                        </plugin>
                        <plugin name="Skyrim VR">
                            <description>VR</description>
                            <files>
                                <folder source="SkyrimVR" destination="" />
                            </files>
                            <typeDescriptor><type name="Optional" /></typeDescriptor>
                        </plugin>
                    </plugins>
                </group>
                <group name="Plugin" type="SelectExactlyOne">
                    <plugins order="Explicit">
                        <plugin name="ESP">
                            <description>Regular plugin</description>
                            <files><folder source="ESP" destination="" /></files>
                            <typeDescriptor><type name="Recommended" /></typeDescriptor>
                        </plugin>
                        <plugin name="ESL">
                            <description>ESL-flagged plugin</description>
                            <files><folder source="ESL" destination="" /></files>
                            <typeDescriptor><type name="Optional" /></typeDescriptor>
                        </plugin>
                    </plugins>
                </group>
                <group name="Scripts" type="SelectExactlyOne">
                    <plugins order="Explicit">
                        <plugin name="BSA">
                            <description>Packed scripts</description>
                            <files><folder source="BSA" destination="" /></files>
                            <typeDescriptor><type name="Recommended" /></typeDescriptor>
                        </plugin>
                        <plugin name="Loose">
                            <description>Loose scripts</description>
                            <files><folder source="Loose" destination="" /></files>
                            <typeDescriptor><type name="Optional" /></typeDescriptor>
                        </plugin>
                    </plugins>
                </group>
            </optionalFileGroups>
        </installStep>
    </installSteps>
</config>
"#;

    fn create_mcm_helper_archive_tree(root: &Path) {
        let files: &[&str] = &[
            "Data/Interface/Translations/MCMHelper_english.txt",
            "Data/Interface/Translations/MCMHelper_french.txt",
            "Data/MCM/Config/MCMHelper/config.json",
            "Data/SKSE/Plugins/MCMHelper/settings.ini",
            "ESP/MCMHelper.esp",
            "ESL/MCMHelper.esp",
            "BSA/MCMHelper.bsa",
            "Loose/Scripts/MCM_ConfigBase.pex",
            "SkyrimSE/SKSE/Plugins/MCMHelper.dll",
            "SkyrimVR/SKSE/Plugins/MCMHelper.dll",
            "fomod/info.xml",
        ];
        for f in files {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, f.as_bytes()).unwrap();
        }
        std::fs::write(root.join("fomod").join("ModuleConfig.xml"), MCM_HELPER_XML).unwrap();
    }

    #[test]
    fn mcm_helper_fomod_without_choices_stages_variant_payload() {
        // Archive extracted to a temp dir (with a wrapper folder, as many
        // Nexus archives have).
        let extracted = tempfile::tempdir().unwrap();
        let archive_root = extracted.path().join("MCM Helper");
        create_mcm_helper_archive_tree(&archive_root);

        // Staging copies everything under find_data_root(). Before the fix
        // this picked `Data/`, dropping fomod/ and every option folder.
        let data_root = crate::installer::find_data_root(extracted.path());
        assert_eq!(data_root, archive_root);

        let staging = tempfile::tempdir().unwrap();
        for entry in walkdir::WalkDir::new(&data_root)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
        {
            let rel = entry.path().strip_prefix(&data_root).unwrap();
            let dest = staging.path().join(rel);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::copy(entry.path(), &dest).unwrap();
        }

        // Same calls stage_and_deploy makes for a mod with no manifest
        // choices and no saved recipe.
        let installer = fomod::parse_fomod(staging.path())
            .unwrap()
            .expect("FOMOD must be detected in staging");
        let selections = fomod::get_default_selections(&installer, None, None);
        let fomod_files = fomod::get_files_for_selections(&installer, &selections, None, None);
        assert!(fomod_files.len() > installer.required_files.len());

        let staged = apply_fomod_to_staging(staging.path(), &fomod_files)
            .expect("FOMOD layout applied");

        for expected in [
            "MCMHelper.esp",
            "MCMHelper.bsa",
            "SKSE/Plugins/MCMHelper.dll",
            "Interface/Translations/MCMHelper_english.txt",
            "MCM/Config/MCMHelper/config.json",
        ] {
            assert!(
                staged.iter().any(|f| f == expected),
                "missing {} in {:?}",
                expected,
                staged
            );
            assert!(staging.path().join(expected).is_file(), "{} not on disk", expected);
        }
        // The SE DLL variant was chosen, not VR; loose scripts not chosen.
        assert_eq!(
            std::fs::read_to_string(staging.path().join("SKSE/Plugins/MCMHelper.dll")).unwrap(),
            "SkyrimSE/SKSE/Plugins/MCMHelper.dll"
        );
        assert!(!staged.iter().any(|f| f.contains("MCM_ConfigBase.pex")));
        assert!(!staged.iter().any(|f| f.to_lowercase().starts_with("fomod/")));
    }
}
