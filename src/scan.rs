use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use jwalk::WalkDir;

use crate::{
    age_secs, changed_phrase, now_secs, place, reason, PileId, BOTH_BYTES, DIR_PAGE_CAP, PAGE_CAP,
    STALE_MIN_BYTES, STORE_CAP,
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
];

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: u64,
    pub is_dir: bool,
}

#[derive(Clone, Debug)]
pub struct Scan {
    pub root: PathBuf,
    pub entries: Vec<Entry>,
    pub file_count: u64,
    pub total_bytes: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct ListedEntry {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub reason: String,
    pub is_dir: bool,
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
                    if entry.file_name() == ".git" {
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
        if has_git(&path) || path.starts_with(&skip) || is_virtual(&path) {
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

        if let Some(bundle) = bundle_path(root, &path) {
            let slot = bundles.entry(bundle.clone()).or_insert_with(|| Bundle {
                bytes: 0,
                modified: fs::metadata(&bundle).map(|m| mtime(&m)).unwrap_or(0),
            });
            slot.bytes += len;
            continue;
        }

        if len < STALE_MIN_BYTES {
            continue;
        }
        // ponytail: always keep >= 20 MB. Smaller stale candidates stop at STORE_CAP.
        if len >= BOTH_BYTES || stored_small < STORE_CAP {
            if len < BOTH_BYTES {
                stored_small += 1;
            }
            entries.push(Entry {
                path: path.to_path_buf(),
                bytes: len,
                modified,
                is_dir: false,
            });
        } else {
            truncated = true;
        }
    }

    for (path, bundle) in bundles {
        if bundle.bytes < STALE_MIN_BYTES {
            continue;
        }
        entries.push(Entry {
            path,
            bytes: bundle.bytes,
            modified: bundle.modified,
            is_dir: true,
        });
    }

    Scan {
        root: root.to_path_buf(),
        entries,
        file_count,
        total_bytes,
        errors,
        elapsed_ms: started.elapsed().as_millis(),
        truncated,
    }
}

pub fn pile_matches(scan: &Scan, pile: PileId, now: u64) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in &scan.entries {
        if pile.matches(entry.bytes, age_secs(entry.modified, now)) {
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
    pub reason: String,
    pub is_dir: bool,
}

pub fn pile_page(scan: &Scan, pile: PileId, now: u64) -> PilePage {
    let mut matched: Vec<&Entry> = scan
        .entries
        .iter()
        .filter(|entry| pile.matches(entry.bytes, age_secs(entry.modified, now)))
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

pub fn list_dir(root: &Path, requested: &Path) -> Result<Listing, String> {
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
        let meta = match fs::symlink_metadata(&child) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let is_link = meta.file_type().is_symlink();
        let is_dir = meta.is_dir();
        let modified = mtime(&meta);
        let reason = if is_link {
            "Link".to_string()
        } else if is_dir {
            String::new()
        } else {
            changed_phrase(age_secs(modified, now))
        };
        entries.push(ListedEntry {
            name: file_name(&child),
            path: child,
            bytes: if is_dir { 0 } else { meta.len() },
            reason,
            is_dir,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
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

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn mtime(meta: &Metadata) -> u64 {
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

        let scan = scan_path(&root, &skip);
        assert!(scan.file_count >= 6);
        assert!(!scan.entries.iter().any(|e| e.path.ends_with("readme.txt")));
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
