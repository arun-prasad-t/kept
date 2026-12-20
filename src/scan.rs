use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use jwalk::WalkDir;

use crate::config::{is_path_protected, Rules};
use crate::{
    age_secs, changed_phrase, dupes::DUPE_MIN_BYTES, is_safe_preview_image, now_secs, place,
    reason, Category, PileId, BOTH_BYTES, CATEGORIES, DIR_PAGE_CAP, PAGE_CAP, STORE_CAP,
};

/// Directory names whose contents are one cleanup row. The bytes are still measured.
const BUNDLES: &[&str] = &[
    "node_modules",
    "target",
    ".cache",
    ".npm",
    ".cargo",
    "__pycache__",
    "venv",
    ".venv",
    "bower_components",
    ".thumbnails",
    ".Statuses",
    "LOST.DIR",
    "Lost.dir",
];

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: u64,
    pub is_dir: bool,
    pub category: Category,
}

#[derive(Clone, Debug)]
pub struct CategoryStat {
    pub id: &'static str,
    pub label: &'static str,
    pub count: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub struct Scan {
    pub root: PathBuf,
    pub entries: Vec<Entry>,
    pub dir_sizes: HashMap<PathBuf, u64>,
    pub categories: Vec<CategoryStat>,
    pub file_count: u64,
    pub total_bytes: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
    pub truncated: bool,
}

impl Scan {
    /// Immediately subtract moved/trashed items from cached scan totals, categories,
    /// ancestor folder sizes, and entries so the UI stays consistent without waiting
    /// for a full rescan.
    pub fn remove_trashed(&mut self, removed: &[PathBuf]) {
        if removed.is_empty() {
            return;
        }
        let mut kept_entries = Vec::with_capacity(self.entries.len());
        let mut removed_bytes_by_cat: HashMap<&'static str, (u64, u64)> = HashMap::new();
        for entry in self.entries.drain(..) {
            let is_gone = removed
                .iter()
                .any(|p| entry.path == *p || entry.path.starts_with(p));
            if is_gone {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                if !entry.is_dir {
                    self.file_count = self.file_count.saturating_sub(1);
                }
                let slot = removed_bytes_by_cat
                    .entry(entry.category.as_str())
                    .or_insert((0, 0));
                slot.0 += 1;
                slot.1 += entry.bytes;
                subtract_ancestors(&mut self.dir_sizes, &self.root, &entry.path, entry.bytes);
                if entry.is_dir {
                    self.dir_sizes.remove(&entry.path);
                }
            } else {
                kept_entries.push(entry);
            }
        }
        self.entries = kept_entries;
        for stat in &mut self.categories {
            if let Some((cnt, bytes)) = removed_bytes_by_cat.get(stat.id) {
                stat.count = stat.count.saturating_sub(*cnt);
                stat.bytes = stat.bytes.saturating_sub(*bytes);
            }
        }
    }
}

fn subtract_ancestors(sizes: &mut HashMap<PathBuf, u64>, root: &Path, path: &Path, bytes: u64) {
    let mut cursor = path.parent();
    while let Some(dir) = cursor {
        if let Some(slot) = sizes.get_mut(dir) {
            *slot = slot.saturating_sub(bytes);
        }
        if dir == root {
            break;
        }
        cursor = dir.parent();
    }
}

#[derive(Clone, Debug)]
pub struct ListedEntry {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub modified: u64,
    pub reason: String,
    pub is_dir: bool,
    pub category: Category,
    pub previewable: bool,
}

#[derive(Clone, Debug)]
pub struct Crumb {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Listing {
    pub path: PathBuf,
    pub crumbs: Vec<Crumb>,
    pub entries: Vec<ListedEntry>,
    pub truncated: bool,
}

pub struct DiskSpace {
    pub total: u64,
    pub avail: u64,
}

struct Bundle {
    bytes: u64,
    modified: u64,
}

pub fn scan_path(root: &Path, skip: &Path) -> Scan {
    let started = Instant::now();
    let mut entries = Vec::new();
    let mut bundles: HashMap<PathBuf, Bundle> = HashMap::new();
    let mut dir_sizes: HashMap<PathBuf, u64> = HashMap::new();
    let mut cat_counts: HashMap<Category, (u64, u64)> = HashMap::new();
    let mut file_count = 0u64;
    let mut total_bytes = 0u64;
    let mut errors = 0u64;
    let mut truncated = false;
    let mut stored_small = 0usize;

    let skip = skip.to_path_buf();
    let skip_walk = skip.clone();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .skip_hidden(false)
        .process_read_dir(move |_depth, _dir, _state, children| {
            children.retain(|child| match child {
                Ok(entry) => {
                    let name = entry.file_name();
                    if name == ".git" || name == ".kept-trash" {
                        return false;
                    }
                    let path = entry.path();
                    !path.starts_with(&skip_walk) && !is_virtual(&path)
                }
                Err(_) => true,
            });
        });

    for child in walker {
        let entry = match child {
            Ok(entry) => entry,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let path = entry.path();
        if has_git(&path)
            || has_kept_trash(&path)
            || path.starts_with(&skip)
            || is_virtual(&path)
        {
            continue;
        }
        let file_type = entry.file_type();
        if file_type.is_dir() || file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let len = meta.len();
        file_count += 1;
        total_bytes += len;
        let modified = mtime(&meta);

        // Accumulate recursive directory sizes up to root.
        let mut cursor = path.parent();
        while let Some(dir) = cursor {
            *dir_sizes.entry(dir.to_path_buf()).or_insert(0) += len;
            if dir == root {
                break;
            }
            cursor = dir.parent();
        }

        if let Some(bundle) = bundle_path(root, &path) {
            let slot = bundles.entry(bundle.clone()).or_insert_with(|| Bundle {
                bytes: 0,
                modified: fs::metadata(&bundle).map(|m| mtime(&m)).unwrap_or(0),
            });
            slot.bytes += len;
            let cat = cat_counts.entry(Category::Bundle).or_insert((0, 0));
            cat.0 += 1;
            cat.1 += len;
            continue;
        }

        let category = Category::from_path(&path, false);
        let cat = cat_counts.entry(category).or_insert((0, 0));
        cat.0 += 1;
        cat.1 += len;

        // Keep files >= DUPE_MIN_BYTES (256 KB), plus screenshots and camera
        // images >= 100 B so expired screenshots and rapid bursts are detected.
        let keep_small_media = category == Category::Image && len >= 100 && is_radar_image_path(&path);
        if len < DUPE_MIN_BYTES && !keep_small_media {
            continue;
        }
        if len >= BOTH_BYTES || stored_small < STORE_CAP {
            if len < BOTH_BYTES {
                stored_small += 1;
            }
            entries.push(Entry {
                path: path.to_path_buf(),
                bytes: len,
                modified,
                is_dir: false,
                category,
            });
        } else {
            truncated = true;
        }
    }

    for (path, bundle) in bundles {
        if bundle.bytes < DUPE_MIN_BYTES {
            continue;
        }
        entries.push(Entry {
            path,
            bytes: bundle.bytes,
            modified: bundle.modified,
            is_dir: true,
            category: Category::Bundle,
        });
    }

    let categories = CATEGORIES
        .iter()
        .map(|cat| {
            let (count, bytes) = cat_counts.get(cat).copied().unwrap_or((0, 0));
            CategoryStat {
                id: cat.as_str(),
                label: cat.label(),
                count,
                bytes,
            }
        })
        .collect();

    Scan {
        root: root.to_path_buf(),
        entries,
        dir_sizes,
        categories,
        file_count,
        total_bytes,
        errors,
        elapsed_ms: started.elapsed().as_millis(),
        truncated,
    }
}

#[allow(dead_code)]
pub fn pile_matches(scan: &Scan, pile: PileId, now: u64) -> (usize, u64) {
    pile_matches_with(scan, pile, now, &Rules::default(), &[])
}

pub fn pile_matches_with(
    scan: &Scan,
    pile: PileId,
    now: u64,
    rules: &Rules,
    protected: &[PathBuf],
) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in &scan.entries {
        if is_path_protected(&entry.path, protected) {
            continue;
        }
        if pile.matches_with(entry.bytes, age_secs(entry.modified, now), rules) {
            count += 1;
            bytes += entry.bytes;
        }
    }
    (count, bytes)
}

pub struct PilePage {
    #[allow(dead_code)]
    pub id: PileId,
    pub total: usize,
    pub shown: usize,
    pub bytes: u64,
    pub rows: Vec<Ranked>,
}

pub struct Ranked {
    pub path: PathBuf,
    pub name: String,
    pub place: String,
    pub bytes: u64,
    pub modified: u64,
    pub reason: String,
    pub is_dir: bool,
    pub category: &'static str,
    pub previewable: bool,
}

#[allow(dead_code)]
pub fn pile_page(scan: &Scan, pile: PileId, now: u64) -> PilePage {
    pile_page_with(scan, pile, now, &Rules::default(), &[])
}

pub fn pile_page_with(
    scan: &Scan,
    pile: PileId,
    now: u64,
    rules: &Rules,
    protected: &[PathBuf],
) -> PilePage {
    let mut matched: Vec<&Entry> = scan
        .entries
        .iter()
        .filter(|entry| {
            !is_path_protected(&entry.path, protected)
                && pile.matches_with(entry.bytes, age_secs(entry.modified, now), rules)
        })
        .collect();
    let bytes = matched.iter().map(|entry| entry.bytes).sum();
    matched.sort_by(|a, b| {
        let age_a = age_secs(a.modified, now);
        let age_b = age_secs(b.modified, now);
        pile.rank(b.bytes, age_b)
            .cmp(&pile.rank(a.bytes, age_a))
            .then_with(|| a.path.cmp(&b.path))
    });
    let total = matched.len();
    let rows = matched
        .into_iter()
        .take(PAGE_CAP)
        .map(|entry| Ranked {
            name: file_name(&entry.path),
            place: place(&scan.root, &entry.path),
            reason: reason(age_secs(entry.modified, now), entry.is_dir),
            previewable: !entry.is_dir && is_safe_preview_image(&entry.path).is_some(),
            category: entry.category.as_str(),
            modified: entry.modified,
            path: entry.path.clone(),
            bytes: entry.bytes,
            is_dir: entry.is_dir,
        })
        .collect::<Vec<_>>();
    let shown = rows.len();
    PilePage {
        id: pile,
        total,
        shown,
        bytes,
        rows,
    }
}

pub fn category_page(
    scan: &Scan,
    cat: Category,
    now: u64,
    protected: &[PathBuf],
) -> PilePage {
    let mut matched: Vec<&Entry> = scan
        .entries
        .iter()
        .filter(|entry| entry.category == cat && !is_path_protected(&entry.path, protected))
        .collect();
    let bytes = matched.iter().map(|entry| entry.bytes).sum();
    matched.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    let total = matched.len();
    let rows = matched
        .into_iter()
        .take(PAGE_CAP)
        .map(|entry| Ranked {
            name: file_name(&entry.path),
            place: place(&scan.root, &entry.path),
            reason: reason(age_secs(entry.modified, now), entry.is_dir),
            previewable: !entry.is_dir && is_safe_preview_image(&entry.path).is_some(),
            category: entry.category.as_str(),
            modified: entry.modified,
            path: entry.path.clone(),
            bytes: entry.bytes,
            is_dir: entry.is_dir,
        })
        .collect::<Vec<_>>();
    let shown = rows.len();
    PilePage {
        id: PileId::Heavy,
        total,
        shown,
        bytes,
        rows,
    }
}

pub fn list_dir(root: &Path, requested: &Path) -> Result<Listing, String> {
    list_dir_with_sizes(root, requested, None, "name")
}

pub fn list_dir_with_sizes(
    root: &Path,
    requested: &Path,
    dir_sizes: Option<&HashMap<PathBuf, u64>>,
    sort: &str,
) -> Result<Listing, String> {
    let root = root
        .canonicalize()
        .map_err(|_| "That folder can't be read.".to_string())?;
    let path = requested
        .canonicalize()
        .map_err(|_| "That folder can't be read.".to_string())?;
    if !path.starts_with(&root) {
        return Err("That folder is outside the one Kept is using.".into());
    }
    if !path.is_dir() {
        return Err("That isn't a folder.".into());
    }
    let now = now_secs();
    let mut entries = Vec::new();
    let read = fs::read_dir(&path).map_err(|_| "That folder can't be read.".to_string())?;
    for item in read {
        let item = match item {
            Ok(item) => item,
            Err(_) => continue,
        };
        let child = item.path();
        if child.file_name().is_some_and(|n| n == ".kept-trash") {
            continue;
        }
        let meta = match fs::symlink_metadata(&child) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let is_link = meta.file_type().is_symlink();
        let is_dir = meta.is_dir();
        let modified = mtime(&meta);
        let bytes = if is_dir {
            dir_sizes
                .and_then(|map| map.get(&child).copied())
                .unwrap_or(0)
        } else {
            meta.len()
        };
        let reason_text = if is_link {
            "Link".to_string()
        } else if is_dir {
            if modified > 0 {
                changed_phrase(age_secs(modified, now))
            } else {
                String::new()
            }
        } else {
            changed_phrase(age_secs(modified, now))
        };
        let category = Category::from_path(&child, is_dir);
        let previewable = !is_dir && !is_link && is_safe_preview_image(&child).is_some();
        entries.push(ListedEntry {
            name: file_name(&child),
            path: child,
            bytes,
            modified,
            reason: reason_text,
            is_dir,
            category,
            previewable,
        });
    }
    match sort {
        "size" => entries.sort_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then_with(|| b.is_dir.cmp(&a.is_dir))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        }),
        "oldest" => entries.sort_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        }),
        _ => entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        }),
    }
    let truncated = entries.len() > DIR_PAGE_CAP;
    entries.truncate(DIR_PAGE_CAP);
    Ok(Listing {
        crumbs: crumbs(&root, &path),
        path,
        entries,
        truncated,
    })
}

