//! Scan, rank, and trash. The rules live here so the interface cannot invent a second set.

pub mod config;
pub mod dupes;
mod http;
pub mod rvi;
mod scan;
mod trash;

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub use config::{is_path_protected, AppConfig, Rules};
pub use dupes::{find_duplicates, DuplicateFile, DuplicateGroup, DuplicateReport, DUPE_MIN_BYTES};
pub use http::Kept;
pub use rvi::{assess_entry, build_smart_report, ClutterArchetype, RadarCluster, RviAssessment, SmartItem, SmartReport};
pub use scan::{
    category_page, disk_space, list_dir, list_dir_with_sizes, measure, scan_path, CategoryStat,
    DiskSpace, Entry, Listing, Scan,
};
pub use trash::{TrashBatch, TrashItem, TrashStore};

/// Files at least this large are "heavy".
pub const HEAVY_BYTES: u64 = 50 * 1024 * 1024;
/// Stale files must be at least this large. Smaller ones are counted, not listed.
pub const STALE_MIN_BYTES: u64 = 1024 * 1024;
/// Heavy and stale starts here, so a medium file that has sat still still shows up.
pub const BOTH_BYTES: u64 = 20 * 1024 * 1024;
pub const STALE_DAYS: u64 = 180;
pub const BOTH_DAYS: u64 = 90;
pub const DAY_SECS: u64 = 24 * 60 * 60;
pub const STALE_SECS: u64 = STALE_DAYS * DAY_SECS;
pub const BOTH_SECS: u64 = BOTH_DAYS * DAY_SECS;
/// Ranked rows returned to the page. The totals still cover the whole pile.
pub const PAGE_CAP: usize = 200;
pub const DIR_PAGE_CAP: usize = 2_000;
/// Files under 20 MB stop being stored after this many, so a huge disk
/// cannot exhaust memory. Everything at least 20 MB is still kept.
pub const STORE_CAP: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    Video,
    Image,
    Audio,
    Installer,
    Archive,
    Document,
    Bundle,
    Other,
}

pub const CATEGORIES: [Category; 8] = [
    Category::Video,
    Category::Image,
    Category::Installer,
    Category::Archive,
    Category::Document,
    Category::Bundle,
    Category::Audio,
    Category::Other,
];

impl Category {
    pub fn from_path(path: &Path, is_dir: bool) -> Self {
        if is_dir {
            return Self::Bundle;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "3gp" | "m4v" | "wmv" | "flv" | "ts" => {
                Self::Video
            }
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "heic" | "heif" | "bmp" | "dng" | "raw"
            | "cr2" | "nef" | "svg" | "avif" => Self::Image,
            "mp3" | "m4a" | "flac" | "wav" | "ogg" | "aac" | "opus" | "wma" => Self::Audio,
            "apk" | "xapk" | "apkm" | "aab" | "iso" | "img" | "dmg" | "deb" | "rpm" | "msi"
            | "exe" | "appimage" => Self::Installer,
            "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "zst" => Self::Archive,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv"
            | "epub" | "odt" | "rtf" => Self::Document,
            _ => Self::Other,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "video" => Some(Self::Video),
            "image" => Some(Self::Image),
            "audio" => Some(Self::Audio),
            "installer" => Some(Self::Installer),
            "archive" => Some(Self::Archive),
            "document" => Some(Self::Document),
            "bundle" => Some(Self::Bundle),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Installer => "installer",
            Self::Archive => "archive",
            Self::Document => "document",
            Self::Bundle => "bundle",
            Self::Other => "other",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "Videos",
            Self::Image => "Photos",
            Self::Audio => "Audio",
            Self::Installer => "Installers",
            Self::Archive => "Archives",
            Self::Document => "Documents",
            Self::Bundle => "Caches",
            Self::Other => "Other",
        }
    }
}

/// Only safe raster image types may be streamed directly into an `<img>` preview.
/// Never serve SVG or HTML inline.
pub fn is_safe_preview_image(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    match ext.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// Returns `"image"`, `"video"`, or `"audio"` for previewable media files.
pub fn media_kind(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "heif" => Some("image"),
        "mp4" | "m4v" | "webm" | "3gp" | "mov" | "mkv" => Some("video"),
        "mp3" | "m4a" | "ogg" | "wav" | "aac" | "opus" => Some("audio"),
        _ => None,
    }
}

