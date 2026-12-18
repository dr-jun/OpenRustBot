//! Attachment store, kept original copies, upload ownership, and team-file path validation
//! (`server/attachments.ts`, `server/attachment-originals.ts`, `server/host/member-uploads.ts`,
//! `server/host/team-files.ts`, `server/routes/team-files.ts`, F29 / K211).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const FILE_MAX_BYTES: usize = 100 * 1024 * 1024;
pub const PREVIEW_MAX_BYTES: usize = 25 * 1024 * 1024;
pub const DEFAULT_ATTACHMENTS_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub const CLOUD_HOME_ATTACHMENTS_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const KEEP_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const KEPT_TOTAL_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const ATTACHMENT_PARTIAL_MAX_AGE_MS: u64 = 60 * 60 * 1000;
pub const ATTACHMENT_CLEAR_MIN_AGE_MS: u64 = 10 * 60 * 1000;
pub const XMIND_MIME: &str = "application/vnd.xmind.workbook";

const GENERIC_FILE_MIME: &str = "application/octet-stream";
const GENERIC_FILE_EXTENSION: &str = ".bin";
const MAX_RECENT_OWNERS: usize = 1_000;

static PARTIAL_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\.openmaus-upload-[0-9a-f-]+-[0-9a-f-]+\.partial$")
        .expect("static regex compiles")
});

static UPLOAD_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        .expect("static regex compiles")
});

static ENCODED_SEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)%(?:00|2f|5c)").expect("static regex compiles"));

static SHORT_EXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.[a-z0-9]{1,10}$").expect("static regex compiles"));

static READABLE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9-]+\.(png|jpg|jpeg|gif|webp|mp3|wav)$").expect("static regex compiles")
});

static UPLOADED_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]+\.[A-Za-z0-9]{1,10}$").expect("static regex"));

static STORED_DOC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\.([a-z0-9]+)$",
    )
    .expect("static regex compiles")
});

static RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^bytes=(\d*)-(\d*)$").expect("static regex compiles"));

const KEPT_DOC_EXTENSIONS: &[&str] = &[
    "md", "txt", "csv", "tsv", "json", "rtf", "doc", "docx", "odt", "xls", "xlsx", "ods", "ppt",
    "pptx", "odp",
];

const KNOWN_ATTACHMENT_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".gif", ".webp", ".mp4", ".webm", ".mov", ".opus", ".ogg", ".mp3", ".m4a",
    ".aac", ".wav", ".flac", ".txt", ".md", ".csv", ".tsv", ".json", ".pdf", ".rtf", ".doc",
    ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".odt", ".ods", ".odp", ".zip", ".rar", ".7z",
    ".tar", ".gz", ".tgz", ".bz2", ".xz", ".bin",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentError {
    pub status: u16,
    pub message: String,
}

