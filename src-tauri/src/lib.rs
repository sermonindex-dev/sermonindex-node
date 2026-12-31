//! Sermon Downloader - native side.
//!
//! One job: stream sermon files to a folder the user chooses, keep track of
//! what is there, and copy files out under readable names. Nothing is shared,
//! uploaded or listened for.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tauri::Manager;
use tauri::menu::{MenuBuilder, SubmenuBuilder};

/// Process-global override for where downloaded sermons are written.
/// When `None`, downloads default to `~/.sermonindex/downloads`. Seed nodes
/// pick a large external drive via `set_storage_dir`, which sets this (and
/// persists it to settings.json). `const Mutex::new` is valid since Rust
/// 1.63; this crate targets 1.77, so it compiles.
static STORAGE_OVERRIDE: StdMutex<Option<PathBuf>> = StdMutex::new(None);

/// Suffix for in-progress writes. Appended AFTER the real extension
/// (`<id>.mp3.part`) so it does not match `\.(mp3|mp4)$` anywhere.
const PART_SUFFIX: &str = ".part";

/// Hosts a sermon may be downloaded from. Same shape as the `fetch_text` /
/// `download_speaker_image` allowlists: a native command that writes an
/// arbitrary URL to disk is a real risk, so the URL is constrained to the two
/// sermon CDNs and the Archive.org download path the catalog builds from.
const DOWNLOAD_ALLOWED_PREFIXES: &[&str] = &["https://archive.org/download/"];

/// Get the app data directory for storing sermon files and catalog data
fn get_app_data_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".sermonindex")
}

/// The directory downloaded sermons are written to. Honours the storage
/// override (chosen drive) if one is set; otherwise the default downloads dir.
/// Every command that touches the downloads folder routes through this so that
/// changing the storage location takes effect everywhere at once.
fn downloads_dir() -> PathBuf {
    if let Ok(guard) = STORAGE_OVERRIDE.lock() {
        if let Some(p) = guard.as_ref() {
            return p.clone();
        }
    }
    get_app_data_dir().join("downloads")
}

// ── Local storage sharding ──────────────────────────────────────────────────
// Group downloaded files into subfolders by the first two alphanumeric chars of
// their id (the filename stem), e.g. downloads/ar/aRkm….mp3. A flat folder of
// 33k+ files is slow to enumerate — badly so on the exFAT external drives seed
// nodes use, and FAT32 has a hard ~65k-per-folder limit. Sharding keeps any one
// folder to a few thousand entries.
//
// This is a LOCAL detail only. A single-file torrent's `name` is the basename,
// so the folder a file lives in NEVER affects the infohash — the swarm identity
// is byte-for-byte identical whether the file is stored flat or sharded. The
// seed path points librqbit at the shard folder so it verifies existing bytes
// instead of re-fetching them.

/// Two-character shard folder name for a given filename.
pub(crate) fn shard_for(filename: &str) -> String {
    let stem = std::path::Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let mut chars = stem.chars().filter(|c| c.is_ascii_alphanumeric());
    let a = chars.next().unwrap_or('0').to_ascii_lowercase();
    let b = chars.next().unwrap_or('0').to_ascii_lowercase();
    let mut s = String::with_capacity(2);
    s.push(a);
    s.push(b);
    s
}

