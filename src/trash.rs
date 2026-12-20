use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::is_path_protected;
use crate::scan::measure;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrashItem {
    pub id: String,
    pub name: String,
    pub original: PathBuf,
    pub stored: PathBuf,
    pub bytes: u64,
    pub trashed_at: u64,
    pub is_dir: bool,
}

pub struct TrashBatch {
    pub moved: Vec<TrashItem>,
    pub errors: Vec<String>,
}

pub struct TrashStore {
    pub(crate) dir: PathBuf,
    items: Vec<TrashItem>,
    next: u64,
}

#[derive(Serialize, Deserialize)]
struct Journal {
    items: Vec<TrashItem>,
}

impl TrashStore {
    pub fn open(dir: PathBuf) -> Self {
        let mut store = Self {
            dir,
            items: Vec::new(),
            next: 0,
        };
        store.ensure_nomedia();
        store.load();
        store
    }

    pub fn items(&self) -> &[TrashItem] {
        &self.items
    }

    pub fn bytes(&self) -> u64 {
        self.items.iter().map(|item| item.bytes).sum()
    }

    pub fn trash_paths(&mut self, root: &Path, paths: &[String]) -> TrashBatch {
        self.trash_paths_checked(root, paths, &[])
    }

    pub fn trash_paths_checked(
        &mut self,
        root: &Path,
        paths: &[String],
        protected: &[PathBuf],
    ) -> TrashBatch {
        let mut moved = Vec::new();
        let mut errors = Vec::new();
        if paths.is_empty() {
            errors.push("Select at least one file.".to_string());
            return TrashBatch { moved, errors };
        }
        for path in paths {
            match self.trash_one(root, Path::new(path), protected) {
                Ok(item) => moved.push(item),
                Err(error) => errors.push(error),
            }
        }
        TrashBatch { moved, errors }
    }

    pub fn restore(&mut self, ids: &[String]) -> TrashBatch {
        let mut moved = Vec::new();
        let mut errors = Vec::new();
        if ids.is_empty() {
            errors.push("Select at least one item.".to_string());
            return TrashBatch { moved, errors };
        }
        for id in ids {
            match self.restore_one(id) {
                Ok(item) => moved.push(item),
                Err(error) => errors.push(error),
            }
        }
        TrashBatch { moved, errors }
    }

    pub fn destroy(&mut self, ids: &[String]) -> (usize, Vec<String>) {
        let (removed, _, errors) = self.destroy_with_bytes(ids);
        (removed, errors)
    }

    pub fn destroy_with_bytes(&mut self, ids: &[String]) -> (usize, u64, Vec<String>) {
        let wanted: Vec<TrashItem> = self
            .items
            .iter()
            .filter(|item| ids.iter().any(|id| id == &item.id))
            .cloned()
            .collect();
        self.delete_items(&wanted)
    }

    pub fn empty(&mut self) -> (usize, Vec<String>) {
        let (removed, _, errors) = self.empty_with_bytes();
        (removed, errors)
    }

    pub fn empty_with_bytes(&mut self) -> (usize, u64, Vec<String>) {
        let wanted = self.items.clone();
        self.delete_items(&wanted)
    }

    fn ensure_nomedia(&self) {
        if self.dir.is_dir() {
            let marker = self.dir.join(".nomedia");
            if !marker.exists() {
                let _ = File::create(marker);
            }
        }
    }

