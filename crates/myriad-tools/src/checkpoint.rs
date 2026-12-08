//! Lightweight file checkpoints taken before a tool mutates a file,
//! plus zero-pollution Git shadow-index tree snapshots for full `/revert`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Pre-edit snapshot of a single workspace-relative path.
/// `backup: None` means the file did not exist before the turn and should be deleted on revert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBackup {
    pub rel_path: String,
    pub backup: Option<PathBuf>,
}

/// Summary of a workspace file restoration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub used_git_tree: bool,
}

#[derive(Debug)]
struct ActiveTurn {
    workspace: PathBuf,
    files: BTreeMap<String, Option<PathBuf>>,
}

/// Stores pre-edit snapshots so changes can be inspected or restored.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    root: PathBuf,
    active: Arc<Mutex<Option<ActiveTurn>>>,
}

impl CheckpointStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            active: Arc::new(Mutex::new(None)),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Start tracking file mutations for a single user turn.
    pub fn begin_turn(&self, workspace: &Path) {
        *self.active.lock().unwrap() = Some(ActiveTurn {
            workspace: workspace.to_path_buf(),
            files: BTreeMap::new(),
        });
    }

    /// Finish tracking and return all recorded file backups for the turn.
    pub fn finish_turn(&self) -> Vec<FileBackup> {
        let Some(turn) = self.active.lock().unwrap().take() else {
            return Vec::new();
        };
        turn.files
            .into_iter()
            .map(|(rel_path, backup)| FileBackup { rel_path, backup })
            .collect()
    }

    /// Snapshot `file` before it is modified. Returns the checkpoint path,
    /// or `None` when the file does not exist yet.
    pub fn save(&self, file: &Path) -> anyhow::Result<Option<PathBuf>> {
        let saved = if !file.exists() {
            None
        } else {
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
            Some(target)
        };

        if let Some(turn) = self.active.lock().unwrap().as_mut()
            && let Some(rel) = relative_forward(&turn.workspace, file)
        {
            turn.files.entry(rel).or_insert_with(|| saved.clone());
        }

        Ok(saved)
    }

    /// Snapshot current workspace state for `rel_paths` (used for `/unrevert`).
    pub fn capture_files_state(
        &self,
        workspace: &Path,
        rel_paths: &[String],
    ) -> anyhow::Result<Vec<FileBackup>> {
        let mut out = Vec::with_capacity(rel_paths.len());
        for rel in rel_paths {
            let abs = workspace.join(rel);
            let backup = if abs.exists() && abs.is_file() {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default();
                let name = abs
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".to_string());
                let dir = self.root.join(format!("undo-{stamp}"));
                fs::create_dir_all(&dir)?;
                let target = dir.join(name);
                fs::copy(&abs, &target)?;
                Some(target)
            } else {
                None
            };
            out.push(FileBackup {
                rel_path: rel.clone(),
                backup,
            });
        }
        Ok(out)
    }

    /// Restore workspace files from a slice of turns ordered newest-first.
    pub fn restore_files(
        workspace: &Path,
        turns_newest_first: &[Vec<FileBackup>],
    ) -> anyhow::Result<RestoreReport> {
        let mut restored = BTreeSet::new();
        let mut deleted = BTreeSet::new();

        for turn_files in turns_newest_first {
            for entry in turn_files {
                let abs = workspace.join(&entry.rel_path);
                match &entry.backup {
                    Some(backup) => {
                        if backup.exists() {
                            if let Some(parent) = abs.parent() {
                                fs::create_dir_all(parent)?;
                            }
                            fs::copy(backup, &abs)?;
                            deleted.remove(&entry.rel_path);
                            restored.insert(entry.rel_path.clone());
                        }
                    }
                    None => {
                        if abs.exists() && abs.is_file() {
                            fs::remove_file(&abs)?;
                            restored.remove(&entry.rel_path);
                            deleted.insert(entry.rel_path.clone());
                        }
                    }
                }
            }
        }

        Ok(RestoreReport {
            restored_files: restored.into_iter().collect(),
            deleted_files: deleted.into_iter().collect(),
            used_git_tree: false,
        })
    }

    /// Capture a zero-pollution Git tree OID of the workspace using a temporary shadow index.
    /// Never modifies `.git/index`, `HEAD`, `git log`, or `git stash`.
    pub fn capture_git_tree(workspace: &Path, scratch_dir: &Path) -> Option<String> {
        if !workspace.join(".git").exists() {
            return None;
        }
        let _ = fs::create_dir_all(scratch_dir);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let shadow_idx = scratch_dir.join(format!("git-idx-{}-{stamp}", std::process::id()));
        let _ = fs::remove_file(&shadow_idx);

        let add_ok = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .env("GIT_INDEX_FILE", &shadow_idx)
            .args(["add", "-A", "--", ".", ":!.myriad"])
            .output()
            .ok()
            .is_some_and(|o| o.status.success());

        if !add_ok {
            let _ = fs::remove_file(&shadow_idx);
            return None;
        }

        let tree_out = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .env("GIT_INDEX_FILE", &shadow_idx)
            .arg("write-tree")
            .output()
            .ok();
        let _ = fs::remove_file(&shadow_idx);

        let out = tree_out?;
        if !out.status.success() {
            return None;
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!oid.is_empty()).then_some(oid)
    }

    /// Restore the workspace working tree to a previously captured Git tree OID
    /// without touching `.git/index`, `HEAD`, or `.myriad/`.
    pub fn restore_git_tree(
        workspace: &Path,
        scratch_dir: &Path,
        target_tree: &str,
    ) -> anyhow::Result<RestoreReport> {
        let current_tree = Self::capture_git_tree(workspace, scratch_dir);
        let mut restored = Vec::new();
        let mut deleted = Vec::new();

        if let Some(cur) = &current_tree {
            if cur == target_tree {
                return Ok(RestoreReport {
                    restored_files: Vec::new(),
                    deleted_files: Vec::new(),
                    used_git_tree: true,
                });
            }
            let diff_out = Command::new("git")
                .arg("-C")
                .arg(workspace)
                .args(["diff-tree", "-r", "--name-status", cur, target_tree])
                .output()?;
            if diff_out.status.success() {
                for line in String::from_utf8_lossy(&diff_out.stdout).lines() {
                    let mut parts = line.splitn(2, '\t');
                    let Some(status) = parts.next() else {
                        continue;
                    };
                    let Some(path) = parts.next() else {
                        continue;
                    };
                    let rel = path.trim();
                    if rel.is_empty() || rel.starts_with(".git/") || rel.starts_with(".myriad/") {
                        continue;
                    }
                    if status.starts_with('D') {
                        deleted.push(rel.to_string());
                    } else {
                        restored.push(rel.to_string());
                    }
                }
            }
        }

        let _ = fs::create_dir_all(scratch_dir);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let shadow_idx = scratch_dir.join(format!("git-restore-{}-{stamp}", std::process::id()));
        let _ = fs::remove_file(&shadow_idx);

        let read_out = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .env("GIT_INDEX_FILE", &shadow_idx)
            .args(["read-tree", target_tree])
            .output()?;
        if !read_out.status.success() {
            let _ = fs::remove_file(&shadow_idx);
            anyhow::bail!(
                "git read-tree failed: {}",
                String::from_utf8_lossy(&read_out.stderr)
            );
        }

        let checkout_out = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .env("GIT_INDEX_FILE", &shadow_idx)
            .args(["checkout-index", "-a", "-f"])
            .output()?;
        let _ = fs::remove_file(&shadow_idx);
        if !checkout_out.status.success() {
            anyhow::bail!(
                "git checkout-index failed: {}",
                String::from_utf8_lossy(&checkout_out.stderr)
            );
        }

        for rel in &deleted {
            let abs = workspace.join(rel);
            if abs.exists() && abs.is_file() {
                let _ = fs::remove_file(&abs);
            }
        }

        Ok(RestoreReport {
            restored_files: restored,
            deleted_files: deleted,
            used_git_tree: true,
        })
    }
}