impl AttachmentError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAttachment {
    pub path: String,
    pub mime: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedFile {
    pub path: String,
    pub name: String,
    pub mime: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageUsage {
    pub used_bytes: u64,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearReport {
    pub removed: usize,
    pub freed_bytes: u64,
    pub failed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRange {
    None,
    Unsatisfiable,
    Range { start: u64, end: u64 },
}

/// `attachmentsMaxBytes(env)` (`server/attachments.ts:30-35`).
pub fn attachments_max_bytes(env: &HashMap<String, String>) -> u64 {
    if let Some(raw) = env.get("OMB_ATTACHMENTS_MAX_BYTES") {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && let Ok(parsed) = trimmed.parse::<u64>()
            && parsed > 0
            && parsed <= 9_007_199_254_740_991
        {
            return parsed;
        }
    }
    if matches!(
        env.get("OMB_CLOUD_ROLE").map(String::as_str),
        Some("home" | "team")
    ) {
        CLOUD_HOME_ATTACHMENTS_MAX_BYTES
    } else {
        DEFAULT_ATTACHMENTS_MAX_BYTES
    }
}

fn format_store_limit(bytes: u64) -> String {
    let mb = ((bytes as f64) / (1024.0 * 1024.0)).round() as u64;
    if mb >= 1 {
        format!("{mb} MB")
    } else {
        format!("{bytes} bytes")
    }
}

pub fn normalized_mime(mime: Option<&str>) -> Option<String> {
    let raw = mime?;
    let base = raw.split(';').next()?.trim().to_ascii_lowercase();
    if base.is_empty() { None } else { Some(base) }
}

/// `extensionForMime(mime)` (`server/attachments.ts:124-127`).
pub fn extension_for_mime(mime: Option<&str>) -> Option<&'static str> {
    let base = normalized_mime(mime)?;
    match base.as_str() {
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/gif" => Some(".gif"),
        "image/webp" => Some(".webp"),
        _ => None,
    }
}

/// `extensionForFileMime(mime)` (`server/attachments.ts:418-421`).
pub fn extension_for_file_mime(mime: Option<&str>) -> Option<&'static str> {
    let base = normalized_mime(mime)?;
    match base.as_str() {
        "video/mp4" => Some(".mp4"),
        "video/webm" | "audio/webm" => Some(".webm"),
        "video/quicktime" => Some(".mov"),
        "audio/opus" => Some(".opus"),
        "audio/ogg" => Some(".ogg"),
        "audio/mpeg" => Some(".mp3"),
        "audio/mp4" | "audio/x-m4a" => Some(".m4a"),
        "audio/aac" => Some(".aac"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some(".wav"),
        "audio/flac" | "audio/x-flac" => Some(".flac"),
        "text/plain" => Some(".txt"),
        "text/markdown" => Some(".md"),
        "text/csv" => Some(".csv"),
        "text/tab-separated-values" => Some(".tsv"),
        "application/json" => Some(".json"),
        "application/pdf" => Some(".pdf"),
        "application/rtf" | "text/rtf" => Some(".rtf"),
        "application/msword" => Some(".doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some(".docx"),
        "application/vnd.ms-excel" => Some(".xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some(".xlsx"),
        "application/vnd.ms-powerpoint" => Some(".ppt"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some(".pptx")
        }
        "application/vnd.oasis.opendocument.text" => Some(".odt"),
        "application/vnd.oasis.opendocument.spreadsheet" => Some(".ods"),
        "application/vnd.oasis.opendocument.presentation" => Some(".odp"),
        "application/zip" | "application/x-zip-compressed" => Some(".zip"),
        "application/vnd.rar" | "application/x-rar-compressed" => Some(".rar"),
        "application/x-7z-compressed" => Some(".7z"),
        "application/x-tar" => Some(".tar"),
        "application/gzip" | "application/x-gzip" => Some(".gz"),
        "application/x-compressed-tar" => Some(".tgz"),
        "application/x-bzip2" => Some(".bz2"),
        "application/x-xz" => Some(".xz"),
        _ => None,
    }
}

/// `validateAttachmentUploadId` (`server/attachments.ts:133-140`).
pub fn validate_attachment_upload_id(
    value: Option<&str>,
) -> Result<Option<String>, AttachmentError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let normalized = auth_rs::js::trim(raw).to_ascii_lowercase();
    if !UPLOAD_ID_RE.is_match(&normalized) {
        return Err(AttachmentError::new(400, "uploadId must be a UUID"));
    }
    Ok(Some(normalized))
}

pub fn is_uploaded_name(name: &str) -> bool {
    UPLOADED_NAME_RE.is_match(name)
}

pub fn is_kept_document_name(name: &str) -> bool {
    let Some(caps) = STORED_DOC_RE.captures(name) else {
        return false;
    };
    let ext = caps[1].to_ascii_lowercase();
    KEPT_DOC_EXTENSIONS.contains(&ext.as_str())
}

/// `sanitizeSharedFileName(name, mime)` (`server/attachments.ts:425-449`).
pub fn sanitize_shared_file_name(name: &str, mime: &str) -> Result<String, AttachmentError> {
    let nfkc: String = name.nfkc().collect();
    let normalized = auth_rs::js::trim(&nfkc);
    if normalized.is_empty() {
        return Err(AttachmentError::new(400, "name is required"));
    }
    if normalized.encode_utf16().count() > 512 {
        return Err(AttachmentError::new(400, "name is too long"));
    }
    if normalized.contains('/') || normalized.contains('\\') || ENCODED_SEP_RE.is_match(normalized)
    {
        return Err(AttachmentError::new(
            400,
            "name must be a filename, not a path",
        ));
    }

    let dot = normalized.rfind('.');
    let own = match dot {
        Some(idx) if idx > 0 => normalized[idx..].to_ascii_lowercase(),
        _ => String::new(),
    };
    let extension = if let Some(ext) = extension_for_file_mime(Some(mime)) {
        ext.to_owned()
    } else if SHORT_EXT_RE.is_match(&own) {
        own
    } else {
        String::new()
    };
    let without_extension = match dot {
        Some(idx) if idx > 0 && !extension.is_empty() => &normalized[..idx],
        _ => normalized,
    };

    let safe_characters: String = without_extension
        .chars()
        .map(|ch| {
            let code = ch as u32;
            if code <= 31 || code == 127 || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();

    let trimmed_leading = safe_characters.trim_start_matches('.');
    let trimmed_trailing =
        trimmed_leading.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let mut collapsed = String::with_capacity(trimmed_trailing.len());
    let mut in_space = false;
    for ch in trimmed_trailing.chars() {
        if ch.is_whitespace() {
            if !in_space {
                collapsed.push(' ');
                in_space = true;
            }
        } else {
            collapsed.push(ch);
            in_space = false;
        }
    }
    let stem = auth_rs::js::trim(&collapsed);
    let bounded_stem: String = stem.chars().take(180).collect();
    if bounded_stem.is_empty() {
        return Err(AttachmentError::new(
            400,
            "name must contain visible characters",
        ));
    }
    Ok(format!("{bounded_stem}{extension}"))
}

/// `parseAudioRange(header, size)` (`server/attachments.ts:779-799`).
pub fn parse_audio_range(header: Option<&str>, size: u64) -> AudioRange {
    let Some(raw) = header.map(auth_rs::js::trim).filter(|s| !s.is_empty()) else {
        return AudioRange::None;
    };
    let Some(caps) = RANGE_RE.captures(raw) else {
        return AudioRange::None;
    };
    let raw_start = &caps[1];
    let raw_end = &caps[2];
    if raw_start.is_empty() {
        if raw_end.is_empty() {
            return AudioRange::None;
        }
        // In JS `Number(rawEnd)` for `\d+` is `0` iff all digits are `'0'`, and any huge digit
        // string (> u64::MAX, even `Infinity`) clamps `Math.max(0, size - suffix)` to `0`.
        if raw_end.bytes().all(|b| b == b'0') || size == 0 {
            return AudioRange::Unsatisfiable;
        }
        let suffix = raw_end.parse::<u64>().unwrap_or(u64::MAX);
        return AudioRange::Range {
            start: size.saturating_sub(suffix),
            end: size - 1,
        };
    }
    let Ok(start) = raw_start.parse::<u64>() else {
        return AudioRange::Unsatisfiable;
    };
    if start >= size {
        return AudioRange::Unsatisfiable;
    }
    if raw_end.is_empty() {
        return AudioRange::Range {
            start,
            end: size - 1,
        };
    }
    let Ok(end) = raw_end.parse::<u64>() else {
        return AudioRange::Range {
            start,
            end: size - 1,
        };
    };
    if end < start {
        return AudioRange::None;
    }
    AudioRange::Range {
        start,
        end: end.min(size - 1),
    }
}

/// `keptAttachmentNames(urls, paths)` (`server/attachments.ts:231-239`).
pub fn kept_attachment_names<'a>(
    urls: impl IntoIterator<Item = Option<&'a str>>,
    paths: impl IntoIterator<Item = Option<&'a str>>,
) -> HashSet<String> {
    let mut kept = HashSet::new();
    for url in urls.into_iter().flatten() {
        if let Some(name) = url.strip_prefix("/api/attachments/") {
            kept.insert(name.to_owned());
        }
    }
    for path in paths.into_iter().flatten() {
        let normalized = path.replace('\\', "/");
        if let Some(name) = normalized.rsplit('/').next()
            && !name.is_empty()
        {
            kept.insert(name.to_owned());
        }
    }
    kept
}

fn mime_for_attachment_ext(ext: &str) -> &'static str {
    match ext {
        ".png" => "image/png",
        ".jpg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".mp3" => "audio/mpeg",
        ".wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

fn ensure_dir_0700(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Atomically creates `path` with mode `0o600` and writes via `write_fn`.
///
/// If writing or flushing fails after the file was created, removes the partial file before
/// returning the error (`server/attachments.ts:546, 651`).
fn write_exclusive_0600_with<F>(path: &Path, write_fn: F) -> std::io::Result<()>
where
    F: FnOnce(&mut fs::File) -> std::io::Result<()>,
{
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    if let Err(err) = write_fn(&mut file) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

fn write_exclusive_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_exclusive_0600_with(path, |file| {
        file.write_all(bytes)?;
        file.flush()
    })
}

fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let data = fs::read(path)?;
    Ok(sha256_bytes(&data))
}

fn stat_size_if_file(path: &Path) -> Option<u64> {
    let meta = fs::metadata(path).ok()?;
    meta.is_file().then_some(meta.len())
}

fn kept_originals_bytes(kept_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(kept_dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = fs::metadata(entry.path())
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn drop_kept_originals(names: &[String], kept_dir: &Path) {
    for name in names {
        if !is_kept_document_name(name) {
            continue;
        }
        let _ = fs::remove_file(kept_dir.join(name));
    }
}

fn drop_orphan_kept_originals(attachments_dir: &Path, kept_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(kept_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.ends_with(".partial") || attachments_dir.join(name_str).exists() {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn keep_uploaded_original(path: &Path, kept_dir: &Path, total_limit: u64) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if !is_kept_document_name(name) {
        return;
    }
    let target = kept_dir.join(name);
    if target.exists() {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let size = meta.len();
    if size > KEEP_MAX_BYTES {
        return;
    }
    if ensure_dir_0700(kept_dir).is_err() {
        return;
    }
    // Evict oldest copies until `used + size <= total_limit`.
    if let Ok(entries) = fs::read_dir(kept_dir) {
        let mut files: Vec<(PathBuf, u64, u64)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let m = fs::metadata(&p).ok()?;
                m.is_file().then_some((p, m.len(), mtime_ms(&m)))
            })
            .collect();
        let mut used: u64 = files.iter().map(|(_, s, _)| *s).sum();
        files.sort_by_key(|(_, _, at)| *at);
        for (p, s, _) in files {
            if used.saturating_add(size) <= total_limit {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                used = used.saturating_sub(s);
            }
        }
    }
    let partial = kept_dir.join(format!("{name}.{}.partial", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let bytes = fs::read(path)?;
        write_exclusive_0600(&partial, &bytes)?;
        fs::rename(&partial, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
}

fn drop_box_upload_copies(names: &[String], data_dir: &Path) {
    if names.is_empty() {
        return;
    }
    let root = data_dir.join("box-uploads");
    let Ok(bots) = fs::read_dir(&root) else {
        return;
    };
    for bot_entry in bots.flatten() {
        let Ok(threads) = fs::read_dir(bot_entry.path()) else {
            continue;
        };
        for thread_entry in threads.flatten() {
            for name in names {
                let _ = fs::remove_file(thread_entry.path().join(name));
            }
        }
    }
}

#[derive(Default)]
struct UploadOwners {
    order: VecDeque<String>,
    map: HashMap<String, String>,
}

impl UploadOwners {
    fn note(&mut self, uploader: &str, name: &str) {
        if self.map.remove(name).is_some()
            && let Some(pos) = self.order.iter().position(|n| n == name)
        {
            self.order.remove(pos);
        }
        self.order.push_back(name.to_owned());
        self.map.insert(name.to_owned(), uploader.to_owned());
        while self.order.len() > MAX_RECENT_OWNERS {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    fn owns(&self, uploader: &str, name: &str) -> bool {
        self.map.get(name).is_some_and(|owner| owner == uploader)
    }
}

struct StoreAccounting {
    committed_bytes: Option<u64>,
    owners: UploadOwners,
}

pub struct AttachmentStore {
    data_dir: PathBuf,
    attachments_dir: PathBuf,
    kept_originals_dir: PathBuf,
    max_bytes: u64,
    offer_clear: bool,
    state: Mutex<StoreAccounting>,
}

impl AttachmentStore {
    pub fn new(data_dir: PathBuf, max_bytes: u64) -> Self {
        let attachments_dir = data_dir.join("attachments");
        let kept_originals_dir = data_dir.join("attachment-originals");
        Self {
            data_dir,
            attachments_dir,
            kept_originals_dir,
            max_bytes,
            offer_clear: true,
            state: Mutex::new(StoreAccounting {
                committed_bytes: None,
                owners: UploadOwners::default(),
            }),
        }
    }

    pub fn attachments_dir(&self) -> &Path {
        &self.attachments_dir
    }

    pub fn kept_originals_dir(&self) -> &Path {
        &self.kept_originals_dir
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn ensure_attachments_dir(&self) -> std::io::Result<()> {
        ensure_dir_0700(&self.attachments_dir)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, StoreAccounting> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn scan_usage_and_cleanup(&self, now: u64) -> (u64, usize) {
        let _ = self.ensure_attachments_dir();
        let Ok(entries) = fs::read_dir(&self.attachments_dir) else {
            return (0, 0);
        };
        let mut bytes = 0u64;
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if PARTIAL_NAME.is_match(&name_str)
                && now.saturating_sub(mtime_ms(&meta)) >= ATTACHMENT_PARTIAL_MAX_AGE_MS
            {
                if fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            } else {
                bytes = bytes.saturating_add(meta.len());
            }
        }
        (bytes, removed)
    }

    /// `cleanupStaleAttachmentPartials` (`server/attachments.ts:183-188`).
    pub fn cleanup_stale_partials(&self, now: Option<u64>) -> usize {
        let mut guard = self.lock_state();
        let (bytes, removed) = self.scan_usage_and_cleanup(now.unwrap_or_else(now_ms));
        guard.committed_bytes = Some(bytes);
        removed
    }

    fn committed_bytes_locked(&self, guard: &mut StoreAccounting) -> u64 {
        if let Some(bytes) = guard.committed_bytes {
            return bytes;
        }
        let (bytes, _) = self.scan_usage_and_cleanup(now_ms());
        guard.committed_bytes = Some(bytes);
        bytes
    }

    fn check_quota_locked(
        &self,
        guard: &mut StoreAccounting,
        required: u64,
    ) -> Result<(), AttachmentError> {
        let mut used = self.committed_bytes_locked(guard);
        if used.saturating_add(required) > self.max_bytes {
            guard.committed_bytes = None;
            used = self.committed_bytes_locked(guard);
        }
        if used.saturating_add(required) > self.max_bytes {
            let suffix = if self.offer_clear {
                ". Clear old attachments in Settings → General."
            } else {
                ""
            };
            return Err(AttachmentError::new(
                507,
                format!(
                    "attachments storage is full ({} limit){suffix}",
                    format_store_limit(self.max_bytes)
                ),
            ));
        }
        Ok(())
    }

    fn cleanup_partials_for_upload(&self, guard: &mut StoreAccounting, upload_id: &str) {
        let _ = self.ensure_attachments_dir();
        let prefix = format!(".openmaus-upload-{upload_id}-");
        let Ok(entries) = fs::read_dir(&self.attachments_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with(&prefix) || !PARTIAL_NAME.is_match(&name_str) {
                continue;
            }
            let path = entry.path();
            let size = if guard.committed_bytes.is_some() {
                fs::metadata(&path).map_or(0, |m| m.len())
            } else {
                0
            };
            if fs::remove_file(&path).is_ok()
                && let Some(committed) = guard.committed_bytes.as_mut()
            {
                *committed = committed.saturating_sub(size);
            }
        }
    }

    fn committed_path_for_upload(
        &self,
        upload_id: &str,
        extension: &str,
    ) -> Result<Option<PathBuf>, AttachmentError> {
        let _ = self.ensure_attachments_dir();
        let exact = self.attachments_dir.join(format!("{upload_id}{extension}"));
        if stat_size_if_file(&exact).is_some() {
            return Ok(Some(exact));
        }
        for other in KNOWN_ATTACHMENT_EXTENSIONS {
            if *other == extension {
                continue;
            }
            if stat_size_if_file(&self.attachments_dir.join(format!("{upload_id}{other}")))
                .is_some()
            {
                return Err(AttachmentError::new(
                    409,
                    "uploadId was already used for another content type",
                ));
            }
        }
        Ok(None)
    }

    /// `attachmentStorageUsage()` (`server/attachments.ts:224-227`).
    pub fn storage_usage(&self) -> StorageUsage {
        let mut guard = self.lock_state();
        guard.committed_bytes = None;
        let used = self
            .committed_bytes_locked(&mut guard)
            .saturating_add(kept_originals_bytes(&self.kept_originals_dir));
        StorageUsage {
            used_bytes: used,
            max_bytes: self.max_bytes,
        }
    }

    /// `clearAttachments(kept, now)` (`server/attachments.ts:252-278`).
    pub fn clear_attachments(&self, kept: &HashSet<String>, now: Option<u64>) -> ClearReport {
        let mut guard = self.lock_state();
        let _ = self.ensure_attachments_dir();
        let cutoff = now.unwrap_or_else(now_ms);
        let mut removed = 0usize;
        let mut freed_bytes = 0u64;
        let mut failed = 0usize;
        let mut gone = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.attachments_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if PARTIAL_NAME.is_match(name_str) || kept.contains(name_str) {
                    continue;
                }
                let path = entry.path();
                match fs::metadata(&path) {
                    Ok(meta) => {
                        if cutoff.saturating_sub(mtime_ms(&meta)) < ATTACHMENT_CLEAR_MIN_AGE_MS {
                            continue;
                        }
                        let size = meta.len();
                        match fs::remove_file(&path) {
                            Ok(()) => {
                                gone.push(name_str.to_owned());
                                removed += 1;
                                freed_bytes = freed_bytes.saturating_add(size);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => failed += 1,
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => failed += 1,
                }
            }
        }
        drop_box_upload_copies(&gone, &self.data_dir);
        drop_kept_originals(&gone, &self.kept_originals_dir);
        drop_orphan_kept_originals(&self.attachments_dir, &self.kept_originals_dir);
        guard.committed_bytes = None;
        ClearReport {
            removed,
            freed_bytes,
            failed,
        }
    }

    pub fn note_upload(&self, uploader: &str, name: &str) {
        self.lock_state().owners.note(uploader, name);
    }

    pub fn owns_upload(&self, uploader: &str, name: &str) -> bool {
        self.lock_state().owners.owns(uploader, name)
    }

    /// `saveImageUpload(bytes, mime, uploadId)` (`server/attachments.ts:610-662, 720-730`).
    pub fn save_image_upload(
        &self,
        bytes: &[u8],
        mime: &str,
        requested_upload_id: Option<&str>,
    ) -> Result<SavedAttachment, AttachmentError> {
        let Some(ext) = extension_for_mime(Some(mime)) else {
            return Err(AttachmentError::new(400, "unsupported image type"));
        };
        if bytes.is_empty() {
            return Err(AttachmentError::new(400, "empty image"));
        }
        if bytes.len() > IMAGE_MAX_BYTES {
            return Err(AttachmentError::new(
                413,
                format!("image exceeds {IMAGE_MAX_BYTES} bytes"),
            ));
        }
        let upload_id = validate_attachment_upload_id(requested_upload_id)?;
        let normalized_type = normalized_mime(Some(mime)).unwrap_or_else(|| mime.to_owned());

        let mut guard = self.lock_state();
        self.ensure_attachments_dir()
            .map_err(|e| AttachmentError::new(500, e.to_string()))?;
        if let Some(ref uid) = upload_id {
            self.cleanup_partials_for_upload(&mut guard, uid);
            if let Some(existing) = self.committed_path_for_upload(uid, ext)? {
                let saved =
                    fs::read(&existing).map_err(|e| AttachmentError::new(500, e.to_string()))?;
                if saved != bytes {
                    return Err(AttachmentError::new(
                        409,
                        "uploadId was already used for different image bytes",
                    ));
                }
                return Ok(SavedAttachment {
                    path: existing.to_string_lossy().into_owned(),
                    mime: normalized_type,
                    bytes: bytes.len(),
                });
            }
        }

        self.check_quota_locked(&mut guard, bytes.len() as u64)?;
        let id = upload_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let name = format!("{id}{ext}");
        let path = self.attachments_dir.join(&name);
        let partial = self
            .attachments_dir
            .join(format!(".openmaus-upload-{id}-{}.partial", Uuid::new_v4()));

        if let Err(e) = write_exclusive_0600(&partial, bytes) {
            if partial.exists() && fs::remove_file(&partial).is_err() {
                guard.committed_bytes = None;
            }
            return Err(AttachmentError::new(500, e.to_string()));
        }
        match fs::hard_link(&partial, &path) {
            Ok(()) => {
                if let Some(committed) = guard.committed_bytes.as_mut() {
                    *committed = committed.saturating_add(bytes.len() as u64);
                }
                if fs::remove_file(&partial).is_err() {
                    guard.committed_bytes = None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let saved = fs::read(&path);
                let _ = fs::remove_file(&partial);
                let saved = saved.map_err(|err| AttachmentError::new(500, err.to_string()))?;
                if saved != bytes {
                    return Err(AttachmentError::new(
                        409,
                        "uploadId was already used for different image bytes",
                    ));
                }
            }
            Err(e) => {
                if fs::remove_file(&partial).is_err() {
                    guard.committed_bytes = None;
                }
                return Err(AttachmentError::new(500, e.to_string()));
            }
        }
        Ok(SavedAttachment {
            path: path.to_string_lossy().into_owned(),
            mime: normalized_type,
            bytes: bytes.len(),
        })
    }

    /// `saveFile(chunks, originalName, mime, options)` (`server/attachments.ts:452-555`).
    pub fn save_file_upload(
        &self,
        bytes: &[u8],
        original_name: &str,
        mime: &str,
        requested_upload_id: Option<&str>,
        expected_bytes: Option<u64>,
        keep_original: bool,
    ) -> Result<SavedFile, AttachmentError> {
        let known = extension_for_file_mime(Some(mime));
        let normalized = if known.is_some() {
            normalized_mime(Some(mime)).unwrap_or_else(|| GENERIC_FILE_MIME.to_owned())
        } else {
            GENERIC_FILE_MIME.to_owned()
        };
        let extension = known.unwrap_or(GENERIC_FILE_EXTENSION);
        let name = sanitize_shared_file_name(original_name, &normalized)?;
        let upload_id = validate_attachment_upload_id(requested_upload_id)?;
        if let Some(expected) = expected_bytes
            && expected > FILE_MAX_BYTES as u64
        {
            return Err(AttachmentError::new(
                413,
                format!("file exceeds {FILE_MAX_BYTES} bytes"),
            ));
        }

        let mut guard = self.lock_state();
        self.ensure_attachments_dir()
            .map_err(|e| AttachmentError::new(500, e.to_string()))?;
        if let Some(ref uid) = upload_id {
            self.cleanup_partials_for_upload(&mut guard, uid);
            if let Some(existing) = self.committed_path_for_upload(uid, extension)? {
                if bytes.len() > FILE_MAX_BYTES {
                    return Err(AttachmentError::new(
                        413,
                        format!("file exceeds {FILE_MAX_BYTES} bytes"),
                    ));
                }
                if bytes.is_empty() {
                    return Err(AttachmentError::new(400, "empty file"));
                }
                let existing_size = stat_size_if_file(&existing).unwrap_or(0);
                let existing_hash =
                    sha256_file(&existing).map_err(|e| AttachmentError::new(500, e.to_string()))?;
                if existing_size != bytes.len() as u64 || existing_hash != sha256_bytes(bytes) {
                    return Err(AttachmentError::new(
                        409,
                        "uploadId was already used for different file bytes",
                    ));
                }
                return Ok(SavedFile {
                    path: existing.to_string_lossy().into_owned(),
                    name,
                    mime: normalized,
                    bytes: bytes.len(),
                });
            }
        }

        if bytes.len() > FILE_MAX_BYTES {
            return Err(AttachmentError::new(
                413,
                format!("file exceeds {FILE_MAX_BYTES} bytes"),
            ));
        }
        if bytes.is_empty() {
            return Err(AttachmentError::new(400, "empty file"));
        }

        let reserve = expected_bytes.unwrap_or(0).max(bytes.len() as u64);
        self.check_quota_locked(&mut guard, reserve)?;

        let id = upload_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let path = self.attachments_dir.join(format!("{id}{extension}"));
        let partial = self
            .attachments_dir
            .join(format!(".openmaus-upload-{id}-{}.partial", Uuid::new_v4()));

        if let Err(e) = write_exclusive_0600(&partial, bytes) {
            if partial.exists() && fs::remove_file(&partial).is_err() {
                guard.committed_bytes = None;
            }
            return Err(AttachmentError::new(500, e.to_string()));
        }
        match fs::hard_link(&partial, &path) {
            Ok(()) => {
                if let Some(committed) = guard.committed_bytes.as_mut() {
                    *committed = committed.saturating_add(bytes.len() as u64);
                }
                if fs::remove_file(&partial).is_err() {
                    guard.committed_bytes = None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing_size = stat_size_if_file(&path).unwrap_or(0);
                let existing_hash = sha256_file(&path);
                let _ = fs::remove_file(&partial);
                let existing_hash =
                    existing_hash.map_err(|err| AttachmentError::new(500, err.to_string()))?;
                if existing_size != bytes.len() as u64 || existing_hash != sha256_bytes(bytes) {
                    return Err(AttachmentError::new(
                        409,
                        "uploadId was already used for different file bytes",
                    ));
                }
            }
            Err(e) => {
                if fs::remove_file(&partial).is_err() {
                    guard.committed_bytes = None;
                }
                return Err(AttachmentError::new(500, e.to_string()));
            }
        }
        if keep_original {
            keep_uploaded_original(&path, &self.kept_originals_dir, KEPT_TOTAL_MAX_BYTES);
        }
        Ok(SavedFile {
            path: path.to_string_lossy().into_owned(),
            name,
            mime: normalized,
            bytes: bytes.len(),
        })
    }

    /// `readAttachment(name)` (`server/attachments.ts:742-751`).
    pub fn read_attachment(&self, name: &str) -> Option<(Vec<u8>, &'static str)> {
        if !READABLE_NAME_RE.is_match(name) {
            return None;
        }
        let dot = name.rfind('.')?;
        let ext = &name[dot..];
        if ext == ".jpeg" {
            return None;
        }
        let path = self.attachments_dir.join(name);
        let bytes = fs::read(path).ok()?;
        Some((bytes, mime_for_attachment_ext(ext)))
    }

    /// `deleteAttachment(join(ATTACHMENTS_DIR, name))` (`server/attachments.ts:206-221`).
    pub fn delete_attachment_by_name(&self, name: &str) {
        let mut guard = self.lock_state();
        let path = self.attachments_dir.join(name);
        let size = if guard.committed_bytes.is_some() {
            fs::metadata(&path).map_or(0, |m| m.len())
        } else {
            0
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                if let Some(committed) = guard.committed_bytes.as_mut() {
                    *committed = committed.saturating_sub(size);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
        let names = [name.to_owned()];
        drop_box_upload_copies(&names, &self.data_dir);
        drop_kept_originals(&names, &self.kept_originals_dir);
    }

    /// `keptOriginal(path, ATTACHMENTS_DIR, KEPT_ORIGINALS_DIR)` (`server/attachment-originals.ts:75-80`).
    pub fn kept_original(&self, href_path: &str) -> Option<PathBuf> {
        let p = Path::new(href_path);
        let name = p.file_name()?.to_str()?;
        let parent = p.parent()?;
        let resolved_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let resolved_attachments = fs::canonicalize(&self.attachments_dir)
            .unwrap_or_else(|_| self.attachments_dir.clone());
        if resolved_parent != resolved_attachments || !is_kept_document_name(name) {
            return None;
        }
        let target = self.kept_originals_dir.join(name);
        target.exists().then_some(target)
    }
}

/// `teamFilePath(input)` (`server/host/team-files.ts:82-87`):
/// relative, `/`-separated, no `.` or `..`, no control characters or `\`, max 1024 chars / 255 per segment.
pub fn team_file_path(input: &str) -> Option<String> {
    if input.encode_utf16().count() > 1024 {
        return None;
    }
    if input
        .chars()
        .any(|c| (c as u32) <= 0x1f || (c as u32) == 0x7f || c == '\\')
    {
        return None;
    }
    let parts: Vec<&str> = input.split('/').filter(|part| !part.is_empty()).collect();
    for part in &parts {
        if *part == "."
            || *part == ".."
            || part.encode_utf16().count() > 255
            || auth_rs::js::trim(part).is_empty()
        {
            return None;
        }
    }
    Some(parts.join("/"))
}

/// `teamFileName(input)` (`server/host/team-files.ts:90-93`).
pub fn team_file_name(input: &str) -> Option<String> {
    let path = team_file_path(input)?;
    if path.is_empty() || path.contains('/') {
        None
    } else {
        Some(path)
    }
}

/// `teamFileType(name)` (`server/routes/team-files.ts:35-39`).
pub fn team_file_type(name: &str) -> (&'static str, bool) {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "txt" | "md" | "markdown" | "csv" | "tsv" | "json" | "log" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return ("application/octet-stream", false),
    };
    (mime, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orb-attach-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_shared_file_name_blocks_traversal_and_encoded_separators() {
        for bad in [
            "",
            "   ",
            "../secret.txt",
            "dir/file.txt",
            "dir\\file.txt",
            "..%2fsecret.txt",
            "..%2Fsecret.txt",
            "..%5csecret.txt",
            "null%00.txt",
            "...",
            "...",
            "..",
        ] {
            assert!(
                sanitize_shared_file_name(bad, "text/plain").is_err(),
                "expected refusal for {bad:?}"
            );
        }
        assert_eq!(
            sanitize_shared_file_name("report.txt", "text/plain").unwrap(),
            "report.txt"
        );
        // Known MIME overrides attacker's extension
        assert_eq!(
            sanitize_shared_file_name("evil.html", "text/plain").unwrap(),
            "evil.txt"
        );
        // Unknown MIME keeps short extension in display name only
        assert_eq!(
            sanitize_shared_file_name("archive.foo", "application/octet-stream").unwrap(),
            "archive.foo"
        );
        assert_eq!(
            sanitize_shared_file_name("bad:name*?.txt", "text/plain").unwrap(),
            "bad_name__.txt"
        );
    }

    #[test]
    fn team_file_path_and_name_reject_traversal_and_control_chars() {
        assert_eq!(team_file_path(""), Some(String::new()));
        assert_eq!(team_file_path("/docs//q1/"), Some("docs/q1".to_owned()));
        for bad in [
            "..", "a/../b", "a/./b", "a\\b", "a\0b", "a\nb", "a/\x7f", "   ", "a/   /b",
        ] {
            assert_eq!(team_file_path(bad), None, "expected None for {bad:?}");
        }
        assert_eq!(team_file_name("report.pdf"), Some("report.pdf".to_owned()));
        assert_eq!(team_file_name(""), None);
        assert_eq!(team_file_name("a/b.pdf"), None);
        assert_eq!(team_file_name(".."), None);
        assert_eq!(
            team_file_type("index.html"),
            ("application/octet-stream", false)
        );
        assert_eq!(
            team_file_type("notes.md"),
            ("text/plain; charset=utf-8", true)
        );
        assert_eq!(team_file_type("photo.png"), ("image/png", true));
    }

    #[test]
    fn parse_audio_range_matches_rfc9110_and_oracle() {
        assert_eq!(parse_audio_range(None, 100), AudioRange::None);
        assert_eq!(parse_audio_range(Some("items=0-5"), 100), AudioRange::None);
        assert_eq!(
            parse_audio_range(Some("bytes=0-1,2-3"), 100),
            AudioRange::None
        );
        assert_eq!(parse_audio_range(Some("bytes=-"), 100), AudioRange::None);
        assert_eq!(
            parse_audio_range(Some("bytes=-0"), 100),
            AudioRange::Unsatisfiable
        );
        assert_eq!(
            parse_audio_range(Some("bytes=-10"), 100),
            AudioRange::Range { start: 90, end: 99 }
        );
        assert_eq!(
            parse_audio_range(Some("bytes=0-9"), 100),
            AudioRange::Range { start: 0, end: 9 }
        );
        assert_eq!(
            parse_audio_range(Some("bytes=95-500"), 100),
            AudioRange::Range { start: 95, end: 99 }
        );
        assert_eq!(
            parse_audio_range(Some("bytes=100-"), 100),
            AudioRange::Unsatisfiable
        );
        assert_eq!(parse_audio_range(Some("bytes=10-5"), 100), AudioRange::None);
    }

    #[test]
    fn image_and_file_upload_idempotency_quota_and_kept_original_permissions() {
        let dir = temp_dir("upload");
        let store = AttachmentStore::new(dir.clone(), 1024);
        let uid = "11111111-1111-4111-8111-111111111111";

        let saved = store
            .save_image_upload(b"\x89PNG\r\n\x1a\n1234", "image/png", Some(uid))
            .unwrap();
        assert_eq!(saved.mime, "image/png");
        assert_eq!(saved.bytes, 12);

        // Retry with same uploadId and same bytes succeeds idempotently.
        let again = store
            .save_image_upload(b"\x89PNG\r\n\x1a\n1234", "image/png", Some(uid))
            .unwrap();
        assert_eq!(again.path, saved.path);

        // Retry with different bytes -> 409.
        let diff = store
            .save_image_upload(b"\x89PNG\r\n\x1a\n9999", "image/png", Some(uid))
            .unwrap_err();
        assert_eq!(diff.status, 409);

        // Retry with different content type -> 409.
        let wrong_type = store
            .save_image_upload(b"\xff\xd8\xff\xe0", "image/jpeg", Some(uid))
            .unwrap_err();
        assert_eq!(wrong_type.status, 409);

        // File upload keeps original for editable docs and sets 0700/0600 modes.
        let fuid = "22222222-2222-4222-8222-222222222222";
        let f = store
            .save_file_upload(
                b"hello world",
                "notes.md",
                "text/markdown",
                Some(fuid),
                Some(11),
                true,
            )
            .unwrap();
        assert_eq!(f.name, "notes.md");
        assert_eq!(f.mime, "text/markdown");
        let kept = store.kept_original(&f.path).expect("kept original created");
        assert_eq!(fs::read(&kept).unwrap(), b"hello world");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(store.attachments_dir())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&f.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(store.kept_originals_dir())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Quota exceeded -> 507.
        let too_full = store
            .save_file_upload(
                &vec![b'x'; 2000],
                "big.txt",
                "text/plain",
                None,
                None,
                false,
            )
            .unwrap_err();
        assert_eq!(too_full.status, 507);

        // Readable rejects `.jpeg` and traversal.
        assert!(store.read_attachment(&format!("{uid}.png")).is_some());
        assert!(store.read_attachment(&format!("{uid}.jpeg")).is_none());
        assert!(store.read_attachment("../config.json").is_none());

        // Delete removes both attachment and kept original.
        store.delete_attachment_by_name(&format!("{fuid}.md"));
        assert!(!Path::new(&f.path).exists());
        assert!(!kept.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_audio_range_clamps_huge_suffix_to_full_range() {
        assert_eq!(
            parse_audio_range(Some("bytes=-99999999999999999999"), 210),
            AudioRange::Range { start: 0, end: 209 }
        );
        assert_eq!(
            parse_audio_range(Some("bytes=-99999999999999999999"), 0),
            AudioRange::Unsatisfiable
        );
        assert_eq!(
            parse_audio_range(Some("bytes=-0"), 210),
            AudioRange::Unsatisfiable
        );
        assert_eq!(
            parse_audio_range(Some("bytes=-00000000000000000000000"), 210),
            AudioRange::Unsatisfiable
        );
        assert_eq!(
            parse_audio_range(Some("bytes=0-99999999999999999999"), 210),
            AudioRange::Range { start: 0, end: 209 }
        );
        assert_eq!(
            parse_audio_range(Some("bytes=99999999999999999999-"), 210),
            AudioRange::Unsatisfiable
        );
    }

    #[test]
    fn write_exclusive_removes_partial_file_on_write_error() {
        let dir = std::env::temp_dir().join(format!("orb-att-partial-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let partial = dir.join(".openmaus-upload-test.partial");

        let err = write_exclusive_0600_with(&partial, |file| {
            file.write_all(b"half-written")?;
            Err(std::io::Error::other("simulated disk full"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "simulated disk full");
        assert!(
            !partial.exists(),
            "partial file must be removed after write error"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
