//! Zero-Regret RVI (Regret-Aware Value Index) & Forgotten Clutter Radar.
//!
//! Combines behavioral economics (loss aversion, endowment effect, temporal utility decay)
//! with real mobile storage habits (WhatsApp/Telegram Sent copies, expired OTP screenshots,
//! Downloads graveyard, rapid photo bursts, stale installers/caches, and a Memory Shield
//! that protects personal DCIM/Camera media from blind deletion).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::is_path_protected;
use crate::dupes::DuplicateReport;
use crate::scan::{file_name, Entry};
use crate::{
    age_secs, file_extension, is_safe_preview_image, media_kind, place, reason, Category, DAY_SECS,
};

const SMART_ITEM_CAP: usize = 1_000;
const BURST_GAP_SECS: u64 = 8;
const BURST_MIN_COUNT: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClutterArchetype {
    ChatSent,
    CacheBundle,
    Installer,
    Screenshot,
    DownloadGraveyard,
    ChatMedia,
    PhotoBurst,
    PersonalMedia,
    General,
}

impl ClutterArchetype {
    pub fn id(self) -> &'static str {
        match self {
            Self::ChatSent => "chat_sent",
            Self::CacheBundle => "installers_caches",
            Self::Installer => "installers_caches",
            Self::Screenshot => "screenshots",
            Self::DownloadGraveyard => "downloads",
            Self::ChatMedia => "chat_media",
            Self::PhotoBurst => "bursts",
            Self::PersonalMedia => "personal",
            Self::General => "general",
        }
    }

    pub fn radar_meta(cluster_id: &str) -> (&'static str, &'static str) {
        match cluster_id {
            "chat_sent" => (
                "Chat Sent Copies",
                "Duplicate copies saved when you send photos or videos",
            ),
            "screenshots" => (
                "Expired Screenshots",
                "Usually temporary — OTPs, receipts, chats, or screen clips",
            ),
            "downloads" => (
                "Downloads Graveyard",
                "Downloaded once and forgotten in your Downloads folder",
            ),
            "chat_media" => (
                "Chat Forwards & Voice Notes",
                "Forwarded clips, docs, and voice notes rarely revisited",
            ),
            "bursts" => (
                "Rapid Photo Bursts",
                "Multiple shots taken seconds apart — keep your favorite",
            ),
            "installers_caches" => (
                "Old Installers & Caches",
                "APKs, ISOs, and auto-generated caches safe to clear",
            ),
            _ => ("Smart Cleanup", "Ranked by zero-regret score"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RviAssessment {
    pub archetype: ClutterArchetype,
    pub score: u8,
    pub confidence: &'static str,
    pub insight: String,
    pub burst_group_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SmartItem {
    pub path: PathBuf,
    pub name: String,
    pub place: String,
    pub bytes: u64,
    pub modified: u64,
    pub reason: String,
    pub is_dir: bool,
    pub category: &'static str,
    pub extension: String,
    pub previewable: bool,
    pub media_kind: Option<&'static str>,
    pub archetype: &'static str,
    pub rvi_score: u8,
    pub rvi_confidence: &'static str,
    pub rvi_insight: String,
    pub burst_group_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RadarCluster {
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub count: usize,
    pub bytes: u64,
    pub avg_score: u8,
    pub items: Vec<SmartItem>,
}

#[derive(Clone, Debug)]
pub struct SmartReport {
    pub safe_bytes: u64,
    pub safe_count: usize,
    pub clusters: Vec<RadarCluster>,
    pub items: Vec<SmartItem>,
}

impl SmartReport {
    /// Immediately prune trashed or protected paths from cached SmartReport and
    /// recompute cluster/hero aggregates without rescanning the filesystem.
    pub fn remove_paths(&mut self, removed: &[PathBuf]) {
        if removed.is_empty() {
            return;
        }
        let is_removed = |path: &Path| {
            removed
                .iter()
                .any(|r| path == r.as_path() || path.starts_with(r))
        };
        self.items.retain(|item| !is_removed(&item.path));
        for cluster in &mut self.clusters {
            cluster.items.retain(|item| !is_removed(&item.path));
            cluster.count = cluster.items.len();
            cluster.bytes = cluster.items.iter().map(|i| i.bytes).sum();
            cluster.avg_score = if cluster.count > 0 {
                (cluster.items.iter().map(|i| i.rvi_score as u64).sum::<u64>()
                    / cluster.count as u64) as u8
            } else {
                0
            };
        }
        self.clusters.retain(|cluster| !cluster.items.is_empty());
        self.clusters.sort_by(|a, b| b.bytes.cmp(&a.bytes));

        self.safe_bytes = self
            .items
            .iter()
            .filter(|i| i.rvi_score >= 60)
            .map(|i| i.bytes)
            .sum();
        self.safe_count = self.items.iter().filter(|i| i.rvi_score >= 60).count();
    }
}

struct BurstInfo {
    group_id: String,
    size: usize,
    is_keep_candidate: bool,
}

fn detect_photo_bursts(entries: &[Entry]) -> HashMap<PathBuf, BurstInfo> {
    let mut by_dir: HashMap<PathBuf, Vec<&Entry>> = HashMap::new();
    for entry in entries {
        if entry.is_dir || entry.modified == 0 || entry.category != Category::Image {
            continue;
        }
        let lower = entry.path.to_string_lossy().to_ascii_lowercase();
        if lower.contains("screenshot")
            || lower.contains(".thumbnails")
            || lower.contains(".statuses")
        {
            continue;
        }
        let in_camera = lower.contains("/camera/")
            || lower.contains("/dcim/")
            || lower.contains("/pictures/");
        if !in_camera {
            continue;
        }
        if let Some(parent) = entry.path.parent() {
            by_dir.entry(parent.to_path_buf()).or_default().push(entry);
        }
    }

    let mut map = HashMap::new();
    let mut group_idx = 0usize;
    for (_, mut list) in by_dir {
        if list.len() < BURST_MIN_COUNT {
            continue;
        }
        list.sort_by(|a, b| a.modified.cmp(&b.modified).then_with(|| a.path.cmp(&b.path)));
        let mut start = 0usize;
        while start < list.len() {
            let mut end = start + 1;
            while end < list.len()
                && list[end].modified.saturating_sub(list[end - 1].modified) <= BURST_GAP_SECS
            {
                end += 1;
            }
            let count = end - start;
            if count >= BURST_MIN_COUNT {
                group_idx += 1;
                let gid = format!("burst-{group_idx}");
                let best_rel = (start..end)
                    .max_by_key(|&i| list[i].bytes)
                    .unwrap_or(start);
                for i in start..end {
                    map.insert(
                        list[i].path.clone(),
                        BurstInfo {
                            group_id: gid.clone(),
                            size: count,
                            is_keep_candidate: i == best_rel,
                        },
                    );
                }
            }
            start = end;
        }
    }
    map
}

fn classify(entry: &Entry, burst: Option<&BurstInfo>) -> (ClutterArchetype, f64, f64, String) {
    let lower = entry.path.to_string_lossy().to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);

    if entry.is_dir
        || lower.contains("/.thumbnails")
        || lower.contains("/.statuses")
        || lower.contains("/lost.dir")
        || lower.contains("/exo_cache")
        || lower.contains("/videocache")
    {
        return (
            ClutterArchetype::CacheBundle,
            0.98,
            7.0,
            "Auto-generated cache or status dump — safe to regenerate".to_string(),
        );
    }

    if entry.category == Category::Installer {
        return (
            ClutterArchetype::Installer,
            0.98,
            7.0,
            "Installer file — usually unnecessary after installing".to_string(),
        );
    }

    let is_chat_root = lower.contains("whatsapp")
        || lower.contains("telegram")
        || lower.contains("signal")
        || lower.contains("messenger")
        || lower.contains("sharechat");
    if is_chat_root && lower.contains("/sent/") {
        return (
            ClutterArchetype::ChatSent,
            1.00,
            21.0,
            "Sent copy — original is usually already in your gallery or chat".to_string(),
        );
    }

    if lower.contains("/screenshots/")
        || lower.contains("/screenrecordings/")
        || lower.contains("/screen_recordings/")
        || name.starts_with("screenshot")
        || name.starts_with("screen_recording")
        || name.starts_with("screenrecord")
        || name.starts_with("svid_")
        || name.starts_with("scr_")
    {
        return (
            ClutterArchetype::Screenshot,
            0.90,
            21.0,
            "Screenshot or screen recording — often temporary (OTPs, receipts, clips)".to_string(),
        );
    }

    if lower.contains("/download/") || lower.contains("/downloads/") {
        let utility_clue = name.contains("(1)")
            || name.contains("(2)")
            || name.contains("(3)")
            || name.contains("copy")
            || name.contains("invoice")
            || name.contains("ticket")
            || name.contains("boarding")
            || name.contains("receipt")
            || name.contains("statement")
            || name.contains("temp")
            || name.contains("draft");
        if utility_clue {
            return (
                ClutterArchetype::DownloadGraveyard,
                0.93,
                21.0,
                "Re-downloaded or single-use file sitting in Downloads".to_string(),
            );
        }
        return (
            ClutterArchetype::DownloadGraveyard,
            0.85,
            30.0,
            "Downloaded once and left in Downloads".to_string(),
        );
    }

    if is_chat_root
        || lower.contains("moj/")
        || lower.contains("snapchat/")
        || name.starts_with("ptt-")
        || name.contains("-wa0")
        || (name.starts_with("vid-") && name.contains("-wa"))
        || (name.starts_with("aud-") && name.contains("-wa"))
    {
        return (
            ClutterArchetype::ChatMedia,
            0.84,
            45.0,
            "Chat forward, document, or voice note — rarely revisited".to_string(),
        );
    }

    if let Some(info) = burst {
        let msg = if info.is_keep_candidate {
            format!(
                "Largest shot in a burst of {} photos — suggested to keep",
                info.size
            )
        } else {
            format!(
                "Part of a rapid burst of {} photos — keep your favorite, clean the rest",
                info.size
            )
        };
        let weight = if info.is_keep_candidate { 0.32 } else { 0.84 };
        return (ClutterArchetype::PhotoBurst, weight, 30.0, msg);
    }

    if (lower.contains("/dcim/camera/") || lower.contains("/camera/"))
        && matches!(entry.category, Category::Image | Category::Video)
    {
        return (
            ClutterArchetype::PersonalMedia,
            0.34,
            365.0,
            "Personal camera media — preview carefully before removing".to_string(),
        );
    }

    (
        ClutterArchetype::General,
        0.62,
        90.0,
        "Large or unchanged file — verify before moving to Trash".to_string(),
    )
}

fn score_values(
    archetype: ClutterArchetype,
    origin_weight: f64,
    half_life_days: f64,
    bytes: u64,
    age_seconds: u64,
    is_dupe_extra: bool,
) -> (u8, &'static str) {
    let age_days = age_seconds as f64 / DAY_SECS as f64;
    let decay_floor = match archetype {
        ClutterArchetype::CacheBundle
        | ClutterArchetype::Installer
        | ClutterArchetype::ChatSent => 0.35,
        ClutterArchetype::PhotoBurst => 0.45,
        _ => 0.12,
    };
    let decay = decay_floor + (1.0 - decay_floor) * (1.0 - 0.5_f64.powf(age_days / half_life_days));
    let size_impact = ((bytes as f64 / (256.0 * 1024.0) + 1.0).log2() / 10.0).clamp(0.18, 1.0);
    let mut raw = origin_weight * (0.55 * decay + 0.45 * size_impact) * 100.0;
    if is_dupe_extra {
        raw += 12.0;
    }
    let score = raw.round().clamp(0.0, 99.0) as u8;
    let confidence = if score >= 72 {
        "High"
    } else if score >= 48 {
        "Medium"
    } else {
        "Review"
    };
    (score, confidence)
}

pub fn assess_entry(entry: &Entry, now: u64, is_dupe_extra: bool) -> RviAssessment {
    let (archetype, weight, half_life, mut insight) = classify(entry, None);
    let age = age_secs(entry.modified, now);
    let (score, confidence) =
        score_values(archetype, weight, half_life, entry.bytes, age, is_dupe_extra);
    if is_dupe_extra {
        insight = "Exact duplicate copy — safe to remove while keeping another copy".to_string();
    }
    RviAssessment {
        archetype,
        score,
        confidence,
        insight,
        burst_group_id: None,
    }
}

pub fn build_smart_report(
    root: &Path,
    entries: &[Entry],
    protected: &[PathBuf],
    dupes: Option<&DuplicateReport>,
    now: u64,
) -> SmartReport {
    let bursts = detect_photo_bursts(entries);
    let mut dupe_extras: HashSet<PathBuf> = HashSet::new();
    if let Some(report) = dupes {
        for group in &report.groups {
            for file in group.files.iter().skip(1) {
                dupe_extras.insert(file.path.clone());
            }
        }
    }

    let mut cluster_buckets: HashMap<&'static str, Vec<SmartItem>> = HashMap::new();
    let mut safe_bytes = 0u64;
    let mut safe_count = 0usize;
    let mut smart_candidates: Vec<SmartItem> = Vec::new();

    for entry in entries {
        if is_path_protected(&entry.path, protected) {
            continue;
        }
        let burst = bursts.get(&entry.path);
        let (archetype, weight, half_life, mut insight) = classify(entry, burst);
        let is_dupe_extra = dupe_extras.contains(&entry.path);
        let age = age_secs(entry.modified, now);
        let age_days = age / DAY_SECS;
        let (score, confidence) =
            score_values(archetype, weight, half_life, entry.bytes, age, is_dupe_extra);
        if is_dupe_extra && archetype != ClutterArchetype::PhotoBurst {
            insight = "Exact duplicate copy — another identical copy exists".to_string();
        }

        let item = SmartItem {
            name: file_name(&entry.path),
            place: place(root, &entry.path),
            reason: reason(age, entry.is_dir),
            category: entry.category.as_str(),
            extension: file_extension(&entry.path, entry.is_dir),
            previewable: !entry.is_dir && is_safe_preview_image(&entry.path).is_some(),
            media_kind: if entry.is_dir {
                None
            } else {
                media_kind(&entry.path)
            },
            archetype: archetype.id(),
            rvi_score: score,
            rvi_confidence: confidence,
            rvi_insight: insight,
            burst_group_id: burst.map(|b| b.group_id.clone()),
            path: entry.path.clone(),
            bytes: entry.bytes,
            modified: entry.modified,
            is_dir: entry.is_dir,
        };

        if score >= 60 {
            safe_bytes = safe_bytes.saturating_add(entry.bytes);
            safe_count += 1;
        }
        if score >= 45 {
            smart_candidates.push(item.clone());
        }

        let include_in_cluster = match archetype {
            ClutterArchetype::ChatSent => true,
            ClutterArchetype::CacheBundle | ClutterArchetype::Installer => true,
            ClutterArchetype::Screenshot => age_days >= 14 || entry.bytes >= 2 * 1024 * 1024,
            ClutterArchetype::DownloadGraveyard => {
                age_days >= 14 || entry.category == Category::Installer || score >= 60
            }
            ClutterArchetype::ChatMedia => true,
            ClutterArchetype::PhotoBurst => true,
            ClutterArchetype::PersonalMedia | ClutterArchetype::General => false,
        };
        if include_in_cluster {
            cluster_buckets
                .entry(archetype.id())
                .or_default()
                .push(item);
        }
    }

    let impact = |item: &SmartItem| -> f64 {
        let log_sz = ((item.bytes.max(1024)) as f64 / 1024.0).log2().max(1.0);
        (item.rvi_score as f64) * log_sz
    };

    smart_candidates.sort_by(|a, b| {
        impact(b)
            .partial_cmp(&impact(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.bytes.cmp(&a.bytes))
    });
    smart_candidates.truncate(SMART_ITEM_CAP);

    let cluster_order = [
        "chat_sent",
        "installers_caches",
        "screenshots",
        "downloads",
        "chat_media",
        "bursts",
    ];
    let mut clusters: Vec<RadarCluster> = Vec::new();
    for id in cluster_order {
        let Some(mut items) = cluster_buckets.remove(id) else {
            continue;
        };
        if items.is_empty() {
            continue;
        }
        if id == "bursts" {
            items.sort_by(|a, b| {
                a.burst_group_id
                    .cmp(&b.burst_group_id)
                    .then_with(|| b.rvi_score.cmp(&a.rvi_score))
                    .then_with(|| a.modified.cmp(&b.modified))
            });
        } else {
            items.sort_by(|a, b| {
                impact(b)
                    .partial_cmp(&impact(a))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.bytes.cmp(&a.bytes))
            });
        }
        let bytes: u64 = items.iter().map(|i| i.bytes).sum();
        let count = items.len();
        let avg_score =
            (items.iter().map(|i| i.rvi_score as u64).sum::<u64>() / count as u64) as u8;
        let (title, subtitle) = ClutterArchetype::radar_meta(id);
        clusters.push(RadarCluster {
            id,
            title,
            subtitle,
            count,
            bytes,
            avg_score,
            items,
        });
    }
    clusters.sort_by(|a, b| b.bytes.cmp(&a.bytes));

    SmartReport {
        safe_bytes,
        safe_count,
        clusters,
        items: smart_candidates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(path: &str, bytes: u64, age_days: u64, now: u64, cat: Category, is_dir: bool) -> Entry {
        Entry {
            path: PathBuf::from(path),
            bytes,
            modified: now.saturating_sub(age_days * DAY_SECS),
            is_dir,
            category: cat,
        }
    }

    #[test]
    fn memory_shield_protects_personal_camera_vs_whatsapp_sent() {
        let now = 2_000_000_000u64;
        let wa_sent = mk(
            "/storage/emulated/0/Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Video/Sent/VID-1.mp4",
            30 * 1024 * 1024,
            90,
            now,
            Category::Video,
            false,
        );
        let personal = mk(
            "/storage/emulated/0/DCIM/Camera/VID_holiday.mp4",
            30 * 1024 * 1024,
            90,
            now,
            Category::Video,
            false,
        );
        let s_wa = assess_entry(&wa_sent, now, false);
        let s_cam = assess_entry(&personal, now, false);
        assert_eq!(s_wa.archetype, ClutterArchetype::ChatSent);
        assert_eq!(s_cam.archetype, ClutterArchetype::PersonalMedia);
        assert!(
            s_wa.score >= s_cam.score + 40,
            "expected WhatsApp Sent ({}) >> Camera ({})",
            s_wa.score,
            s_cam.score
        );
    }

    #[test]
    fn expired_screenshot_scores_higher_than_fresh_screenshot() {
        let now = 2_000_000_000u64;
        let old = mk(
            "/storage/emulated/0/Pictures/Screenshots/Screenshot_old.png",
            512 * 1024,
            60,
            now,
            Category::Image,
            false,
        );
        let fresh = mk(
            "/storage/emulated/0/Pictures/Screenshots/Screenshot_new.png",
            512 * 1024,
            1,
            now,
            Category::Image,
            false,
        );
        assert!(assess_entry(&old, now, false).score > assess_entry(&fresh, now, false).score);
    }

    #[test]
    fn detects_rapid_photo_burst_clusters_and_remove_paths() {
        let now = 2_000_000_000u64;
        let base = now - 30 * DAY_SECS;
        let entries = vec![
            Entry {
                path: PathBuf::from("/phone/DCIM/Camera/IMG_1.jpg"),
                bytes: 2_000_000,
                modified: base,
                is_dir: false,
                category: Category::Image,
            },
            Entry {
                path: PathBuf::from("/phone/DCIM/Camera/IMG_2.jpg"),
                bytes: 3_500_000,
                modified: base + 2,
                is_dir: false,
                category: Category::Image,
            },
            Entry {
                path: PathBuf::from("/phone/DCIM/Camera/IMG_3.jpg"),
                bytes: 2_100_000,
                modified: base + 4,
                is_dir: false,
                category: Category::Image,
            },
            Entry {
                path: PathBuf::from("/phone/DCIM/Camera/IMG_4.jpg"),
                bytes: 2_200_000,
                modified: base + 6,
                is_dir: false,
                category: Category::Image,
            },
        ];
        let mut report = build_smart_report(Path::new("/phone"), &entries, &[], None, now);
        let burst = report
            .clusters
            .iter()
            .find(|c| c.id == "bursts")
            .expect("burst cluster");
        assert_eq!(burst.count, 4);
        assert!(burst.items.iter().all(|i| i.extension == "jpg"));
        assert!(burst.items.iter().all(|i| i.burst_group_id.is_some()));

        report.remove_paths(&[PathBuf::from("/phone/DCIM/Camera/IMG_1.jpg")]);
        let burst_after = report
            .clusters
            .iter()
            .find(|c| c.id == "bursts")
            .expect("burst cluster still present");
        assert_eq!(burst_after.count, 3);
    }
}