/// Reduce a caller-supplied filename to its final path component, neutralizing
/// any directory traversal (`..`, absolute paths). Sermon files are always a
/// bare `<id>.<ext>`, so this never changes legitimate input — it just prevents
/// a crafted `filename` from escaping the downloads folder.
fn leaf(filename: &str) -> String {
    std::path::Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

/// Path a NEW download should be written to (sharded), creating the shard dir.
fn target_path(filename: &str) -> PathBuf {
    let name = leaf(filename);
    let dir = downloads_dir().join(shard_for(&name));
    let _ = fs::create_dir_all(&dir);
    dir.join(name)
}

/// Resolve an EXISTING download, tolerant of both layouts: prefer the sharded
/// path, fall back to the legacy flat path (files downloaded before sharding),
/// and if neither exists yet return the sharded target so callers can create it.
fn resolve_path(filename: &str) -> PathBuf {
    let name = leaf(filename);
    let sharded = downloads_dir().join(shard_for(&name)).join(&name);
    if sharded.exists() {
        return sharded;
    }
    let flat = downloads_dir().join(&name);
    if flat.exists() {
        return flat;
    }
    sharded
}

// ── Atomic file writes ──────────────────────────────────────────────────────
// Writing straight to the final path means a force-quit or power loss mid-write
// leaves a TRUNCATED file sitting at the real filename. `check_file_exists`
// then reports it as present and the catalog's orphan-adoption pass marks it as
// a completed download — a silently corrupt sermon that never self-heals.
//
// So every writer here stages into a sibling `<final>.part`, fsyncs it, and
// only then renames it into place. Rename within a filesystem is atomic on both
// Unix and Windows: the final name either doesn't exist or is the complete file.
//
// `.part` is deliberately chosen so a leftover staging file from a crash cannot
// be mistaken for a sermon by anything downstream — see PART_SUFFIX below.

/// The staging path for a given final path.
fn part_path(final_path: &std::path::Path) -> PathBuf {
    let mut name = final_path.file_name().unwrap_or_default().to_os_string();
    name.push(PART_SUFFIX);
    final_path.with_file_name(name)
}

/// Rename `tmp` onto `final_path`, tolerating an existing destination.
///
/// On Unix `rename(2)` replaces the destination atomically. On WINDOWS
/// `fs::rename` FAILS if the destination already exists, so we remove it first
/// and retry. That remove+rename window is not itself atomic, but the file
/// being replaced is a already-complete file we are intentionally overwriting
/// (a re-download), and the partial data never appears under the final name —
/// which is the property this whole exercise is protecting. Doing better would
/// need `ReplaceFileW`/`MoveFileExW` from the `windows` crate, which is not a
/// dependency (see check_disk_space for the same tradeoff).
fn atomic_rename(tmp: &std::path::Path, final_path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        match fs::rename(tmp, final_path) {
            Ok(()) => Ok(()),
            Err(e) => {
                if final_path.exists() {
                    fs::remove_file(final_path)?;
                    fs::rename(tmp, final_path)
                } else {
                    Err(e)
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, final_path)
    }
}

/// fsync a file at `path` (durability before the rename).
fn fsync_path(path: &std::path::Path) -> std::io::Result<()> {
    let f = fs::File::open(path)?;
    f.sync_all()
}

/// Write `bytes` to `final_path` atomically: stage -> fsync -> rename.
/// The `.part` file is removed on every error path so failures never litter the
/// folder. Returns the on-disk length of the finished file.
fn atomic_write(final_path: &std::path::Path, bytes: &[u8]) -> Result<u64, String> {
    use std::io::Write;
    let tmp = part_path(final_path);
    // Best-effort clean-up of a stale staging file from a previous crash.
    let _ = fs::remove_file(&tmp);

    let write_result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to write file: {}", e));
    }

    if let Err(e) = atomic_rename(&tmp, final_path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to finalize file: {}", e));
    }

    fs::metadata(final_path)
        .map(|m| m.len())
        .map_err(|e| format!("Failed to stat written file: {}", e))
}

/// Atomic write for text payloads (catalog.json, settings.json, …).
fn atomic_write_str(final_path: &std::path::Path, data: &str) -> Result<u64, String> {
    atomic_write(final_path, data.as_bytes())
}

/// What the save commands report back: where the file landed and how many bytes
/// are ACTUALLY on disk (read back with `fs::metadata` after the rename, not
/// counted from the network stream), so a short or failed write is visible to
/// the caller instead of being silently recorded as a complete download.
#[derive(Serialize)]
struct SavedFile {
    path: String,
    size: u64,
}

/// Get the downloads storage path
#[tauri::command]
fn get_storage_path() -> Result<String, String> {
    let path = downloads_dir();
    // Ensure the directory exists
    fs::create_dir_all(&path).map_err(|e| format!("Failed to create storage dir: {}", e))?;
    Ok(path.to_string_lossy().to_string())
}

/// Merge ONE key into settings.json, preserving everything else.
///
/// Read-modify-write on the same file the frontend's save_settings/load_settings
/// commands use. Passing `Value::Null` removes the key, which is how a setting
/// returns to "unset" rather than being stored as a zero that later readers have
/// to special-case.
///
/// The write is atomic (`atomic_write_str`), so a crash mid-save cannot leave a
/// truncated settings.json — which would silently reset every setting at once,
/// including the storage directory a seed node depends on.
fn persist_setting(key: &str, value_to_set: serde_json::Value) -> Result<(), String> {
    let settings_path = get_app_data_dir().join("settings.json");
    fs::create_dir_all(settings_path.parent().unwrap())
        .map_err(|e| format!("Failed to create dir: {}", e))?;
    let mut value: serde_json::Value = if settings_path.exists() {
        let text = fs::read_to_string(&settings_path)
            .map_err(|e| format!("Failed to read settings: {}", e))?;
        serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if !value.is_object() {
        value = serde_json::json!({});
    }
    if let Some(obj) = value.as_object_mut() {
        if value_to_set.is_null() {
            obj.remove(key);
        } else {
            obj.insert(key.to_string(), value_to_set);
        }
    }
    let serialized = serde_json::to_string_pretty(&value)
        .map_err(|e| format!("Failed to serialize settings: {}", e))?;
    atomic_write_str(&settings_path, &serialized)
        .map_err(|e| format!("Failed to write settings: {}", e))?;
    Ok(())
}

/// Persist the chosen storage directory into settings.json (key "storage_dir").
fn persist_storage_dir_setting(path: &str) -> Result<(), String> {
    persist_setting("storage_dir", serde_json::Value::String(path.to_string()))
}

/// Set the storage directory downloads are written to. Validates the path,
/// creates it, updates the process-global override, and persists it to
/// settings.json so it survives restarts. Only affects FUTURE downloads —
/// existing files are intentionally left where they are.
#[tauri::command]
fn set_storage_dir(path: String) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Storage path is empty".to_string());
    }
    let dir = PathBuf::from(trimmed);
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create storage dir: {}", e))?;
    // Update the in-memory override so all downloads_dir() callers pick it up.
    if let Ok(mut guard) = STORAGE_OVERRIDE.lock() {
        *guard = Some(dir.clone());
    } else {
        return Err("Failed to update storage override".to_string());
    }
    // Persist so the choice survives a restart (used by the setup closure).
    persist_storage_dir_setting(trimmed)?;
    Ok(dir.to_string_lossy().to_string())
}

/// Get the storage directory downloads are currently written to.
#[tauri::command]
fn get_storage_dir() -> String {
    downloads_dir().to_string_lossy().to_string()
}

/// Save a downloaded sermon file to disk from base64-encoded data
/// Using base64 to avoid massive JSON arrays that crash IPC for large files.
///
/// Writes atomically (`<file>.part` -> fsync -> rename) and returns the REAL
/// on-disk byte length, so the caller can verify the write instead of trusting
/// the byte count it received over the network.
#[tauri::command]
fn save_sermon_file(filename: String, data_b64: String) -> Result<SavedFile, String> {
    use base64::Engine;
    // Sharded write target (creates downloads/<shard>/ as needed).
    let file_path = target_path(&filename);
    let bytes = base64::engine::general_purpose::STANDARD.decode(&data_b64)
        .map_err(|e| format!("Failed to decode base64: {}", e))?;
    let size = atomic_write(&file_path, &bytes)?;
    Ok(SavedFile { path: file_path.to_string_lossy().to_string(), size })
}

