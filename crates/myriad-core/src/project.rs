//! Persistent registry of user-added workspace projects.
//!
//! Separate from standalone (unscoped) sessions, matching ZCode's split between
//! workspace-bound projects and workspace-free sessions. Removing a project
//! unregisters it here without deleting files on disk or its session logs.

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::session::default_home;

/// A registered workspace project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProjectRegistryFile {
    #[serde(default)]
    projects: Vec<ProjectEntry>,
}

/// Persistent JSON-backed store of registered workspace projects.
#[derive(Debug, Clone)]
pub struct ProjectStore {
    path: PathBuf,
}

impl ProjectStore {
    /// Global store at `$MYRIAD_HOME/projects.json` (default `~/.myriad/projects.json`).
    pub fn global() -> Self {
        Self::open(default_home().join("projects.json"))
    }

    /// Open a store backed by a specific JSON path (useful for isolated tests).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// List all registered projects, most recently updated first.
    pub fn list(&self) -> anyhow::Result<Vec<ProjectEntry>> {
        let mut entries = self.read_entries()?;
        entries.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        Ok(entries)
    }

    /// Register or touch a workspace directory, deduplicating by canonical path.
    pub fn add(&self, dir: &Path, name: Option<&str>) -> anyhow::Result<ProjectEntry> {
        let expanded = expand_home(dir);
        anyhow::ensure!(
            expanded.is_dir(),
            "project directory does not exist: {}",
            expanded.display()
        );
        let canonical = expanded.canonicalize().unwrap_or(expanded);
        let canonical_str = canonical.display().to_string();
        let default_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("workspace")
            .to_string();
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        self.with_lock(|entries| {
            let now = now_ms();
            if let Some(existing) = entries
                .iter_mut()
                .find(|entry| paths_equal(&entry.path, &canonical))
            {
                if let Some(next_name) = clean_name {
                    existing.name = next_name;
                }
                existing.path = canonical_str;
                existing.updated_at_ms = now;
                return Ok(existing.clone());
            }

            let entry = ProjectEntry {
                id: project_id_for(&canonical_str),
                name: clean_name.unwrap_or(default_name),
                path: canonical_str,
                created_at_ms: now,
                updated_at_ms: now,
            };
            entries.push(entry.clone());
            Ok(entry)
        })
    }

    /// Rename a registered project by id.
    pub fn rename(&self, id: &str, name: &str) -> anyhow::Result<ProjectEntry> {
        let clean = name.trim();
        anyhow::ensure!(!clean.is_empty(), "project name is required");
        self.with_lock(|entries| {
            let entry = entries
                .iter_mut()
                .find(|entry| entry.id == id)
                .with_context(|| format!("unknown project `{id}`"))?;
            entry.name = clean.to_string();
            entry.updated_at_ms = now_ms();
            Ok(entry.clone())
        })
    }

    /// Remove a project from the registry without deleting files or session history.
    pub fn remove(&self, id: &str) -> anyhow::Result<bool> {
        self.with_lock(|entries| {
            let before = entries.len();
            entries.retain(|entry| entry.id != id);
            Ok(entries.len() != before)
        })
    }

    /// Find a registered project matching `dir`.
    pub fn find_by_path(&self, dir: &Path) -> Option<ProjectEntry> {
        let expanded = expand_home(dir);
        let canonical = expanded.canonicalize().unwrap_or(expanded);
        self.read_entries()
            .ok()?
            .into_iter()
            .find(|entry| paths_equal(&entry.path, &canonical))
    }

    fn read_entries(&self) -> anyhow::Result<Vec<ProjectEntry>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        let parsed: ProjectRegistryFile = serde_json::from_str(&raw)
            .with_context(|| format!("invalid project registry {}", self.path.display()))?;
        Ok(parsed.projects)
    }

    fn with_lock<T>(
        &self,
        f: impl FnOnce(&mut Vec<ProjectEntry>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock_file = File::create(&lock_path)?;
        lock_file.lock_exclusive()?;
        let mut entries = self.read_entries()?;
        let result = f(&mut entries);
        if result.is_ok() {
            let payload = serde_json::to_string_pretty(&ProjectRegistryFile { projects: entries })?;
            let tmp_path = self.path.with_extension("json.tmp");
            fs::write(&tmp_path, payload)?;
            fs::rename(&tmp_path, &self.path)?;
        }
        let _ = lock_file.unlock();
        result
    }
}

/// Deterministic short id for a canonical workspace path.
pub fn project_id_for(canonical_path: &str) -> String {
    let mut hasher = DefaultHasher::new();
    canonical_path.hash(&mut hasher);
    format!("proj_{:012x}", hasher.finish() & 0xFFFF_FFFF_FFFF)
}

fn paths_equal(recorded: &str, canonical: &Path) -> bool {
    let p = Path::new(recorded);
    let rec = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    rec == canonical
}

fn expand_home(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| (raw == "~").then_some(""))
    else {
        return path.to_path_buf();
    };
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(rest))
        .unwrap_or_else(|| path.to_path_buf())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_dedup_rename_and_remove_persist_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::open(dir.path().join("projects.json"));
        let ws = dir.path().join("my-repo");
        fs::create_dir_all(&ws).unwrap();

        let added = store.add(&ws, None).unwrap();
        assert_eq!(added.name, "my-repo");

        // Adding again deduplicates by canonical path and updates name if given.
        let again = store.add(&ws, Some("Custom Repo")).unwrap();
        assert_eq!(again.id, added.id);
        assert_eq!(again.name, "Custom Repo");
        assert_eq!(store.list().unwrap().len(), 1);

        let renamed = store.rename(&added.id, "Renamed Repo").unwrap();
        assert_eq!(renamed.name, "Renamed Repo");
        assert_eq!(store.find_by_path(&ws).unwrap().name, "Renamed Repo");

        assert!(store.remove(&added.id).unwrap());
        assert!(store.list().unwrap().is_empty());
        // Removing does not delete the workspace directory itself.
        assert!(ws.is_dir());
    }

    #[test]
    fn rejects_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::open(dir.path().join("projects.json"));
        let missing = dir.path().join("does-not-exist");
        assert!(store.add(&missing, None).is_err());
    }
}