fn relative_forward(workspace: &Path, file: &Path) -> Option<String> {
    let rel = file.strip_prefix(workspace).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    (!parts.is_empty()).then(|| parts.join("/"))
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

    #[test]
    fn turn_checkpoint_restores_modified_and_deletes_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let existing = ws.join("src/lib.rs");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, "v1").unwrap();
        let created = ws.join("src/new.rs");

        let store = CheckpointStore::new(ws.join(".myriad/checkpoints"));
        store.begin_turn(ws);
        store.save(&existing).unwrap();
        fs::write(&existing, "v2").unwrap();
        store.save(&existing).unwrap();
        fs::write(&existing, "v3").unwrap();
        store.save(&created).unwrap();
        fs::write(&created, "new file").unwrap();

        let backups = store.finish_turn();
        assert_eq!(backups.len(), 2);

        let report = CheckpointStore::restore_files(ws, &[backups]).unwrap();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "v1");
        assert!(!created.exists());
        assert_eq!(report.restored_files, vec!["src/lib.rs"]);
        assert_eq!(report.deleted_files, vec!["src/new.rs"]);
    }

    #[test]
    fn git_shadow_tree_restores_bash_and_tool_changes_without_touching_git_state() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        assert!(Command::new("git").arg("-C").arg(ws).arg("init").output().unwrap().status.success());
        Command::new("git").arg("-C").arg(ws).args(["config", "user.email", "test@example.com"]).output().unwrap();
        Command::new("git").arg("-C").arg(ws).args(["config", "user.name", "Tester"]).output().unwrap();
        fs::write(ws.join("tracked.txt"), "base").unwrap();
        Command::new("git").arg("-C").arg(ws).args(["add", "tracked.txt"]).output().unwrap();
        Command::new("git").arg("-C").arg(ws).args(["commit", "-m", "init"]).output().unwrap();

        let head_before = String::from_utf8_lossy(
            &Command::new("git").arg("-C").arg(ws).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .to_string();

        let scratch = ws.join(".myriad/checkpoints");
        let pre_tree = CheckpointStore::capture_git_tree(ws, &scratch).expect("git tree");

        // Simulate Bash modifying tracked file + creating untracked file
        fs::write(ws.join("tracked.txt"), "mutated by bash").unwrap();
        fs::write(ws.join("bash_created.txt"), "temp").unwrap();

        let report = CheckpointStore::restore_git_tree(ws, &scratch, &pre_tree).unwrap();
        assert!(report.used_git_tree);
        assert_eq!(fs::read_to_string(ws.join("tracked.txt")).unwrap(), "base");
        assert!(!ws.join("bash_created.txt").exists());

        let head_after = String::from_utf8_lossy(
            &Command::new("git").arg("-C").arg(ws).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .to_string();
        assert_eq!(head_before, head_after);
        let stash_out = Command::new("git").arg("-C").arg(ws).args(["stash", "list"]).output().unwrap();
        assert!(stash_out.stdout.is_empty());
    }
}