/// Create/truncate the staging file for chunked writing (used for large files).
///
/// The bytes accumulate in `<file>.part`; the real filename does not appear
/// until `finalize_sermon_file` renames it, so an interrupted chunked download
/// can never be adopted as a complete sermon. Returns the FINAL path (unchanged
/// from before) — that is what the caller wants to record once it completes.
#[tauri::command]
fn create_sermon_file(filename: String) -> Result<String, String> {
    // Sharded write target (creates downloads/<shard>/ as needed).
    let file_path = target_path(&filename);
    let tmp = part_path(&file_path);
    // Create or truncate the staging file
    fs::File::create(&tmp).map_err(|e| format!("Failed to create file: {}", e))?;
    Ok(file_path.to_string_lossy().to_string())
}

/// Append a base64-encoded chunk to the in-progress staging file.
/// Returns the total bytes staged so far (was `()`), so a caller can track
/// progress and cross-check the final size.
#[tauri::command]
fn append_sermon_chunk(filename: String, chunk_b64: String) -> Result<u64, String> {
    use base64::Engine;
    use std::io::Write;
    let tmp = part_path(&resolve_path(&filename));
    let bytes = base64::engine::general_purpose::STANDARD.decode(&chunk_b64)
        .map_err(|e| format!("Failed to decode base64 chunk: {}", e))?;
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&tmp)
        .map_err(|e| format!("Failed to open file for append: {}", e))?;
    if let Err(e) = file.write_all(&bytes) {
        // Don't leave a half-written staging file behind on a failed download.
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to append chunk: {}", e));
    }
    let written = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok(written)
}

/// Complete a chunked write: fsync the staging file and rename it onto the real
/// filename. MUST be called after the last `append_sermon_chunk` — until it is,
/// the sermon does not exist under its real name.
///
/// Idempotent: if the staging file is already gone but the final file exists
/// (e.g. a retried call), it just reports the existing file's size.
/// Returns the path and the REAL on-disk byte length.
#[tauri::command]
fn finalize_sermon_file(filename: String) -> Result<SavedFile, String> {
    let file_path = target_path(&filename);
    let tmp = part_path(&file_path);

    if !tmp.exists() {
        // Already finalized? Report the real file. Otherwise this is a genuine
        // "nothing was ever written" error and must not look like success.
        let existing = resolve_path(&filename);
        if existing.exists() {
            let size = fs::metadata(&existing)
                .map(|m| m.len())
                .map_err(|e| format!("Failed to stat file: {}", e))?;
            return Ok(SavedFile { path: existing.to_string_lossy().to_string(), size });
        }
        return Err("No in-progress download to finalize".to_string());
    }

    if let Err(e) = fsync_path(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to flush file: {}", e));
    }
    if let Err(e) = atomic_rename(&tmp, &file_path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to finalize file: {}", e));
    }
    let size = fs::metadata(&file_path)
        .map(|m| m.len())
        .map_err(|e| format!("Failed to stat written file: {}", e))?;
    Ok(SavedFile { path: file_path.to_string_lossy().to_string(), size })
}

/// Abandon an in-progress chunked write, deleting the staging file.
/// Safe to call unconditionally from a download's error path.
#[tauri::command]
fn abort_sermon_file(filename: String) -> Result<(), String> {
    let tmp = part_path(&target_path(&filename));
    if tmp.exists() {
        fs::remove_file(&tmp).map_err(|e| format!("Failed to remove partial file: {}", e))?;
    }
    Ok(())
}

// ── Native streaming download ───────────────────────────────────────────────
// The JS path above accumulates the WHOLE file as chunks in the webview, copies
// it into a second full-size Uint8Array, base64-encodes it (+33%) and pushes it
// back over IPC. Peak memory is ~2x the file size on a machine that may be a
// Raspberry Pi seed node holding 500 GB of video.
//
// `stream_sermon_file` does the download here instead: socket -> `<file>.part`
// -> fsync -> atomic rename, one chunk in memory at a time, no base64 anywhere.
// The chunked commands above are retained as a fallback (see downloadManager.js)
// and are still the only path when running in a plain browser.

fn download_url_allowed(url: &str) -> bool {
    DOWNLOAD_ALLOWED_PREFIXES.iter().any(|p| url.starts_with(p))
}

/// A source answering with one of these simply doesn't have the file - retrying
/// it is pointless. Mirrors NON_RETRYABLE_STATUS in downloadManager.js.
fn status_is_fatal_source(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 410 | 451)
}

/// Result of one streaming attempt.
///
/// NOTE: a failed *download* is reported as `Ok(StreamOutcome { ok: false, .. })`,
/// not `Err`. The retry / backoff / source-alternation machinery deliberately
/// stays in downloadManager.js (it is well tested and understands Retry-After,
/// jitter and dead sources), so this command's job is to report faithfully what
/// happened - status, raw Retry-After, whether the source is dead, whether the
/// bytes on disk can be resumed - and let JS decide. `Err` is reserved for
/// caller error (URL not allowed), which is not retryable by anyone.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct StreamOutcome {
    /// True only when the file was fully received, fsynced and renamed into place.
    ok: bool,
    /// Final path (only when `ok`).
    path: String,
    /// REAL on-disk size read back with `fs::metadata` after the rename - never
    /// the byte count off the network. The integrity layer records this.
    size: u64,
    /// Bytes staged in `<file>.part` by this attempt (including resumed bytes).
    received: u64,
    /// Total size the server reported, 0 when unknown.
    total: u64,
    /// Whether the staged bytes can be continued with a Range request.
    resumable: bool,
    /// HTTP status, 0 for a transport-level failure.
    status: u16,
    /// Raw `Retry-After` header, parsed on the JS side (which already handles
    /// both the seconds and the HTTP-date form).
    retry_after: String,
    /// 404/403/... - the caller should drop this source rather than retry it.
    fatal_source: bool,
    /// The throughput watchdog gave up on this source: it is connected and
    /// sending, just uselessly slowly. Distinct from `fatal_source` — the source
    /// HAS the file and may be fine later, so it is not dropped, only skipped.
    /// The caller should go straight to the other source (resuming from
    /// `received`) rather than retrying this one, which cannot help.
    slow_source: bool,
    /// The download was cancelled via `cancel_sermon_download`.
    cancelled: bool,
    /// Empty when `ok`.
    error: String,
}

