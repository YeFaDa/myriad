//! Lightweight file checkpoints taken before a tool mutates a file.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Stores pre-edit snapshots so changes can be inspected or restored.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    root: PathBuf,
}

impl CheckpointStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Snapshot `file` before it is modified. Returns the checkpoint path,
    /// or `None` when the file does not exist yet.
    pub fn save(&self, file: &Path) -> anyhow::Result<Option<PathBuf>> {
        if !file.exists() {
            return Ok(None);
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let dir = self.root.join(stamp.to_string());
        fs::create_dir_all(&dir)?;
        let target = dir.join(name);
        fs::copy(file, &target)?;
        Ok(Some(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "original").unwrap();

        let store = CheckpointStore::new(dir.path().join("ckpt"));
        let saved = store.save(&file).unwrap().expect("checkpoint");
        assert_eq!(fs::read_to_string(saved).unwrap(), "original");
        assert!(
            store
                .save(&dir.path().join("missing.txt"))
                .unwrap()
                .is_none()
        );
    }
}