    fn trash_one(
        &mut self,
        root: &Path,
        path: &Path,
        protected: &[PathBuf],
    ) -> Result<TrashItem, String> {
        let path = self.checked(root, path)?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "item".to_string());
        if is_path_protected(&path, protected) {
            return Err(format!(
                "{name} is protected. Remove protection in Settings to move it."
            ));
        }
        let (bytes, is_dir) = measure(&path).map_err(|_| "That file isn't there.".to_string())?;
        self.next += 1;
        let id = format!("t{}-{}", unix_secs(), self.next);
        let stored_dir = self.dir.join("items").join(&id);
        fs::create_dir_all(&stored_dir)
            .map_err(|error| format!("Couldn't make room in Trash for {name} ({error})."))?;
        self.ensure_nomedia();
        let stored = stored_dir.join(&name);
        if let Err(error) = move_entry(&path, &stored, is_dir) {
            let _ = fs::remove_dir_all(&stored_dir);
            return Err(format!("Couldn't move {name} ({error})."));
        }
        let item = TrashItem {
            id,
            name,
            original: path,
            stored,
            bytes,
            trashed_at: unix_secs(),
            is_dir,
        };
        self.items.push(item.clone());
        if let Err(error) = self.save() {
            let saved = self.items.pop().expect("just pushed");
            let _ = move_entry(&saved.stored, &saved.original, saved.is_dir);
            let _ = fs::remove_dir(saved.stored.parent().unwrap_or(&self.dir));
            return Err(format!(
                "Couldn't record {0} in Trash ({error}).",
                saved.name
            ));
        }
        Ok(item)
    }

    fn restore_one(&mut self, id: &str) -> Result<TrashItem, String> {
        let pos = self
            .items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| "That item isn't in Trash.".to_string())?;
        let item = self.items[pos].clone();
        if item.original.exists() {
            return Err(format!("{} is already back.", item.name));
        }
        let parent = item
            .original
            .parent()
            .ok_or_else(|| format!("The original folder for {} is gone.", item.name))?;
        if !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("Couldn't recreate folder for {} ({error}).", item.name))?;
        }
        move_entry(&item.stored, &item.original, item.is_dir)
            .map_err(|error| format!("Couldn't put {} back ({error}).", item.name))?;
        if let Some(dir) = item.stored.parent() {
            let _ = fs::remove_dir(dir);
        }
        self.items.remove(pos);
        let _ = self.save();
        Ok(item)
    }

    fn delete_items(&mut self, wanted: &[TrashItem]) -> (usize, u64, Vec<String>) {
        let mut removed = 0usize;
        let mut freed_bytes = 0u64;
        let mut errors = Vec::new();
        for item in wanted {
            let result = if item.is_dir {
                fs::remove_dir_all(&item.stored)
            } else {
                fs::remove_file(&item.stored)
            };
            match result {
                Ok(()) => {
                    if let Some(dir) = item.stored.parent() {
                        let _ = fs::remove_dir(dir);
                    }
                    self.items.retain(|kept| kept.id != item.id);
                    removed += 1;
                    freed_bytes = freed_bytes.saturating_add(item.bytes);
                }
                Err(error) => errors.push(format!("Couldn't delete {} ({error}).", item.name)),
            }
        }
        let _ = self.save();
        (removed, freed_bytes, errors)
    }

    fn checked(&self, root: &Path, path: &Path) -> Result<PathBuf, String> {
        let root = root
            .canonicalize()
            .map_err(|_| "The current folder can't be read.".to_string())?;
        let meta = fs::symlink_metadata(path).map_err(|_| "That file isn't there.".to_string())?;
        // For symlinks, resolve only the parent so we trash the link itself rather
        // than following it to a target outside root.
        let resolved = if meta.file_type().is_symlink() {
            let parent = path
                .parent()
                .ok_or_else(|| "That file isn't there.".to_string())?
                .canonicalize()
                .map_err(|_| "That file isn't there.".to_string())?;
            let name = path
                .file_name()
                .ok_or_else(|| "That file isn't there.".to_string())?;
            parent.join(name)
        } else {
            path.canonicalize()
                .map_err(|_| "That file isn't there.".to_string())?
        };
        if resolved == root {
            return Err("Kept won't move the folder it is measuring.".into());
        }
        if !resolved.starts_with(&root) {
            return Err("That file is outside the folder Kept is using.".into());
        }
        let trash = if self.dir.exists() {
            self.dir.canonicalize().unwrap_or_else(|_| self.dir.clone())
        } else {
            self.dir.clone()
        };
        if resolved.starts_with(&trash) || trash.starts_with(&resolved) {
            return Err("That's Kept's own trash.".into());
        }
        Ok(resolved)
    }

    fn load(&mut self) {
        let path = self.journal();
        let Ok(bytes) = fs::read(&path) else {
            return;
        };
        match serde_json::from_slice::<Journal>(&bytes) {
            Ok(journal) => {
                self.items = journal.items;
                self.heal();
                self.next = self.items.len() as u64;
            }
            Err(_) => {
                let _ = fs::rename(&path, self.dir.join("journal.json.broken"));
            }
        }
    }

    fn heal(&mut self) {
        self.items.retain(|item| item.stored.exists());
    }

    fn save(&mut self) -> io::Result<()> {
        self.heal();
        fs::create_dir_all(&self.dir)?;
        self.ensure_nomedia();
        let body = serde_json::to_vec_pretty(&Journal {
            items: self.items.clone(),
        })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let tmp = self.dir.join("journal.json.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        fs::rename(tmp, self.journal())?;
        Ok(())
    }

    fn journal(&self) -> PathBuf {
        self.dir.join("journal.json")
    }
}

/// Fast atomic rename first; falls back to verified copy-then-remove when
/// Android 11–16 FUSE or cross-volume boundaries reject `rename(2)`.
pub(crate) fn move_entry(src: &Path, dst: &Path, is_dir: bool) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(error) if should_fallback_copy(&error) => copy_and_remove(src, dst, is_dir),
        Err(error) => Err(error),
    }
}

