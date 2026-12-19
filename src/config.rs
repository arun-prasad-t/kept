use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{BOTH_BYTES, BOTH_DAYS, HEAVY_BYTES, STALE_DAYS, STALE_MIN_BYTES};

const MB: u64 = 1024 * 1024;
const KB: u64 = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rules {
    pub heavy_bytes: u64,
    pub stale_min_bytes: u64,
    pub stale_days: u64,
    pub both_bytes: u64,
    pub both_days: u64,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            heavy_bytes: HEAVY_BYTES,
            stale_min_bytes: STALE_MIN_BYTES,
            stale_days: STALE_DAYS,
            both_bytes: BOTH_BYTES,
            both_days: BOTH_DAYS,
        }
    }
}

impl Rules {
    pub fn is_custom(&self) -> bool {
        *self != Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(MB..=5_000 * MB).contains(&self.heavy_bytes) {
            return Err("Heavy size must be between 1 MB and 5,000 MB.".into());
        }
        if !(64 * KB..=500 * MB).contains(&self.stale_min_bytes) {
            return Err("Stale minimum size must be between 64 KB and 500 MB.".into());
        }
        if !(7..=3_650).contains(&self.stale_days) {
            return Err("Stale days must be between 7 and 3,650.".into());
        }
        if !(MB..=5_000 * MB).contains(&self.both_bytes) {
            return Err("Heavy and stale size must be between 1 MB and 5,000 MB.".into());
        }
        if !(7..=3_650).contains(&self.both_days) {
            return Err("Heavy and stale days must be between 7 and 3,650.".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedConfig {
    #[serde(default)]
    rules: Rules,
    #[serde(default)]
    protected: Vec<String>,
    #[serde(default)]
    reclaimed_bytes: u64,
    #[serde(default)]
    reclaimed_count: u64,
}

pub struct AppConfig {
    dir: PathBuf,
    pub rules: Rules,
    pub protected: Vec<PathBuf>,
    pub reclaimed_bytes: u64,
    pub reclaimed_count: u64,
}

impl AppConfig {
    pub fn open(dir: PathBuf) -> Self {
        let mut config = Self {
            dir,
            rules: Rules::default(),
            protected: Vec::new(),
            reclaimed_bytes: 0,
            reclaimed_count: 0,
        };
        config.load();
        config
    }

    pub fn set_rules(&mut self, rules: Rules) -> Result<(), String> {
        rules.validate()?;
        self.rules = rules;
        self.save()
            .map_err(|error| format!("Couldn't save settings ({error})."))
    }

    pub fn reset_rules(&mut self) -> Result<(), String> {
        self.rules = Rules::default();
        self.save()
            .map_err(|error| format!("Couldn't save settings ({error})."))
    }

    pub fn set_protected(&mut self, path: &Path, protect: bool) -> Result<bool, String> {
        let normalized = normalize_path(path);
        let changed = if protect {
            if self.protected.iter().any(|existing| existing == &normalized) {
                false
            } else {
                self.protected.push(normalized);
                true
            }
        } else {
            let before = self.protected.len();
            self.protected.retain(|existing| existing != &normalized);
            self.protected.len() != before
        };
        if changed {
            self.save()
                .map_err(|error| format!("Couldn't save protected items ({error})."))?;
        }
        Ok(protect)
    }

    pub fn is_protected(&self, path: &Path) -> bool {
        is_path_protected(path, &self.protected)
    }

    pub fn protected_strings(&self) -> Vec<String> {
        self.protected
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    pub fn record_reclaimed(&mut self, count: u64, bytes: u64) {
        if count == 0 && bytes == 0 {
            return;
        }
        self.reclaimed_count = self.reclaimed_count.saturating_add(count);
        self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(bytes);
        let _ = self.save();
    }

    fn load(&mut self) {
        let path = self.file();
        let Ok(bytes) = fs::read(&path) else {
            return;
        };
        match serde_json::from_slice::<PersistedConfig>(&bytes) {
            Ok(data) => {
                if data.rules.validate().is_ok() {
                    self.rules = data.rules;
                }
                self.protected = data
                    .protected
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect();
                self.reclaimed_bytes = data.reclaimed_bytes;
                self.reclaimed_count = data.reclaimed_count;
            }
            Err(_) => {
                let _ = fs::rename(&path, self.dir.join("config.json.broken"));
            }
        }
    }

    pub fn save(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let data = PersistedConfig {
            rules: self.rules.clone(),
            protected: self.protected_strings(),
            reclaimed_bytes: self.reclaimed_bytes,
            reclaimed_count: self.reclaimed_count,
        };
        let body = serde_json::to_vec_pretty(&data)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let tmp = self.dir.join("config.json.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        fs::rename(tmp, self.file())?;
        Ok(())
    }

    fn file(&self) -> PathBuf {
        self.dir.join("config.json")
    }
}

pub fn is_path_protected(path: &Path, protected: &[PathBuf]) -> bool {
    protected
        .iter()
        .any(|prot| path == prot.as_path() || path.starts_with(prot))
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir;

    #[test]
    fn config_persists_rules_protected_and_reclaimed() {
        let dir = test_dir("cfg");
        let target = dir.join("keep-me");
        fs::create_dir_all(&target).unwrap();

        let mut cfg = AppConfig::open(dir.clone());
        assert!(!cfg.rules.is_custom());
        let custom = Rules {
            heavy_bytes: 100 * MB,
            stale_min_bytes: 2 * MB,
            stale_days: 90,
            both_bytes: 25 * MB,
            both_days: 60,
        };
        cfg.set_rules(custom.clone()).unwrap();
        assert!(cfg.rules.is_custom());
        cfg.set_protected(&target, true).unwrap();
        cfg.record_reclaimed(3, 50 * MB);

        let reloaded = AppConfig::open(dir.clone());
        assert_eq!(reloaded.rules, custom);
        assert!(reloaded.is_protected(&target));
        assert!(reloaded.is_protected(&target.join("nested.bin")));
        assert_eq!(reloaded.reclaimed_count, 3);
        assert_eq!(reloaded.reclaimed_bytes, 50 * MB);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_rejects_invalid_rules() {
        let dir = test_dir("cfg-invalid");
        let mut cfg = AppConfig::open(dir.clone());
        let bad = Rules {
            heavy_bytes: 1024,
            ..Rules::default()
        };
        assert!(cfg.set_rules(bad).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