/// Stream `url` into `<final_path>.part`, then fsync + atomically rename.
///
/// Nothing is ever buffered whole: chunks go straight from the socket to the
/// staging file, so peak memory is one chunk regardless of file size. The
/// staging contract is the same one `finalize_sermon_file` implements - the
/// real filename only appears via `atomic_rename` once every byte has landed.
///
/// Deliberately free of tauri types so it can be compile-verified outside the
/// app (tauri needs webkit2gtk, which the dev sandbox doesn't have). The
/// progress callback is `dyn FnMut + Send` because it is held across awaits
/// inside a tauri command, whose future must be `Send`.
async fn stream_url_to_part(
    url: &str,
    final_path: &std::path::Path,
    resume: bool,
    limit_bps: u64,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: &mut (dyn FnMut(u64, u64) + Send),
) -> StreamOutcome {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;

    let mut out = StreamOutcome::default();
    let tmp = part_path(final_path);

    // Only trust an existing `.part` when the caller explicitly asked to resume
    // (i.e. a retry of the SAME url within one source). A fresh attempt starts
    // clean, exactly like `create_sermon_file` truncating the staging file.
    let mut start = if resume {
        fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0)
    } else {
        let _ = fs::remove_file(&tmp);
        0
    };

    let client = match reqwest::Client::builder()
        // Connect timeout only for the handshake; a large file legitimately
        // takes a long time, so there is no whole-request timeout. The read
        // timeout turns a silently stalled socket into a retryable error
        // instead of a download that hangs forever.
        .connect_timeout(std::time::Duration::from_secs(60))
        .read_timeout(std::time::Duration::from_secs(120))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            out.error = format!("HTTP client error: {e}");
            return out;
        }
    };

    let mut req = client.get(url);
    if start > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={start}-"));
    }

    let mut resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            out.error = format!("Network error: {e}");
            out.received = start;
            out.resumable = start > 0;
            return out;
        }
    };

    let status = resp.status().as_u16();
    out.status = status;
    if let Some(v) = resp.headers().get(reqwest::header::RETRY_AFTER) {
        if let Ok(s) = v.to_str() {
            out.retry_after = s.to_string();
        }
    }
    if !resp.status().is_success() {
        // 416 means our `.part` is at or past the end of the file - it is not a
        // valid resume point, so drop it and let the next attempt start clean.
        if status == 416 {
            let _ = fs::remove_file(&tmp);
        }
        out.fatal_source = status_is_fatal_source(status);
        out.error = format!("HTTP {status}");
        return out;
    }

    let accept_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false);
    let content_length = resp.content_length().unwrap_or(0);

    // 206 = the server honoured our Range and we append. Anything else (a 200
    // to a Range request means the server ignored it) restarts the file.
    let appending = status == 206 && start > 0;
    if !appending {
        start = 0;
    }
    let total = if appending {
        // Content-Range: bytes <start>-<end>/<total>
        resp.headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next().and_then(|t| t.trim().parse::<u64>().ok()))
            .unwrap_or(if content_length > 0 { start + content_length } else { 0 })
    } else {
        content_length
    };
    out.total = total;
    out.resumable = accept_ranges || appending;

    let open = if appending {
        tokio::fs::OpenOptions::new().append(true).open(&tmp).await
    } else {
        tokio::fs::File::create(&tmp).await
    };
    let mut file = match open {
        Ok(f) => f,
        Err(e) => {
            out.error = format!("Failed to open staging file: {e}");
            return out;
        }
    };

    let mut written = start;
    // Throttle baseline is per-ATTEMPT, matching the JS limiter it replaces:
    // measuring from the start of the whole download would wave through an
    // unthrottled burst after every backoff.
    let throttle_start = std::time::Instant::now();
    let throttle_base = written;
    let mut last_progress = std::time::Instant::now();
    on_progress(written, total);

    // ── Throughput watchdog ─────────────────────────────────────────────────
    // `read_timeout` above catches a socket that goes completely silent. It
    // cannot catch the case that actually cost operators whole nights: a source
    // that keeps sending, politely and continuously, at a speed that will never
    // finish the file — while a fast copy sits unused at the other source.
    //
    // Thresholds are the CLI's (download.rs), on purpose. The floor respects an
    // operator's own `limit_bps`: someone who capped the app at 30 KB/s is
    // getting what they asked for, and reading their setting as a failure would
    // abandon every source and fail the file.
    const SLOW_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
    const SLOW_FOR: std::time::Duration = std::time::Duration::from_secs(30);
    const SLOW_GRACE_BYTES: u64 = 1024 * 1024;
    let rate_floor: u64 = if limit_bps > 0 {
        (50 * 1024).min(limit_bps / 2)
    } else {
        50 * 1024
    };
    // Below ~4 KB/s no measurement here can tell a throttle from a stall, so
    // the check turns itself off rather than guess.
    let watch_rate = rate_floor >= 4096;
    let mut got_this_attempt: u64 = 0;
    let mut window_start = std::time::Instant::now();
    let mut window_bytes: u64 = 0;
    let mut slow_for = std::time::Duration::ZERO;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = file.flush().await;
            out.cancelled = true;
            out.received = written;
            out.error = "Cancelled".to_string();
            return out;
        }
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                let _ = file.flush().await;
                out.received = written;
                // Whatever landed stays in `.part`, so the next attempt resumes
                // from here if the server supports Range.
                out.error = format!("Connection dropped at {written} bytes: {e}");
                return out;
            }
        };
        if let Err(e) = file.write_all(&chunk).await {
            let _ = file.flush().await;
            out.received = written;
            out.error = format!("Failed to write to disk: {e}");
            return out;
        }
        written += chunk.len() as u64;
        got_this_attempt += chunk.len() as u64;
        window_bytes += chunk.len() as u64;

        // Rolling-window rate check — see the watchdog note above. Measured over
        // windows so one slow chunk proves nothing and a burst cannot mask a
        // sustained crawl, and only once enough has arrived to mean anything.
        let w_elapsed = window_start.elapsed();
        if w_elapsed >= SLOW_WINDOW {
            let bps = (window_bytes as f64 / w_elapsed.as_secs_f64()) as u64;
            if watch_rate && got_this_attempt >= SLOW_GRACE_BYTES && bps < rate_floor {
                slow_for += w_elapsed;
                if slow_for >= SLOW_FOR {
                    let _ = file.flush().await;
                    out.received = written;
                    out.slow_source = true;
                    // Everything received stays in `.part`: the other source
                    // resumes from here with a Range request rather than
                    // starting the file over.
                    out.error = format!(
                        "Source too slow ({} KB/s) at {written} bytes - switching source",
                        bps / 1024
                    );
                    return out;
                }
            } else {
                slow_for = std::time::Duration::ZERO;
            }
            window_start = std::time::Instant::now();
            window_bytes = 0;
        }

        // ~10 progress events/sec - enough for a smooth bar, not enough to
        // flood the IPC channel or React's state updates.
        if last_progress.elapsed() >= std::time::Duration::from_millis(100) {
            last_progress = std::time::Instant::now();
            on_progress(written, total);
        }

        if limit_bps > 0 {
            let elapsed = throttle_start.elapsed().as_secs_f64();
            let target = (written - throttle_base) as f64 / limit_bps as f64;
            if target > elapsed {
                tokio::time::sleep(std::time::Duration::from_secs_f64(target - elapsed)).await;
            }
        }
    }

    out.received = written;
    on_progress(written, total);

    if let Err(e) = file.flush().await {
        out.error = format!("Failed to flush file: {e}");
        return out;
    }
    drop(file);

    // Short body: keep the `.part` so the next attempt resumes into it.
    if total > 0 && written < total {
        let pct = (written as f64 / total as f64 * 100.0).round() as u64;
        out.error = format!("Incomplete download: got {written} of {total} bytes ({pct}%)");
        return out;
    }

    if let Err(e) = fsync_path(&tmp) {
        let _ = fs::remove_file(&tmp);
        out.error = format!("Failed to flush file: {e}");
        return out;
    }
    if let Err(e) = atomic_rename(&tmp, final_path) {
        let _ = fs::remove_file(&tmp);
        out.error = format!("Failed to finalize file: {e}");
        return out;
    }
    // The only size worth recording is the one the filesystem reports.
    match fs::metadata(final_path) {
        Ok(m) => out.size = m.len(),
        Err(e) => {
            out.error = format!("Failed to stat written file: {e}");
            return out;
        }
    }
    out.ok = true;
    out.path = final_path.to_string_lossy().to_string();
    out
}