pub fn measure(path: &Path) -> io::Result<(u64, bool)> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok((meta.len(), false));
    }
    if meta.is_file() {
        return Ok((meta.len(), false));
    }
    if !meta.is_dir() {
        return Ok((0, false));
    }
    let mut bytes = 0u64;
    for entry in WalkDir::new(path).follow_links(false).skip_hidden(false) {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_file() {
            bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    Ok((bytes, true))
}

pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    #[cfg(unix)]
    {
        disk_space_unix(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(unix)]
fn disk_space_unix(path: &Path) -> Option<DiskSpace> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let text = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
    let rc = unsafe { libc::statvfs(text.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let unit = stat.f_frsize as u64;
    Some(DiskSpace {
        total: (stat.f_blocks as u64).saturating_mul(unit),
        avail: (stat.f_bavail as u64).saturating_mul(unit),
    })
}

fn crumbs(root: &Path, path: &Path) -> Vec<Crumb> {
    let mut out = vec![Crumb {
        name: file_name(root),
        path: root.to_path_buf(),
    }];
    if path == root {
        return out;
    }
    let Ok(rel) = path.strip_prefix(root) else {
        return out;
    };
    let mut acc = root.to_path_buf();
    for component in rel.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        acc.push(name);
        out.push(Crumb {
            name: name.to_string_lossy().into_owned(),
            path: acc.clone(),
        });
    }
    out
}

fn bundle_path(root: &Path, file: &Path) -> Option<PathBuf> {
    let rel = file.strip_prefix(root).ok()?;
    let mut acc = root.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    if parts.len() < 2 {
        return None;
    }
    for component in &parts[..parts.len() - 1] {
        acc.push(component);
        if let Component::Normal(name) = component {
            if let Some(text) = name.to_str() {
                if BUNDLES.contains(&text) {
                    return Some(acc);
                }
            }
        }
    }
    None
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

pub(crate) fn mtime(meta: &Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs())
        .unwrap_or(0)
}

fn has_git(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".git"))
}