fn should_fallback_copy(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::CrossesDevices
    ) {
        return true;
    }
    // EXDEV=18, EPERM=1, EACCES=13 on Unix/Android FUSE
    matches!(error.raw_os_error(), Some(18) | Some(1) | Some(13))
}

fn copy_and_remove(src: &Path, dst: &Path, is_dir: bool) -> io::Result<()> {
    if is_dir {
        let result = copy_dir_verified(src, dst);
        if let Err(error) = result {
            let _ = fs::remove_dir_all(dst);
            return Err(error);
        }
        fs::remove_dir_all(src)
    } else {
        let result = copy_file_verified(src, dst);
        if let Err(error) = result {
            let _ = fs::remove_file(dst);
            return Err(error);
        }
        fs::remove_file(src)
    }
}

fn copy_file_verified(src: &Path, dst: &Path) -> io::Result<u64> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = fs::read_link(src)?;
            std::os::unix::fs::symlink(target, dst)?;
            return Ok(0);
        }
        #[cfg(not(unix))]
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "symlink copy unsupported",
            ));
        }
    }
    let expected = meta.len();
    let copied = fs::copy(src, dst)?;
    if let Ok(file) = File::open(dst) {
        let _ = file.sync_all();
    }
    let actual = fs::metadata(dst)?.len();
    if copied != expected || actual != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "copied file size mismatch",
        ));
    }
    Ok(actual)
}

fn copy_dir_verified(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_verified(&child_src, &child_dst)?;
        } else {
            copy_file_verified(&child_src, &child_dst)?;
        }
    }
    Ok(())
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir;

    #[test]
    fn trash_and_restore_round_trip_with_nomedia() {
        let root = test_dir("trash-root");
        let data = test_dir("trash-data");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/notes.txt"), b"hello").unwrap();
        let mut store = TrashStore::open(data.clone());
        assert!(data.join(".nomedia").exists());
        let batch = store.trash_paths(&root, &[root.join("sub/notes.txt").display().to_string()]);
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        assert!(!root.join("sub/notes.txt").exists());
        assert_eq!(store.items().len(), 1);
        // Remove the parent directory and verify restore recreates it.
        fs::remove_dir(root.join("sub")).unwrap();
        let id = batch.moved[0].id.clone();
        let back = store.restore(&[id]);
        assert!(back.errors.is_empty(), "{:?}", back.errors);
        assert_eq!(fs::read(root.join("sub/notes.txt")).unwrap(), b"hello");
        assert!(store.items().is_empty());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn copy_and_remove_fallback_works_for_file_and_dir() {
        let root = test_dir("trash-copy");
        let file_src = root.join("video.mp4");
        let file_dst = root.join("video-moved.mp4");
        fs::write(&file_src, b"0123456789abcdef").unwrap();
        copy_and_remove(&file_src, &file_dst, false).unwrap();
        assert!(!file_src.exists());
        assert_eq!(fs::read(&file_dst).unwrap(), b"0123456789abcdef");

        let dir_src = root.join("bundle");
        let dir_dst = root.join("bundle-moved");
        fs::create_dir_all(dir_src.join("nested")).unwrap();
        fs::write(dir_src.join("nested/a.bin"), b"payload").unwrap();
        copy_and_remove(&dir_src, &dir_dst, true).unwrap();
        assert!(!dir_src.exists());
        assert_eq!(fs::read(dir_dst.join("nested/a.bin")).unwrap(), b"payload");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_a_file_outside_the_folder() {
        let root = test_dir("trash-jail");
        let other = test_dir("trash-outside");
        let data = test_dir("trash-jail-data");
        fs::write(other.join("secret.txt"), b"no").unwrap();
        let mut store = TrashStore::open(data.clone());
        let batch = store.trash_paths(&root, &[other.join("secret.txt").display().to_string()]);
        assert!(batch.moved.is_empty());
        assert!(other.join("secret.txt").exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn refuses_protected_paths_and_tracks_destroyed_bytes() {
        let root = test_dir("trash-prot");
        let data = test_dir("trash-prot-data");
        let protected = root.join("keep.txt");
        let normal = root.join("bye.txt");
        fs::write(&protected, b"important").unwrap();
        fs::write(&normal, b"1234567890").unwrap();
        let mut store = TrashStore::open(data.clone());
        let batch = store.trash_paths_checked(
            &root,
            &[
                protected.display().to_string(),
                normal.display().to_string(),
            ],
            &[protected.clone()],
        );
        assert_eq!(batch.moved.len(), 1);
        assert_eq!(batch.errors.len(), 1);
        assert!(protected.exists());
        let id = batch.moved[0].id.clone();
        let (removed, freed, errors) = store.destroy_with_bytes(&[id]);
        assert!(errors.is_empty());
        assert_eq!(removed, 1);
        assert_eq!(freed, 10);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&data);
    }
}
