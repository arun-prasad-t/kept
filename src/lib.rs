//! Scan, rank, and trash. The rules live here so the interface cannot invent a second set.

mod http;
mod scan;
mod trash;

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub use http::Kept;
pub use scan::{disk_space, list_dir, measure, scan_path, DiskSpace, Entry, Listing, Scan};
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
/// ponytail: files under 20 MB stop being stored after this many, so a huge disk
/// cannot exhaust memory. Everything at least 20 MB is still kept. Raise the cap
/// if stale lists on large disks come back partial.
pub const STORE_CAP: usize = 100_000;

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
        match self {
            Self::Heavy => format!("{} or more", format_bytes(HEAVY_BYTES)),
            Self::Stale => format!(
                "Unchanged for {STALE_DAYS} days, and at least {}",
                format_bytes(STALE_MIN_BYTES)
            ),
            Self::Both => format!(
                "{} or more, and unchanged for {BOTH_DAYS} days",
                format_bytes(BOTH_BYTES)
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
        match self {
            Self::Heavy => bytes >= HEAVY_BYTES,
            Self::Stale => bytes >= STALE_MIN_BYTES && age_secs >= STALE_SECS,
            Self::Both => bytes >= BOTH_BYTES && age_secs >= BOTH_SECS,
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
        // A file can sit in more than one pile. The page says which rule matched.
        assert!(PileId::Heavy.matches(80 * 1024 * 1024, 200 * DAY_SECS));
        assert!(PileId::Stale.matches(80 * 1024 * 1024, 200 * DAY_SECS));
        assert!(PileId::Both.matches(80 * 1024 * 1024, 200 * DAY_SECS));
    }
}