/// MIME type for safe streaming via `/api/media` (never SVG or HTML).
pub fn safe_media_mime(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    match ext.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "heic" => Some("image/heic"),
        "heif" => Some("image/heif"),
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "3gp" => Some("video/3gpp"),
        "mov" => Some("video/quicktime"),
        "mkv" => Some("video/x-matroska"),
        "mp3" => Some("audio/mpeg"),
        "m4a" => Some("audio/mp4"),
        "ogg" => Some("audio/ogg"),
        "opus" => Some("audio/opus"),
        "wav" => Some("audio/wav"),
        "aac" => Some("audio/aac"),
        _ => None,
    }
}

/// Returns lowercase extension without dot (e.g. `"mp4"`), or `""` for folders/no extension.
pub fn file_extension(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return String::new();
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Human-friendly MIME description for the File Inspector.
pub fn describe_mime(path: &Path, is_dir: bool) -> &'static str {
    if is_dir {
        return "inode/directory";
    }
    if let Some(mime) = safe_media_mime(path) {
        return mime;
    }
    match file_extension(path, false).as_str() {
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "epub" => "application/epub+zip",
        "rtf" => "application/rtf",
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "bz2" => "application/x-bzip2",
        "xz" => "application/x-xz",
        "zst" => "application/zstd",
        "apk" | "apkm" | "xapk" => "application/vnd.android.package-archive",
        "aab" => "application/octet-stream",
        "iso" => "application/x-iso9660-image",
        "dmg" => "application/x-apple-diskimage",
        "exe" => "application/vnd.microsoft.portable-executable",
        "msi" => "application/x-msi",
        "deb" => "application/vnd.debian.binary-package",
        "rpm" => "application/x-rpm",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "dng" | "raw" | "cr2" | "nef" => "image/x-raw",
        "flac" => "audio/flac",
        "wma" => "audio/x-ms-wma",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        _ => "application/octet-stream",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PileId {
    Both,
    Heavy,
    Stale,
}

pub const PILES: [PileId; 3] = [PileId::Both, PileId::Heavy, PileId::Stale];

impl PileId {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "both" => Some(Self::Both),
            "heavy" => Some(Self::Heavy),
            "stale" => Some(Self::Stale),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Heavy => "heavy",
            Self::Stale => "stale",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Both => "Heavy and stale",
            Self::Heavy => "Heavy",
            Self::Stale => "Stale",
        }
    }

    pub fn rule(self) -> String {
        self.rule_with(&Rules::default())
    }

    pub fn rule_with(self, rules: &Rules) -> String {
        match self {
            Self::Heavy => format!("{} or more", format_bytes(rules.heavy_bytes)),
            Self::Stale => format!(
                "Unchanged for {} days, and at least {}",
                rules.stale_days,
                format_bytes(rules.stale_min_bytes)
            ),
            Self::Both => format!(
                "{} or more, and unchanged for {} days",
                format_bytes(rules.both_bytes),
                rules.both_days
            ),
        }
    }

    pub fn order(self) -> &'static str {
        match self {
            Self::Heavy => "largest first",
            Self::Stale => "oldest first",
            Self::Both => "largest and oldest first",
        }
    }

    pub fn matches(self, bytes: u64, age_secs: u64) -> bool {
        self.matches_with(bytes, age_secs, &Rules::default())
    }

    pub fn matches_with(self, bytes: u64, age_secs: u64, rules: &Rules) -> bool {
        match self {
            Self::Heavy => bytes >= rules.heavy_bytes,
            Self::Stale => {
                bytes >= rules.stale_min_bytes && age_secs >= rules.stale_days.saturating_mul(DAY_SECS)
            }
            Self::Both => {
                bytes >= rules.both_bytes && age_secs >= rules.both_days.saturating_mul(DAY_SECS)
            }
        }
    }

    pub fn rank(self, bytes: u64, age_secs: u64) -> u128 {
        match self {
            Self::Heavy => bytes as u128,
            Self::Stale => age_secs as u128,
            Self::Both => (bytes as u128).saturating_mul(u128::from(age_secs.max(1))),
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn age_secs(modified: u64, now: u64) -> u64 {
    now.saturating_sub(modified)
}

pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 10.0 || (value - value.round()).abs() < 0.05 {
        format!("{:.0} {}", value.round(), UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

/// Always "last changed". Kept cannot see when another app opened a file.
pub fn changed_phrase(age: u64) -> String {
    let days = age / DAY_SECS;
    if days == 0 {
        "last changed today".to_string()
    } else if days == 1 {
        "last changed yesterday".to_string()
    } else if days < 30 {
        format!("last changed {days} days ago")
    } else if days < 365 {
        let months = (days / 30).max(1);
        if months == 1 {
            "last changed 1 month ago".to_string()
        } else {
            format!("last changed {months} months ago")
        }
    } else {
        let years = (days / 365).max(1);
        if years == 1 {
            "last changed 1 year ago".to_string()
        } else {
            format!("last changed {years} years ago")
        }
    }
}

pub fn reason(age: u64, is_dir: bool) -> String {
    if is_dir {
        format!("folder · {}", changed_phrase(age))
    } else {
        changed_phrase(age)
    }
}

pub fn place(root: &Path, path: &Path) -> String {
    let parent = path.parent().unwrap_or(path);
    match parent.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => "This folder".to_string(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => parent.display().to_string(),
    }
}

#[cfg(test)]
pub fn test_dir(label: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "kept-{label}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes_people_can_scan() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(HEAVY_BYTES), "50 MB");
        assert_eq!(format_bytes(BOTH_BYTES), "20 MB");
    }

    #[test]
    fn phrases_say_last_changed() {
        assert_eq!(changed_phrase(0), "last changed today");
        assert_eq!(changed_phrase(DAY_SECS), "last changed yesterday");
        assert_eq!(changed_phrase(12 * DAY_SECS), "last changed 12 days ago");
        assert_eq!(changed_phrase(200 * DAY_SECS), "last changed 6 months ago");
        assert_eq!(changed_phrase(400 * DAY_SECS), "last changed 1 year ago");
        assert_eq!(
            reason(200 * DAY_SECS, true),
            "folder · last changed 6 months ago"
        );
    }

    #[test]
    fn rules_meet_on_the_boundaries() {
        assert!(PileId::Heavy.matches(HEAVY_BYTES, 0));
        assert!(!PileId::Heavy.matches(HEAVY_BYTES - 1, 10_000 * DAY_SECS));
        assert!(PileId::Stale.matches(STALE_MIN_BYTES, STALE_SECS));
        assert!(!PileId::Stale.matches(STALE_MIN_BYTES, STALE_SECS - 1));
        assert!(!PileId::Stale.matches(STALE_MIN_BYTES - 1, STALE_SECS));
        assert!(PileId::Both.matches(BOTH_BYTES, BOTH_SECS));
        assert!(!PileId::Both.matches(BOTH_BYTES, BOTH_SECS - 1));
        assert!(!PileId::Both.matches(BOTH_BYTES - 1, BOTH_SECS));
        assert!(PileId::Heavy.matches(80 * 1024 * 1024, 200 * DAY_SECS));
        assert!(PileId::Stale.matches(80 * 1024 * 1024, 200 * DAY_SECS));
        assert!(PileId::Both.matches(80 * 1024 * 1024, 200 * DAY_SECS));
    }

    #[test]
    fn categories_and_safe_previews() {
        assert_eq!(Category::from_path(Path::new("a.APK"), false), Category::Installer);
        assert_eq!(Category::from_path(Path::new("clip.mp4"), false), Category::Video);
        assert_eq!(Category::from_path(Path::new("node_modules"), true), Category::Bundle);
        assert_eq!(is_safe_preview_image(Path::new("photo.JPG")), Some("image/jpeg"));
        assert_eq!(is_safe_preview_image(Path::new("pic.png")), Some("image/png"));
        assert_eq!(is_safe_preview_image(Path::new("bad.svg")), None);
        assert_eq!(is_safe_preview_image(Path::new("page.html")), None);
    }
}
