use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

pub const MANIFEST_VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    Ok,
    FilenameOnly,
    OcrPending,
    NoText,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub mtime_ns: u64,
    pub size_bytes: u64,
    pub status: EntryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default)]
    pub ocr_done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub folder: String,
    pub entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedFileInfo {
    pub rel_path: String,
    pub status: EntryStatus,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct ManifestDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: Vec<String>,
}

impl Manifest {
    pub fn empty(folder: impl Into<String>) -> Self {
        Self {
            version: MANIFEST_VERSION,
            folder: folder.into(),
            entries: BTreeMap::new(),
        }
    }

    /// Load an existing Manifest; returns an empty one if missing, corrupt, or wrong version.
    pub fn load(path: &Path, folder: &str) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::empty(folder);
        };
        match serde_json::from_str::<Manifest>(&raw) {
            Ok(m) if m.version == MANIFEST_VERSION => m,
            _ => Self::empty(folder),
        }
    }

    /// Persist atomically via temp file + rename so crashes never corrupt the Manifest.
    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);

        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    pub fn skipped_entries(&self) -> Vec<SkippedFileInfo> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                matches!(
                    e.status,
                    EntryStatus::NoText | EntryStatus::Skipped | EntryStatus::OcrPending
                )
            })
            .map(|(rel_path, e)| SkippedFileInfo {
                rel_path: rel_path.clone(),
                status: e.status,
                reason: e.skip_reason.clone().unwrap_or_else(|| match e.status {
                    EntryStatus::OcrPending => "queued for OS-native OCR".into(),
                    EntryStatus::NoText => "no extractable text (scanned or empty)".into(),
                    _ => "skipped".into(),
                }),
            })
            .collect()
    }

    pub fn ocr_pending_paths(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, e)| e.status == EntryStatus::OcrPending && !e.ocr_done)
            .map(|(k, _)| k.clone())
            .collect()
    }
}

/// Partition current disk scan (`rel_path -> (mtime_ns, size_bytes)`) against the previous Manifest.
pub fn diff_manifest(old: &Manifest, disk: &BTreeMap<String, (u64, u64)>) -> ManifestDiff {
    let mut diff = ManifestDiff::default();

    for (rel_path, &(mtime_ns, size_bytes)) in disk {
        match old.entries.get(rel_path) {
            None => diff.added.push(rel_path.clone()),
            Some(prev) if prev.mtime_ns == mtime_ns && prev.size_bytes == size_bytes => {
                diff.unchanged.push(rel_path.clone());
            }
            Some(_) => diff.modified.push(rel_path.clone()),
        }
    }

    for rel_path in old.entries.keys() {
        if !disk.contains_key(rel_path) {
            diff.deleted.push(rel_path.clone());
        }
    }

    diff
}