/// Cancellation registry: `<filename> -> flag`, set by `cancel_sermon_download`
/// and polled by the streaming loop. `HashMap::new` is not const, so this is a
/// `OnceLock` rather than a plain `static Mutex`.
fn active_downloads(
) -> &'static StdMutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>> {
    static MAP: std::sync::OnceLock<
        StdMutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

/// Progress event payload (`sermon-download-progress`).
#[derive(Serialize, Clone)]
struct DownloadProgress {
    filename: String,
    received: u64,
    total: u64,
}

/// Download `url` straight to `<downloads>/<shard>/<filename>` without ever
/// holding the file in memory.
///
/// `resume` = continue an existing `.part` with a Range request (used by the
/// caller's retry loop for the SAME source); false truncates and starts clean.
/// `limit_bps` is the user's download-speed setting in bytes/sec (0 = unlimited).
///
/// Progress is emitted as `sermon-download-progress` ~10x/sec.
#[tauri::command]
async fn stream_sermon_file(
    app: tauri::AppHandle,
    url: String,
    filename: String,
    resume: bool,
    limit_bps: u64,
) -> Result<StreamOutcome, String> {
    use tauri::Emitter;

    if !download_url_allowed(&url) {
        return Err("URL not allowed".to_string());
    }
    // Sharded write target (creates downloads/<shard>/ as needed) - the same
    // path create_sermon_file / finalize_sermon_file use.
    let final_path = target_path(&filename);
    let key = leaf(&filename);

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    match active_downloads().lock() {
        Ok(mut map) => {
            map.insert(key.clone(), cancel.clone());
        }
        Err(_) => return Err("Download registry unavailable".to_string()),
    }

    let progress_key = key.clone();
    let mut on_progress = move |received: u64, total: u64| {
        // Best-effort: a failed emit must never abort a download in progress.
        let _ = app.emit(
            "sermon-download-progress",
            DownloadProgress { filename: progress_key.clone(), received, total },
        );
    };

    let outcome =
        stream_url_to_part(&url, &final_path, resume, limit_bps, &cancel, &mut on_progress).await;

    if let Ok(mut map) = active_downloads().lock() {
        map.remove(&key);
    }
    Ok(outcome)
}

/// Ask an in-flight `stream_sermon_file` to stop. Returns true if a matching
/// download was found. The `.part` is left in place; the caller's error path
/// removes it via `abort_sermon_file`, exactly as for the chunked path.
#[tauri::command]
fn cancel_sermon_download(filename: String) -> bool {
    let key = leaf(&filename);
    if let Ok(map) = active_downloads().lock() {
        if let Some(flag) = map.get(&key) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            return true;
        }
    }
    false
}

