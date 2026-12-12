//! External storage for oversized tool output.
//!
//! Large results are written into the global data directory (`~/.myriad/artifacts`)
//! and the conversation keeps a short preview plus the path, so the model can
//! `Read` the full output on demand without blowing up the context window.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_THRESHOLD: usize = 16_000;
const PREVIEW: usize = 2_000;

/// Stores oversized content and returns a preview + handle.
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root: PathBuf,
    threshold: usize,
}

impl ArtifactStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            threshold: DEFAULT_THRESHOLD,
        }
    }

    pub fn with_threshold(root: impl Into<PathBuf>, threshold: usize) -> Self {
        Self {
            root: root.into(),
            threshold,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return `content` unchanged when small, otherwise persist it and return
    /// a preview pointing at the stored file.
    pub fn externalize(&self, content: &str) -> anyhow::Result<String> {
        if content.len() <= self.threshold {
            return Ok(content.to_string());
        }
        std::fs::create_dir_all(&self.root)?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let path = self.root.join(format!("{stamp:x}-{:x}.txt", content.len()));
        std::fs::write(&path, content)?;

        let mut end = PREVIEW.min(content.len());
        while !content.is_char_boundary(end) {
            end -= 1;
        }
        Ok(format!(
            "[output too large: {} bytes; full output saved to `{}`]\n{}",
            content.len(),
            path.display(),
            &content[..end]
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_content_passes_through() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        assert_eq!(store.externalize("hello").unwrap(), "hello");
    }

    #[test]
    fn large_content_is_stored_with_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::with_threshold(dir.path(), 16);
        let content = "x".repeat(100);
        let summary = store.externalize(&content).unwrap();
        assert!(summary.contains("output too large"));
        assert!(summary.contains(dir.path().to_str().unwrap()));
        let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(files.len(), 1);
        let stored = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert_eq!(stored, content);
    }
}