fn has_kept_trash(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".kept-trash"))
}

fn is_radar_image_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.contains("screenshot") || lower.contains("/camera/") || lower.contains("/dcim/")
}

fn is_virtual(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text == "/proc"
        || text.starts_with("/proc/")
        || text == "/sys"
        || text.starts_with("/sys/")
        || text == "/dev"
        || text.starts_with("/dev/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{age_secs, now_secs, test_dir, PileId};
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    fn stamp_dir(path: &Path, when: SystemTime) {
        #[cfg(windows)]
        {
            use std::fs::OpenOptions;
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        #[cfg(not(windows))]
        {
            File::open(path).unwrap().set_modified(when).unwrap();
        }
    }

    fn touch(path: &Path, bytes: u64, days: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let file = File::create(path).unwrap();
        file.set_len(bytes).unwrap();
        let when = SystemTime::now() - Duration::from_secs(days * crate::DAY_SECS + 3600);
        file.set_modified(when).unwrap();
    }

    #[test]
    fn scan_sorts_files_into_the_three_rules() {
        let root = test_dir("scan");
        let skip = test_dir("scan-skip");
        touch(&root.join("holiday-clip.mp4"), 80 * 1024 * 1024, 200);
        touch(&root.join("disk-image.iso"), 120 * 1024 * 1024, 2);
        touch(&root.join("old-notes.pdf"), 3 * 1024 * 1024, 400);
        touch(&root.join("lecture.mp4"), 30 * 1024 * 1024, 120);
        touch(&root.join("readme.txt"), 200, 1);
        touch(
            &root.join("proj/node_modules/pkg/a.js"),
            20 * 1024 * 1024,
            10,
        );
        touch(
            &root.join("proj/node_modules/pkg/b.js"),
            20 * 1024 * 1024,
            10,
        );
        let bundle = root.join("proj/node_modules");
        let when = SystemTime::now() - Duration::from_secs(200 * crate::DAY_SECS + 3600);
        stamp_dir(&bundle, when);

        let mut scan = scan_path(&root, &skip);
        assert!(scan.file_count >= 6);
        assert!(!scan.entries.iter().any(|e| e.path.ends_with("readme.txt")));
        let proj_size = scan.dir_sizes.get(&root.join("proj")).copied().unwrap_or(0);
        assert!(proj_size >= 40 * 1024 * 1024);

        let now = now_secs();
        let find = |name: &str| {
            scan.entries
                .iter()
                .find(|e| e.path.file_name().unwrap() == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let holiday = find("holiday-clip.mp4");
        let holiday_age = age_secs(holiday.modified, now);
        assert!(PileId::Heavy.matches(holiday.bytes, holiday_age));
        assert!(PileId::Stale.matches(holiday.bytes, holiday_age));
        assert!(PileId::Both.matches(holiday.bytes, holiday_age));

        let disk = find("disk-image.iso");
        let disk_age = age_secs(disk.modified, now);
        assert!(PileId::Heavy.matches(disk.bytes, disk_age));
        assert!(!PileId::Stale.matches(disk.bytes, disk_age));
        assert!(!PileId::Both.matches(disk.bytes, disk_age));

        let notes = find("old-notes.pdf");
        let notes_age = age_secs(notes.modified, now);
        assert!(!PileId::Heavy.matches(notes.bytes, notes_age));
        assert!(PileId::Stale.matches(notes.bytes, notes_age));
        assert!(!PileId::Both.matches(notes.bytes, notes_age));

        let lecture = find("lecture.mp4");
        let lecture_age = age_secs(lecture.modified, now);
        assert!(!PileId::Heavy.matches(lecture.bytes, lecture_age));
        assert!(!PileId::Stale.matches(lecture.bytes, lecture_age));
        assert!(PileId::Both.matches(lecture.bytes, lecture_age));

        let modules = find("node_modules");
        assert!(modules.is_dir);
        assert!(modules.bytes >= 40 * 1024 * 1024);
        let modules_age = age_secs(modules.modified, now);
        assert!(PileId::Stale.matches(modules.bytes, modules_age));
        assert!(PileId::Both.matches(modules.bytes, modules_age));
        assert!(!PileId::Heavy.matches(modules.bytes, modules_age));

        let page = pile_page(&scan, PileId::Heavy, now);
        assert!(page.rows.iter().any(|row| row.name == "disk-image.iso"));
        assert!(page.rows[0].bytes >= page.rows[1].bytes);

        let protected = vec![root.join("disk-image.iso")];
        let filtered = pile_page_with(&scan, PileId::Heavy, now, &Rules::default(), &protected);
        assert!(!filtered.rows.iter().any(|row| row.name == "disk-image.iso"));

        let cat_videos = category_page(&scan, Category::Video, now, &[]);
        assert!(cat_videos.total >= 2);

        let before = scan.total_bytes;
        scan.remove_trashed(&[root.join("disk-image.iso")]);
        assert_eq!(scan.total_bytes, before - 120 * 1024 * 1024);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&skip);
    }

    #[test]
    fn explorer_stays_inside_the_folder() {
        let root = test_dir("list");
        let other = test_dir("list-other");
        fs::create_dir(root.join("Camera")).unwrap();
        fs::write(root.join("Camera/IMG_001.jpg"), b"hi").unwrap();
        let listing = list_dir(&root, &root).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert!(listing.entries[0].is_dir);
        let nested = list_dir(&root, &root.join("Camera")).unwrap();
        assert_eq!(nested.entries[0].name, "IMG_001.jpg");
        assert!(nested.crumbs.len() == 2);
        let refused = list_dir(&root, &other);
        assert!(refused.is_err());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
    }
}