/// Check if a downloaded file exists on disk
#[tauri::command]
fn check_file_exists(filename: String) -> bool {
    // Sharded location OR legacy flat location.
    resolve_path(&filename).exists()
}

/// List all downloaded files on disk
#[tauri::command]
fn list_downloaded_files() -> Result<Vec<String>, String> {
    let path = downloads_dir();
    if !path.exists() {
        return Ok(vec![]);
    }
    let mut files = vec![];
    let mut seen = std::collections::HashSet::new();
    if let Ok(entries) = fs::read_dir(&path) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    // Legacy flat file in the downloads root.
                    if let Some(name) = entry.file_name().to_str() {
                        // Never surface an in-progress write: the caller treats
                        // this listing as proof a download is complete.
                        if name.ends_with(PART_SUFFIX) {
                            continue;
                        }
                        if seen.insert(name.to_string()) {
                            files.push(name.to_string());
                        }
                    }
                } else if meta.is_dir() {
                    // One level deep: a shard subfolder (downloads/<shard>/<file>).
                    // Skip "speaker-images" — those are exported portraits, not
                    // sermon files, and must never be mistaken for one.
                    if entry.file_name().to_str() == Some("speaker-images") {
                        continue;
                    }
                    if let Ok(sub) = fs::read_dir(entry.path()) {
                        for e2 in sub.flatten() {
                            if let Ok(m2) = e2.metadata() {
                                if m2.is_file() {
                                    if let Some(n2) = e2.file_name().to_str() {
                                        if n2.ends_with(PART_SUFFIX) {
                                            continue;
                                        }
                                        if seen.insert(n2.to_string()) {
                                            files.push(n2.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(files)
}

/// Bring the main window back to the user: un-minimize FIRST, then show, then
/// focus. Order matters — a window that was minimized (yellow button / taskbar)
/// is still "visible" as far as `show()` is concerned, so `show()` alone is a
/// no-op and the window appears stuck in the Dock/taskbar. Every path that
/// restores the window (tray menu, tray click, Dock reopen, second launch)
/// routes through here so they all behave identically.
fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Get disk usage of the sermon downloads directory
#[tauri::command]
fn get_storage_usage() -> Result<StorageInfo, String> {
    let path = downloads_dir();
    if !path.exists() {
        return Ok(StorageInfo {
            bytes: 0,
            formatted: "0 B".to_string(),
            file_count: 0,
        });
    }

    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;

    fn walk_dir(dir: &std::path::Path, total: &mut u64, count: &mut u64) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        *total += meta.len();
                        *count += 1;
                    } else if meta.is_dir() {
                        walk_dir(&entry.path(), total, count);
                    }
                }
            }
        }
    }

    walk_dir(&path, &mut total_bytes, &mut file_count);

    Ok(StorageInfo {
        bytes: total_bytes,
        formatted: format_bytes(total_bytes),
        file_count,
    })
}

#[derive(Serialize, Deserialize)]
struct StorageInfo {
    bytes: u64,
    formatted: String,
    file_count: u64,
}

fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let k = 1024_f64;
    let i = (bytes as f64).log(k).floor() as usize;
    let i = i.min(units.len() - 1);
    format!("{:.1} {}", bytes as f64 / k.powi(i as i32), units[i])
}

/// Get the app version
#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Open a folder in the system file manager
#[tauri::command]
fn open_folder(path: String) -> Result<(), String> {
    use std::process::Command;

    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {}", e))?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {}", e))?;
    }
    Ok(())
}

