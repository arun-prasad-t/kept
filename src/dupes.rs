use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::is_path_protected;
use crate::scan::Entry;
use crate::{age_secs, now_secs, place, reason};

/// Minimum file size considered for exact duplicate detection (256 KB).
pub const DUPE_MIN_BYTES: u64 = 256 * 1024;
const PARTIAL_WINDOW: usize = 4096;
const FULL_BUFFER: usize = 64 * 1024;
pub const DUPE_GROUP_CAP: usize = 200;

#[derive(Clone, Debug)]
pub struct DuplicateFile {
    pub path: PathBuf,
    pub name: String,
    pub place: String,
    pub bytes: u64,
    pub modified: u64,
    pub reason: String,
    pub category: &'static str,
    pub previewable: bool,
}

#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub hash: String,
    pub bytes: u64,
    pub wasted_bytes: u64,
    pub files: Vec<DuplicateFile>,
}

#[derive(Clone, Debug)]
pub struct DuplicateReport {
    pub groups: Vec<DuplicateGroup>,
    pub total_groups: usize,
    pub total_extra_files: usize,
    pub total_wasted_bytes: u64,
    pub elapsed_ms: u128,
}

impl DuplicateReport {
    pub fn remove_paths(&mut self, removed: &[PathBuf]) {
        if removed.is_empty() {
            return;
        }
        for group in &mut self.groups {
            group
                .files
                .retain(|file| !removed.iter().any(|r| file.path == *r || file.path.starts_with(r)));
            group.wasted_bytes = if group.files.len() > 1 {
                group.bytes.saturating_mul((group.files.len() - 1) as u64)
            } else {
                0
            };
        }
        self.groups.retain(|group| group.files.len() >= 2);
        self.groups.sort_by(|a, b| {
            b.wasted_bytes
                .cmp(&a.wasted_bytes)
                .then_with(|| b.bytes.cmp(&a.bytes))
        });
        self.total_groups = self.groups.len();
        self.total_extra_files = self.groups.iter().map(|g| g.files.len() - 1).sum();
        self.total_wasted_bytes = self.groups.iter().map(|g| g.wasted_bytes).sum();
    }
}

pub fn find_duplicates(
    root: &Path,
    entries: &[Entry],
    protected: &[PathBuf],
) -> DuplicateReport {
    let started = Instant::now();
    let now = now_secs();

    // Stage 1: Group candidate files by exact byte length.
    let mut by_size: HashMap<u64, Vec<&Entry>> = HashMap::new();
    for entry in entries {
        if entry.is_dir || entry.bytes < DUPE_MIN_BYTES {
            continue;
        }
        if is_path_protected(&entry.path, protected) {
            continue;
        }
        by_size.entry(entry.bytes).or_default().push(entry);
    }

    // Stage 2: Partial fingerprint (first 4 KB + last 4 KB) for size collisions.
    let mut by_full: HashMap<(u64, [u8; 32]), Vec<&Entry>> = HashMap::new();
    for (bytes, candidates) in by_size {
        if candidates.len() < 2 {
            continue;
        }
        let mut by_partial: HashMap<[u8; 32], Vec<&Entry>> = HashMap::new();
        for entry in candidates {
            if let Ok(sig) = partial_hash(&entry.path, bytes) {
                by_partial.entry(sig).or_default().push(entry);
            }
        }
        // Stage 3: Full streaming SHA-256 for partial fingerprint collisions.
        for (_, partial_group) in by_partial {
            if partial_group.len() < 2 {
                continue;
            }
            for entry in partial_group {
                if let Ok(digest) = full_hash(&entry.path) {
                    by_full.entry((bytes, digest)).or_default().push(entry);
                }
            }
        }
    }

    let mut groups: Vec<DuplicateGroup> = Vec::new();
    for ((bytes, digest), mut matched) in by_full {
        if matched.len() < 2 {
            continue;
        }
        matched.sort_by(|a, b| a.modified.cmp(&b.modified).then_with(|| a.path.cmp(&b.path)));
        let files = matched
            .into_iter()
            .map(|entry| {
                let name = entry
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| entry.path.to_string_lossy().into_owned());
                DuplicateFile {
                    place: place(root, &entry.path),
                    reason: reason(age_secs(entry.modified, now), false),
                    category: entry.category.as_str(),
                    previewable: crate::is_safe_preview_image(&entry.path).is_some(),
                    name,
                    path: entry.path.clone(),
                    bytes: entry.bytes,
                    modified: entry.modified,
                }
            })
            .collect::<Vec<_>>();
        let wasted_bytes = bytes.saturating_mul((files.len() - 1) as u64);
        groups.push(DuplicateGroup {
            hash: to_hex(&digest),
            bytes,
            wasted_bytes,
            files,
        });
    }

    groups.sort_by(|a, b| {
        b.wasted_bytes
            .cmp(&a.wasted_bytes)
            .then_with(|| b.bytes.cmp(&a.bytes))
    });
    let total_groups = groups.len();
    let total_extra_files = groups.iter().map(|g| g.files.len() - 1).sum();
    let total_wasted_bytes = groups.iter().map(|g| g.wasted_bytes).sum();
    groups.truncate(DUPE_GROUP_CAP);

    DuplicateReport {
        groups,
        total_groups,
        total_extra_files,
        total_wasted_bytes,
        elapsed_ms: started.elapsed().as_millis(),
    }
}

fn partial_hash(path: &Path, len: u64) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; PARTIAL_WINDOW];
    let n = file.read(&mut buf)?;
    hasher.update(&buf[..n]);
    if len > (PARTIAL_WINDOW as u64) * 2 {
        file.seek(SeekFrom::End(-(PARTIAL_WINDOW as i64)))?;
        let n = file.read(&mut buf)?;
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn full_hash(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; FULL_BUFFER];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 so duplicate checking needs zero extra crates.
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_dir, Category};
    use std::fs;

    #[test]
    fn sha256_matches_nist_vectors() {
        let empty = Sha256::new().finalize();
        assert_eq!(
            to_hex(&empty),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            to_hex(&h.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn finds_exact_duplicates_and_ignores_different_content() {
        let root = test_dir("dupes");
        let a = root.join("a.bin");
        let b = root.join("b.bin");
        let c = root.join("c.bin");
        let same = vec![42u8; 300 * 1024];
        let mut diff = same.clone();
        diff[150 * 1024] = 99;
        fs::write(&a, &same).unwrap();
        fs::write(&b, &same).unwrap();
        fs::write(&c, &diff).unwrap();

        let entries = vec![
            Entry {
                path: a.clone(),
                bytes: same.len() as u64,
                modified: 100,
                is_dir: false,
                category: Category::Other,
            },
            Entry {
                path: b.clone(),
                bytes: same.len() as u64,
                modified: 200,
                is_dir: false,
                category: Category::Other,
            },
            Entry {
                path: c,
                bytes: diff.len() as u64,
                modified: 150,
                is_dir: false,
                category: Category::Other,
            },
        ];

        let mut report = find_duplicates(&root, &entries, &[]);
        assert_eq!(report.total_groups, 1);
        assert_eq!(report.total_extra_files, 1);
        assert_eq!(report.total_wasted_bytes, same.len() as u64);
        assert_eq!(report.groups[0].files[0].path, a);
        assert_eq!(report.groups[0].files[1].path, b);

        report.remove_paths(&[b]);
        assert_eq!(report.total_groups, 0);
        assert_eq!(report.total_wasted_bytes, 0);
        let _ = fs::remove_dir_all(&root);
    }
}
