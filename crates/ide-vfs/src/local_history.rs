use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_SNAPSHOTS_PER_FILE: usize = 30;
static NEXT_SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalHistoryEntry {
    pub id: String,
    pub timestamp_secs: u64,
    pub label: String,
    pub content: String,
    pub line_count: usize,
}

#[derive(Debug, Clone)]
pub struct LocalHistoryStore {
    storage_dir: PathBuf,
}

impl LocalHistoryStore {
    pub fn new(storage_dir: PathBuf) -> Self {
        Self { storage_dir }
    }

    fn history_dir(&self) -> PathBuf {
        self.storage_dir.join("local_history")
    }

    fn file_history_path(&self, file_path: &Path) -> PathBuf {
        let normalized = normalize_history_key(file_path);
        let hash = fnv1a_64(normalized.as_bytes());
        self.history_dir().join(format!("{hash:016x}.json"))
    }

    /// Records a new snapshot for `file_path`.
    /// Deduplicates against the most recent snapshot and caps history at 30 entries per file.
    /// Returns `Ok(true)` if a new snapshot was written, `Ok(false)` if deduplicated.
    pub fn record_snapshot(&self, file_path: &Path, label: &str, content: &str) -> Result<bool> {
        let mut entries = self.list_snapshots(file_path);
        if entries.first().is_some_and(|latest| latest.content == content) {
            return Ok(false);
        }

        let timestamp_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let seq = NEXT_SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("{timestamp_secs}-{seq}");
        let line_count = if content.is_empty() {
            1
        } else {
            content.lines().count().max(1)
        };

        entries.insert(
            0,
            LocalHistoryEntry {
                id,
                timestamp_secs,
                label: label.to_string(),
                content: content.to_string(),
                line_count,
            },
        );
        if entries.len() > MAX_SNAPSHOTS_PER_FILE {
            entries.truncate(MAX_SNAPSHOTS_PER_FILE);
        }

        let dir = self.history_dir();
        fs::create_dir_all(&dir).with_context(|| {
            format!(
                "Failed to create local history directory: {}",
                dir.display()
            )
        })?;
        let target = self.file_history_path(file_path);
        let json = serde_json::to_string_pretty(&entries)
            .context("Failed to serialize local history snapshots")?;
        fs::write(&target, json)
            .with_context(|| format!("Failed to write local history file: {}", target.display()))?;
        Ok(true)
    }

    /// Lists recorded snapshots for `file_path`, ordered newest first.
    pub fn list_snapshots(&self, file_path: &Path) -> Vec<LocalHistoryEntry> {
        let target = self.file_history_path(file_path);
        let Ok(raw) = fs::read_to_string(&target) else {
            return Vec::new();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// Returns a specific snapshot by `id` for `file_path`.
    pub fn get_snapshot(&self, file_path: &Path, id: &str) -> Option<LocalHistoryEntry> {
        self.list_snapshots(file_path)
            .into_iter()
            .find(|entry| entry.id == id)
    }
}

fn normalize_history_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        raw.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        raw
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}