/// Open a downloaded file in the OS default application (e.g. QuickTime for
/// video). Used for videos whose codec the in-app WebView player can't decode
/// (Opus-in-MP4) but which native players handle fine. Resolves the file in the
/// downloads folder (shard- or flat-aware).
#[tauri::command]
fn open_downloaded_file(filename: String) -> Result<(), String> {
    use std::process::Command;
    let path = resolve_path(&filename);
    if !path.exists() {
        return Err("File not found".to_string());
    }
    let p = path.to_string_lossy().to_string();
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(&p).spawn().map_err(|e| format!("Failed to open file: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd").args(["/C", "start", "", &p]).spawn().map_err(|e| format!("Failed to open file: {}", e))?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(&p).spawn().map_err(|e| format!("Failed to open file: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("Only http(s) URLs allowed".to_string());
    }
    use std::process::Command;
    #[cfg(target_os = "macos")]
    let res = Command::new("open").arg(&url).spawn();
    #[cfg(target_os = "windows")]
    let res = Command::new("cmd").args(["/C", "start", "", &url]).spawn();
    #[cfg(target_os = "linux")]
    let res = Command::new("xdg-open").arg(&url).spawn();
    res.map_err(|e| format!("Failed to open URL: {}", e))?;
    Ok(())
}

// ─── Global IPv6 discovery (for the inbound-reachability probe) ─────────────
//
// The node binds dual-stack `[::]:42800`, so on a connection with real IPv6 it
// can accept IPv6 peers even when IPv4 inbound is impossible (CGNAT: Starlink,
// T-Mobile Home Internet, most mobile broadband). To *measure* that honestly the
// edge probe has to dial our IPv6 address back, which means we first have to
// know which address the outside world should dial.

/// Delete a downloaded sermon file
#[tauri::command]
fn delete_sermon_file(filename: String) -> Result<(), String> {
    // Remove from BOTH possible layouts so a file can't linger in one and be
    // re-adopted as an orphan. Deletion is idempotent — absent is not an error.
    let name = leaf(&filename);
    let sharded = downloads_dir().join(shard_for(&name)).join(&name);
    let flat = downloads_dir().join(&name);
    for p in [&sharded, &flat] {
        if p.exists() {
            fs::remove_file(p).map_err(|e| format!("Failed to delete file: {}", e))?;
        }
    }
    // Also drop any staging file left by an interrupted write of this sermon,
    // so deleting really does reclaim the space. Best-effort: a missing or
    // locked .part must not fail the delete.
    for p in [&sharded, &flat] {
        let _ = fs::remove_file(part_path(p));
    }
    Ok(())
}

/// Get file size of a downloaded sermon (for integrity checks)
#[tauri::command]
fn get_file_size(filename: String) -> Result<u64, String> {
    let path = resolve_path(&filename);
    if !path.exists() {
        return Err("File not found".to_string());
    }
    let meta = fs::metadata(&path).map_err(|e| format!("Failed to read metadata: {}", e))?;
    Ok(meta.len())
}

/// Get the absolute file path of a downloaded sermon (for local playback via asset protocol)
#[tauri::command]
fn get_sermon_file_path(filename: String) -> Result<String, String> {
    let path = resolve_path(&filename);
    if !path.exists() {
        return Err("File not found".to_string());
    }
    Ok(path.to_string_lossy().to_string())
}

/// Sanitize a string so it's safe as a file/folder name on all platforms.
fn sanitize_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '-' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    let out = if trimmed.is_empty() { "Unknown".to_string() } else { trimmed };
    truncate_on_char_boundary(out, 120)
}

/// Truncate a String to at most `max_bytes` bytes WITHOUT splitting a UTF-8
/// character. `String::truncate` takes a BYTE index and PANICS when that index
/// is not a character boundary — reachable from export_sermon/export_speaker for
/// any title with accents, curly quotes, Greek or Hebrew that happens to land a
/// multi-byte char across the cut point. Pure-ASCII input is unaffected (every
/// byte index is a boundary), so behaviour there is byte-for-byte identical.
fn truncate_on_char_boundary(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    // Walk back to the nearest boundary at or below max_bytes. `is_char_boundary`
    // is O(1) and index 0 is always a boundary, so this stops within 3 steps.
    // (`str::floor_char_boundary` would do this, but it is not stable on the
    // 1.85 floor this crate pins in Cargo.toml.)
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

/// The base folder exports are written into (Desktop, or home if no Desktop).
fn export_base_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let desktop = home.join("Desktop");
    if desktop.exists() { desktop } else { home }
}

/// Export ONE downloaded sermon into Desktop/<Speaker>/<Title>.<ext>.
/// Copies (not hardlinks) so it works across drives; returns the speaker folder.
#[tauri::command]
fn export_sermon(filename: String, speaker: String, title: String) -> Result<String, String> {
    let src = resolve_path(&filename);
    if !src.exists() {
        return Err("Source file not found".to_string());
    }
    let ext = std::path::Path::new(&filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp3")
        .to_string();
    let dir = export_base_dir().join(sanitize_name(&speaker));
    fs::create_dir_all(&dir).map_err(|e| format!("create dir: {e}"))?;
    let dest = dir.join(format!("{}.{}", sanitize_name(&title), ext));
    fs::copy(&src, &dest).map_err(|e| format!("Failed to export: {e}"))?;
    Ok(dir.to_string_lossy().to_string())
}

#[derive(Deserialize)]
struct ExportItem {
    filename: String,
    title: String,
}

#[derive(Serialize)]
struct ExportResult {
    folder: String,
    exported: usize,
    failed: usize,
}

/// Export ALL of a speaker's downloaded sermons into one Desktop/<Speaker>/ folder,
/// each named <Title>.<ext>. Titles that collide get the file id appended so
/// nothing is silently overwritten. Missing source files are counted as failed
/// rather than aborting the whole batch.
#[tauri::command]
fn export_speaker(speaker: String, items: Vec<ExportItem>) -> Result<ExportResult, String> {
    let dir = export_base_dir().join(sanitize_name(&speaker));
    fs::create_dir_all(&dir).map_err(|e| format!("create dir: {e}"))?;
    let mut exported = 0usize;
    let mut failed = 0usize;
    for it in &items {
        let src = resolve_path(&it.filename);
        if !src.exists() {
            failed += 1;
            continue;
        }
        let path = std::path::Path::new(&it.filename);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("mp3").to_string();
        let base = sanitize_name(&it.title);
        let mut dest = dir.join(format!("{}.{}", base, ext));
        if dest.exists() {
            // Disambiguate duplicate titles with the (unique) file id stem.
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("copy");
            dest = dir.join(format!("{} [{}].{}", base, stem, ext));
        }
        match fs::copy(&src, &dest) {
            Ok(_) => exported += 1,
            Err(_) => failed += 1,
        }
    }
    Ok(ExportResult {
        folder: dir.to_string_lossy().to_string(),
        exported,
        failed,
    })
}

/// Free bytes at `path` on Unix, via `df -k`. Unchanged from the original
/// implementation — this is the well-tested path and stays byte-for-byte.
#[cfg(unix)]
fn available_bytes_at(path: &str) -> Result<u64, String> {
    use std::process::Command;

    // Use 'df' on macOS/Linux to check available space
    let output = Command::new("df")
        .arg("-k")
        .arg(path)
        .output()
        .map_err(|e| format!("Failed to check disk space: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();

    if lines.len() < 2 {
        return Err("Could not parse disk space info".to_string());
    }

    // Parse the second line (first is header)
    let parts: Vec<&str> = lines[1].split_whitespace().collect();
    if parts.len() < 4 {
        return Err("Could not parse disk space info".to_string());
    }

    let available_kb: u64 = parts[3].parse().unwrap_or(0);
    Ok(available_kb * 1024)
}

/// Reduce a Windows path to its volume root (`C:\`), which is what
/// `fsutil volume diskfree` expects. UNC and other shapes pass through.
#[cfg(windows)]
fn windows_volume_root(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && (bytes[0] as char).is_ascii_alphabetic() {
        return format!("{}:\\", bytes[0] as char);
    }
    path.to_string()
}

/// Parse the free-byte count out of `fsutil volume diskfree` output.
///
/// The label wording, the ordering and the thousands separator all vary by
/// Windows version AND by system locale, so keying off any English label would
/// be fragile. Instead: take every "<label> : <number>" line, keep the digits
/// (dropping the trailing human-readable "( 14.5 GB)" and any separator), and
/// return the MINIMUM. fsutil prints free, total and quota-free; free <= total
/// and quota-free <= free always hold, so the minimum is the conservative
/// answer — it can under-report headroom but can never over-report it, which is
/// the right failure direction for a "do you have room?" guard.
#[cfg(windows)]
fn parse_fsutil_diskfree(stdout: &str) -> Option<u64> {
    let mut candidates: Vec<u64> = Vec::new();
    for line in stdout.lines() {
        let rhs = match line.split_once(':') {
            Some((_, r)) => r,
            None => continue,
        };
        let rhs = rhs.split('(').next().unwrap_or("");
        let digits: String = rhs.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        if let Ok(n) = digits.parse::<u64>() {
            candidates.push(n);
        }
    }
    candidates.into_iter().min()
}

/// Free bytes at `path` on Windows, via `fsutil volume diskfree`.
///
/// TRADEOFF: `GetDiskFreeSpaceExW` would be the correct call, but the `windows`
/// crate is NOT a dependency of this crate and neither is `sysinfo` (checked
/// Cargo.toml) — pulling in either just for this one number is a large new
/// dependency on the build, so we shell out instead. `fsutil` is preferred over
/// `cmd /C dir` because `dir`'s output is heavily locale-dependent prose,
/// whereas fsutil emits a stable "label : number" grid that survives
/// translation (see parse_fsutil_diskfree). fsutil ships with every supported
/// Windows and needs no elevation for `volume diskfree`.
#[cfg(windows)]
fn available_bytes_at(path: &str) -> Result<u64, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    // CREATE_NO_WINDOW — without it a console window flashes on every check.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let root = windows_volume_root(path);
    let output = Command::new("fsutil")
        .args(["volume", "diskfree", &root])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to check disk space: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_fsutil_diskfree(&stdout).ok_or_else(|| {
        log::warn!("[Disk] Could not parse fsutil output for {}: {:?}", root, stdout);
        "Could not parse disk space info".to_string()
    })
}

/// Check available disk space at a given path
#[tauri::command]
fn check_disk_space(path: String) -> Result<DiskSpaceInfo, String> {
    let available_bytes = available_bytes_at(&path)?;
    let available_tb = available_bytes as f64 / (1024.0 * 1024.0 * 1024.0 * 1024.0);

    Ok(DiskSpaceInfo {
        available_bytes,
        available_formatted: format_bytes(available_bytes),
        available_tb: format!("{:.2}", available_tb),
        has_enough: available_bytes >= 600_000_000_000, // 600 GB (library measured ~437 GB actual + headroom)
    })
}

#[derive(Serialize, Deserialize)]
struct DiskSpaceInfo {
    available_bytes: u64,
    available_formatted: String,
    available_tb: String,
    has_enough: bool,
}

// ============================================================
// BitTorrent Tauri Commands — exposed to the frontend via invoke()
// ============================================================

/// A plain menu bar. On macOS the Edit menu is what makes Copy and Paste work
/// inside the window at all, so it stays.
fn install_menu(app: &tauri::AppHandle) {
    let build = || -> tauri::Result<()> {
        let app_menu = SubmenuBuilder::new(app, "Sermon Downloader")
            .about(None)
            .separator()
            .hide()
            .hide_others()
            .show_all()
            .separator()
            .quit()
            .build()?;
        let edit_menu = SubmenuBuilder::new(app, "Edit")
            .undo()
            .redo()
            .separator()
            .cut()
            .copy()
            .paste()
            .select_all()
            .build()?;
        let window_menu = SubmenuBuilder::new(app, "Window")
            .minimize()
            .maximize()
            .separator()
            .close_window()
            .build()?;
        let menu = MenuBuilder::new(app)
            .items(&[&app_menu, &edit_menu, &window_menu])
            .build()?;
        app.set_menu(menu)?;
        Ok(())
    };
    if let Err(e) = build() {
        log::warn!("could not install the menu bar: {e}");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Only one copy at a time: launching again just brings the window forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = get_app_data_dir();
            let _ = fs::create_dir_all(data_dir.join("downloads"));

            // Restore the folder the user chose for downloads, if any.
            let settings_path = data_dir.join("settings.json");
            if let Ok(text) = fs::read_to_string(&settings_path) {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(dir) = value.get("storage_dir").and_then(|v| v.as_str()) {
                        let dir = dir.trim();
                        if !dir.is_empty() {
                            let path = PathBuf::from(dir);
                            let _ = fs::create_dir_all(&path);
                            if let Ok(mut guard) = STORAGE_OVERRIDE.lock() {
                                *guard = Some(path);
                            }
                        }
                    }
                }
            }

            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(if cfg!(debug_assertions) { log::LevelFilter::Debug } else { log::LevelFilter::Info })
                    .build(),
            )?;
            install_menu(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_storage_path,
            set_storage_dir,
            get_storage_dir,
            get_storage_usage,
            get_app_version,
            check_disk_space,
            open_folder,
            open_downloaded_file,
            open_url,
            save_sermon_file,
            create_sermon_file,
            append_sermon_chunk,
            finalize_sermon_file,
            abort_sermon_file,
            stream_sermon_file,
            cancel_sermon_download,
            check_file_exists,
            list_downloaded_files,
            delete_sermon_file,
            get_file_size,
            get_sermon_file_path,
            export_sermon,
            export_speaker,
        ])
        .run(tauri::generate_context!())
        .expect("error while running the Sermon Downloader");
}
