//! Lightweight file checkpoints taken before a tool mutates a file,
//! plus zero-pollution Git shadow-index tree snapshots for full `/revert`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Maximum patch size returned by [`CheckpointStore::diff_git_trees`].
const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;
const PATCH_TRUNCATION_MARKER: &str = "… patch truncated: patch exceeds the 2 MiB limit\n";

fn is_valid_tree_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Decode git output as UTF-8, falling back to lossy decoding only when the
/// bytes are not valid UTF-8.
fn lossy_owned(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec())
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn cap_patch(patch: String) -> String {
    if patch.len() <= MAX_PATCH_BYTES {
        return patch;
    }
    // Reserve room for the separator newline (when needed) plus the marker so
    // the returned patch stays within MAX_PATCH_BYTES.
    let budget = MAX_PATCH_BYTES.saturating_sub(PATCH_TRUNCATION_MARKER.len() + 1);
    let mut cut = budget.min(patch.len());
    while cut > 0 && !patch.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = patch[..cut].to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(PATCH_TRUNCATION_MARKER);
    out
}

#[cfg(unix)]
fn create_checkpoint_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
}

#[cfg(not(unix))]
fn create_checkpoint_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn mode_path(backup: &Path) -> PathBuf {
    let mut path = backup.as_os_str().to_owned();
    path.push(".mode");
    path.into()
}

fn copy_to_backup(source: &Path, backup: &Path) -> std::io::Result<()> {
    fs::copy(source, backup)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(backup)?.permissions().mode() & 0o777;
        fs::set_permissions(backup, fs::Permissions::from_mode(0o600))?;
        fs::write(mode_path(backup), mode.to_le_bytes())?;
    }
    Ok(())
}

fn restore_backup(backup: &Path, target: &Path) -> std::io::Result<()> {
    fs::copy(backup, target)?;
    #[cfg(unix)]
    if let Ok(bytes) = fs::read(mode_path(backup))
        && let Ok(mode) = <[u8; 4]>::try_from(bytes)
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = u32::from_le_bytes(mode) & 0o777;
        fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn unique_stamp() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{stamp}-{seq}", std::process::id())
}

// Recheck recorded paths at restore time: the workspace may have changed
// since the original edit, including a directory becoming a symlink.
fn workspace_file(workspace: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(!rel.is_empty(), "empty checkpoint path");
    let mut path = workspace.to_path_buf();
    for part in Path::new(rel).components() {
        let std::path::Component::Normal(name) = part else {
            anyhow::bail!("invalid checkpoint path `{rel}`");
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => anyhow::ensure!(
                !meta.is_symlink(),
                "checkpoint path traverses a symlink: `{rel}`"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::ensure!(!path.is_dir(), "expected a file at `{rel}`");
    Ok(path)
}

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

/// Per-file line counts for a session-wide review diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiffStat {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub status: String,
}

/// Aggregate diff between two workspace snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDiff {
    pub patch: String,
    pub files: Vec<FileDiffStat>,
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
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            let dir = self.root.join(unique_stamp());
            create_checkpoint_dir(&dir)?;
            let target = dir.join(name);
            copy_to_backup(file, &target)?;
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
            let abs = workspace_file(workspace, rel)?;
            let backup = if abs.try_exists()? {
                let name = abs
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".to_string());
                let dir = self.root.join(format!("undo-{}", unique_stamp()));
                create_checkpoint_dir(&dir)?;
                let target = dir.join(name);
                copy_to_backup(&abs, &target)?;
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

        // Only the oldest pre-edit state for each path matters. Validate
        // the entire restore before changing any files or advancing history.
        let mut targets = BTreeMap::new();
        for entry in turns_newest_first.iter().flatten() {
            targets.insert(&entry.rel_path, &entry.backup);
        }
        for (rel, backup) in &targets {
            workspace_file(workspace, rel)?;
            if let Some(source) = backup {
                anyhow::ensure!(
                    fs::symlink_metadata(source).is_ok_and(|meta| meta.is_file()),
                    "missing or invalid checkpoint backup for `{rel}`"
                );
            }
        }
        for (rel, backup) in targets {
            let abs = workspace.join(rel);
            if let Some(source) = backup {
                if let Some(parent) = abs.parent() {
                    fs::create_dir_all(parent)?;
                }
                restore_backup(source, &abs)?;
                restored.insert(rel.clone());
            } else if abs.try_exists()? {
                fs::remove_file(&abs)?;
                deleted.insert(rel.clone());
            }
        }

        Ok(RestoreReport {
            restored_files: restored.into_iter().collect(),
            deleted_files: deleted.into_iter().collect(),
            used_git_tree: false,
        })
    }

    /// The shadow index omits ignored files. Supplement the Git snapshot only
    /// for those paths, so a later tool backup cannot overwrite an earlier
    /// shell edit that Git already restored.
    pub fn restore_turns(
        &self,
        workspace: &Path,
        tree: Option<&str>,
        turns: &[Vec<FileBackup>],
    ) -> anyhow::Result<RestoreReport> {
        let Some(tree) = tree else {
            return Self::restore_files(workspace, turns);
        };
        let mut report = Self::restore_git_tree(workspace, &self.root, tree)?;
        let mut ignored = Vec::new();
        let mut checked = BTreeSet::new();
        for entry in turns.iter().flatten().rev() {
            if !checked.insert(&entry.rel_path) {
                continue;
            }
            let status = Command::new("git")
                .arg("-C")
                .arg(workspace)
                .args(["check-ignore", "--no-index", "-q", "--", &entry.rel_path])
                .output()?
                .status;
            match status.code() {
                Some(0) => ignored.push(entry.clone()),
                Some(1) => (),
                _ => anyhow::bail!("could not check ignore rules for {}", entry.rel_path),
            }
        }
        if !ignored.is_empty() {
            let files = Self::restore_files(workspace, &[ignored])?;
            report.restored_files.extend(files.restored_files);
            report.deleted_files.extend(files.deleted_files);
        }
        Ok(report)
    }

    /// Capture a zero-pollution Git tree OID of the workspace using a temporary shadow index.
    /// Never modifies `.git/index`, `HEAD`, `git log`, or `git stash`.
    pub fn capture_git_tree(workspace: &Path, scratch_dir: &Path) -> Option<String> {
        if !workspace.join(".git").exists() {
            return None;
        }
        let _ = fs::create_dir_all(scratch_dir);
        let shadow_idx = scratch_dir.join(format!("git-idx-{}", unique_stamp()));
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

    /// Aggregate unified diff between two captured Git tree OIDs.
    ///
    /// Used by the Web review panel to show the net change of a whole session
    /// (baseline tree before the first turn vs. the current workspace tree).
    pub fn diff_git_trees(
        workspace: &Path,
        from_tree: &str,
        to_tree: &str,
    ) -> anyhow::Result<TreeDiff> {
        anyhow::ensure!(
            is_valid_tree_oid(from_tree),
            "invalid from_tree OID `{from_tree}`: expected a 40- or 64-character hex tree OID"
        );
        anyhow::ensure!(
            is_valid_tree_oid(to_tree),
            "invalid to_tree OID `{to_tree}`: expected a 40- or 64-character hex tree OID"
        );
        let git = |args: &[&str]| -> anyhow::Result<std::process::Output> {
            let output = Command::new("git")
                .arg("-C")
                .arg(workspace)
                .args(args)
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(output)
        };

        // Stream the patch with a hard cap on bytes read: collecting the
        // full `git diff` output first (as `.output()` does) defeats
        // MAX_PATCH_BYTES — a workspace with a huge new file would OOM
        // before `cap_patch` ever ran.
        let patch = {
            let mut child = Command::new("git")
                .arg("-C")
                .arg(workspace)
                .args([
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--find-renames",
                    from_tree,
                    to_tree,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let stdout = child.stdout.take().expect("stdout piped above");
            let mut buf = Vec::new();
            stdout
                .take(MAX_PATCH_BYTES as u64 + 1)
                .read_to_end(&mut buf)?;
            let capped = buf.len() > MAX_PATCH_BYTES;
            // The Take adaptor owned the read end and is dropped by now, so
            // a still-writing git gets SIGPIPE/EPIPE rather than blocking
            // on a pipe nobody drains.
            let status = child.wait()?;
            // When the cap fired, git dies from the broken pipe — that is
            // the expected truncation path, not a diff failure.
            anyhow::ensure!(
                capped || status.success(),
                "git diff {} {} failed",
                from_tree,
                to_tree
            );
            cap_patch(lossy_owned(&buf))
        };

        let numstat = git(&[
            "diff",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            from_tree,
            to_tree,
        ])?;
        let name_status = git(&[
            "diff",
            "--name-status",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            from_tree,
            to_tree,
        ])?;

        // `git diff --name-status -z`: "STATUS\0path\0", and for renames /
        // copies "R100\0old\0new\0" (status may carry a similarity score).
        // `-z` never quotes paths, so braces, spaces, tabs and non-ASCII
        // filenames survive verbatim.
        let statuses = {
            let text = lossy_owned(&name_status.stdout);
            let tokens: Vec<&str> = text.split('\0').filter(|t| !t.is_empty()).collect();
            let mut map: HashMap<String, String> = HashMap::new();
            let mut i = 0;
            while i < tokens.len() {
                let code = tokens[i];
                i += 1;
                let Some(kind) = code.chars().next() else {
                    continue;
                };
                let status = match kind {
                    'A' => "added",
                    'D' => "deleted",
                    'R' => "renamed",
                    'C' => "copied",
                    'T' => "typechange",
                    _ => "modified",
                };
                if kind == 'R' || kind == 'C' {
                    // Skip the source path; key on the destination.
                    if i + 1 >= tokens.len() {
                        break;
                    }
                    let dst = tokens[i + 1];
                    i += 2;
                    map.insert(dst.to_string(), status.to_string());
                } else {
                    if i >= tokens.len() {
                        break;
                    }
                    let path = tokens[i];
                    i += 1;
                    map.insert(path.to_string(), status.to_string());
                }
            }
            map
        };

        // `git diff --numstat -z`: "added<TAB>deleted<TAB>path\0"; renames /
        // copies emit an empty path after the second TAB followed by the
        // source and destination paths as separate NUL-terminated fields:
        // "added<TAB>deleted<TAB>\0old\0new\0".
        let mut files = Vec::new();
        {
            let text = lossy_owned(&numstat.stdout);
            let tokens: Vec<&str> = text.split('\0').filter(|t| !t.is_empty()).collect();
            let mut i = 0;
            while i < tokens.len() {
                let header = tokens[i];
                i += 1;
                let mut parts = header.splitn(3, '\t');
                let (Some(added), Some(removed), Some(path_part)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let path = if path_part.is_empty() {
                    if i + 1 >= tokens.len() {
                        break;
                    }
                    // tokens[i] is the source path; tokens[i + 1] is the
                    // destination, which is the path we report.
                    let dst = tokens[i + 1];
                    i += 2;
                    dst
                } else {
                    path_part
                };
                if path.is_empty() {
                    continue;
                }
                let status = statuses
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| "modified".into());
                files.push(FileDiffStat {
                    path: path.to_string(),
                    added: added.trim().parse().unwrap_or(0),
                    removed: removed.trim().parse().unwrap_or(0),
                    status,
                });
            }
        }

        Ok(TreeDiff { patch, files })
    }

    /// Restore the workspace working tree to a previously captured Git tree OID
    /// without touching `.git/index`, `HEAD`, or `.myriad/`.
    pub fn restore_git_tree(
        workspace: &Path,
        scratch_dir: &Path,
        target_tree: &str,
    ) -> anyhow::Result<RestoreReport> {
        anyhow::ensure!(
            is_valid_tree_oid(target_tree),
            "invalid target_tree OID `{target_tree}`: expected a 40- or 64-character hex tree OID"
        );
        let current_tree = Self::capture_git_tree(workspace, scratch_dir);
        let mut restored = Vec::new();
        let mut deleted = Vec::new();

        // Without the current tree we cannot compute deletions; proceeding
        // would write target files but leave extra files behind while
        // reporting a successful restore. Refuse instead.
        let Some(cur) = current_tree else {
            anyhow::bail!(
                "cannot capture current workspace tree; refusing partial git-tree restore"
            );
        };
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
            .args([
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-status",
                &cur,
                target_tree,
            ])
            .output()?;
        anyhow::ensure!(
            diff_out.status.success(),
            "git diff-tree failed: {}",
            String::from_utf8_lossy(&diff_out.stderr).trim()
        );
        // --no-renames gives one path per status, independent of local
        // copy detection settings. Never delete a lossy-decoded filename.
        let text = std::str::from_utf8(&diff_out.stdout)?;
        let mut tokens = text.split('\0').filter(|token| !token.is_empty());
        while let Some(status) = tokens.next() {
            let kind = status.chars().next().unwrap_or_default();
            let Some(rel) = tokens.next() else {
                break;
            };
            if rel.is_empty() || rel.starts_with(".git/") || rel.starts_with(".myriad/") {
                continue;
            }
            if kind == 'D' {
                deleted.push(rel.to_string());
            } else {
                restored.push(rel.to_string());
            }
        }

        let _ = fs::create_dir_all(scratch_dir);
        let shadow_idx = scratch_dir.join(format!("git-restore-{}", unique_stamp()));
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

        let restored_paths: BTreeSet<_> = restored.iter().map(Path::new).collect();
        for rel in &deleted {
            let abs = workspace.join(rel);
            // checkout-index may already have replaced this directory with
            // a file or symlink. Do not follow a restored parent into it.
            if Path::new(rel)
                .ancestors()
                .skip(1)
                .any(|ancestor| restored_paths.contains(ancestor))
            {
                continue;
            }
            match fs::symlink_metadata(&abs) {
                Ok(meta) if meta.is_dir() => continue,
                Ok(_) => fs::remove_file(&abs)
                    .with_context(|| format!("removing `{}`", abs.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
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

    fn git_ok(ws: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git_repo(ws: &Path) {
        git_ok(ws, &["init"]);
        git_ok(ws, &["config", "user.email", "test@example.com"]);
        git_ok(ws, &["config", "user.name", "Tester"]);
    }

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
    fn missing_backup_fails_before_mutating_any_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("new"), "keep").unwrap();
        let files = vec![
            FileBackup {
                rel_path: "new".into(),
                backup: None,
            },
            FileBackup {
                rel_path: "old".into(),
                backup: Some(ws.join("missing")),
            },
        ];
        assert!(CheckpointStore::restore_files(ws, &[files]).is_err());
        assert_eq!(fs::read_to_string(ws.join("new")).unwrap(), "keep");
    }

    #[test]
    fn file_snapshots_reject_paths_outside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        fs::create_dir(&ws).unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, "keep").unwrap();
        let store = CheckpointStore::new(dir.path().join("backups"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), ws.join("link")).unwrap();
        for rel_path in [
            "../outside".to_string(),
            outside.display().to_string(),
            #[cfg(unix)]
            "link/outside".to_string(),
        ] {
            assert!(
                store
                    .capture_files_state(&ws, std::slice::from_ref(&rel_path))
                    .is_err()
            );
            let file = FileBackup {
                rel_path,
                backup: None,
            };
            assert!(CheckpointStore::restore_files(&ws, &[vec![file]]).is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_restore_removes_new_symlinks_including_dangling_links() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        init_git_repo(ws);
        let scratch = ws.join(".myriad/checkpoints");
        let before = CheckpointStore::capture_git_tree(ws, &scratch).unwrap();
        std::os::unix::fs::symlink("missing", ws.join("dangling")).unwrap();
        std::os::unix::fs::symlink(".", ws.join("directory")).unwrap();
        let report = CheckpointStore::restore_git_tree(ws, &scratch, &before).unwrap();
        assert_eq!(report.deleted_files, ["dangling", "directory"]);
        assert!(!ws.join("dangling").is_symlink());
        assert!(!ws.join("directory").is_symlink());
    }

    #[test]
    fn git_shadow_tree_restores_bash_and_tool_changes_without_touching_git_state() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(ws)
                .arg("init")
                .output()
                .unwrap()
                .status
                .success()
        );
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["config", "user.name", "Tester"])
            .output()
            .unwrap();
        fs::write(ws.join("tracked.txt"), "base").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["add", "tracked.txt"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["commit", "-m", "init"])
            .output()
            .unwrap();

        let head_before = String::from_utf8_lossy(
            &Command::new("git")
                .arg("-C")
                .arg(ws)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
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
            &Command::new("git")
                .arg("-C")
                .arg(ws)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .to_string();
        assert_eq!(head_before, head_after);
        let stash_out = Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["stash", "list"])
            .output()
            .unwrap();
        assert!(stash_out.stdout.is_empty());
    }

    #[test]
    fn diffs_renames_with_the_destination_path_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(ws)
                .arg("init")
                .output()
                .unwrap()
                .status
                .success()
        );
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["config", "user.name", "Tester"])
            .output()
            .unwrap();
        fs::write(ws.join("old.txt"), "same\n").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["add", "-A"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["commit", "-m", "init"])
            .output()
            .unwrap();

        let scratch = ws.join(".myriad/checkpoints");
        let base = CheckpointStore::capture_git_tree(ws, &scratch).expect("base tree");
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(ws)
                .args(["mv", "old.txt", "new.txt"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let head = CheckpointStore::capture_git_tree(ws, &scratch).expect("head tree");

        let diff = CheckpointStore::diff_git_trees(ws, &base, &head).unwrap();
        assert_eq!(diff.files.len(), 1, "{}", diff.patch);
        assert_eq!(diff.files[0].path, "new.txt");
        assert_eq!(diff.files[0].status, "renamed");
    }

    #[test]
    fn diffs_two_git_trees_with_per_file_stats() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(ws)
                .arg("init")
                .output()
                .unwrap()
                .status
                .success()
        );
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["config", "user.name", "Tester"])
            .output()
            .unwrap();
        fs::write(ws.join("a.txt"), "one\n").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["add", "-A"])
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["commit", "-m", "init"])
            .output()
            .unwrap();

        let scratch = ws.join(".myriad/checkpoints");
        let base = CheckpointStore::capture_git_tree(ws, &scratch).expect("base tree");
        fs::write(ws.join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(ws.join("b.txt"), "new\n").unwrap();
        let head = CheckpointStore::capture_git_tree(ws, &scratch).expect("head tree");

        let diff = CheckpointStore::diff_git_trees(ws, &base, &head).unwrap();
        assert!(diff.patch.contains("+two"), "{}", diff.patch);
        assert!(diff.patch.contains("+new"), "{}", diff.patch);
        assert_eq!(diff.files.len(), 2);
        let a = diff.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert_eq!((a.added, a.removed), (1, 0));
        let b = diff.files.iter().find(|f| f.path == "b.txt").unwrap();
        assert_eq!(b.status, "added");
    }

    #[test]
    fn diff_z_handles_brace_space_unicode_filenames_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        init_git_repo(ws);
        fs::write(ws.join("old {brace}.txt"), "same\nline\n").unwrap();
        fs::write(ws.join("sp ace.txt"), "a\n").unwrap();
        fs::write(ws.join("unicode-文件.txt"), "u\n").unwrap();
        git_ok(ws, &["add", "-A"]);
        git_ok(ws, &["commit", "-m", "init"]);

        let scratch = ws.join(".myriad/checkpoints");
        let base = CheckpointStore::capture_git_tree(ws, &scratch).expect("base tree");
        git_ok(ws, &["mv", "old {brace}.txt", "new {brace} renamed.txt"]);
        fs::write(ws.join("sp ace.txt"), "a\nb\n").unwrap();
        fs::write(ws.join("unicode-文件.txt"), "u\nv\n").unwrap();
        fs::write(ws.join("added {x}.txt"), "new\n").unwrap();
        let head = CheckpointStore::capture_git_tree(ws, &scratch).expect("head tree");

        let diff = CheckpointStore::diff_git_trees(ws, &base, &head).unwrap();
        let by_path: HashMap<&str, &FileDiffStat> =
            diff.files.iter().map(|f| (f.path.as_str(), f)).collect();
        assert_eq!(
            diff.files.len(),
            4,
            "files: {:?}\npatch:\n{}",
            diff.files,
            diff.patch
        );

        let renamed = by_path["new {brace} renamed.txt"];
        assert_eq!(renamed.status, "renamed");
        assert_eq!((renamed.added, renamed.removed), (0, 0));

        let added = by_path["added {x}.txt"];
        assert_eq!(added.status, "added");
        assert_eq!((added.added, added.removed), (1, 0));

        let spaced = by_path["sp ace.txt"];
        assert_eq!(spaced.status, "modified");
        assert_eq!((spaced.added, spaced.removed), (1, 0));

        let unicode = by_path["unicode-文件.txt"];
        assert_eq!(unicode.status, "modified");
        assert_eq!((unicode.added, unicode.removed), (1, 0));

        assert!(diff.patch.contains("+b"), "{}", diff.patch);
        assert!(diff.patch.contains("+v"), "{}", diff.patch);
    }

    #[test]
    fn diff_rejects_invalid_tree_oids_before_invoking_git() {
        // A non-git tempdir: reaching git would fail differently, so an
        // "invalid ... OID" error proves validation happens first.
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let valid = "a".repeat(40);
        for bad in [
            "",
            "not-hex",
            "abc123",
            &"a".repeat(39),
            &"a".repeat(41),
            &"g".repeat(40),
            &"a".repeat(63),
        ] {
            let err = CheckpointStore::diff_git_trees(ws, bad, &valid)
                .expect_err("invalid from_tree must be rejected");
            assert!(err.to_string().contains("invalid"), "{bad:?}: {err}");
            assert!(err.to_string().contains("OID"), "{bad:?}: {err}");
            let err = CheckpointStore::diff_git_trees(ws, &valid, bad)
                .expect_err("invalid to_tree must be rejected");
            assert!(err.to_string().contains("invalid"), "{bad:?}: {err}");
        }
        // 64-char (SHA-256) OIDs pass validation and only fail at git itself
        // in this non-repo directory.
        let err = CheckpointStore::diff_git_trees(ws, &"a".repeat(64), &valid)
            .expect_err("non-repo git call must fail");
        assert!(!err.to_string().contains("invalid"), "{err}");
    }

    #[test]
    fn diff_caps_patch_at_two_mib_with_truncation_marker() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        init_git_repo(ws);
        fs::write(ws.join("large.txt"), "").unwrap();
        git_ok(ws, &["add", "-A"]);
        git_ok(ws, &["commit", "-m", "init"]);

        let scratch = ws.join(".myriad/checkpoints");
        let base = CheckpointStore::capture_git_tree(ws, &scratch).expect("base tree");
        let mut content = String::with_capacity(3 * 1024 * 1024);
        for i in 0..60_000 {
            content.push_str(&format!("line-{i:06} xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"));
        }
        assert!(content.len() > MAX_PATCH_BYTES);
        fs::write(ws.join("large.txt"), &content).unwrap();
        let head = CheckpointStore::capture_git_tree(ws, &scratch).expect("head tree");

        let diff = CheckpointStore::diff_git_trees(ws, &base, &head).unwrap();
        assert!(
            diff.patch.len() <= MAX_PATCH_BYTES,
            "patch len {} exceeds cap",
            diff.patch.len()
        );
        assert!(
            diff.patch.contains("patch truncated"),
            "missing truncation marker; tail: {}",
            &diff.patch[diff.patch.len().saturating_sub(200)..]
        );
        assert!(diff.patch.ends_with('\n'));
        // Per-file stats are independent of the capped patch.
        let large = diff.files.iter().find(|f| f.path == "large.txt").unwrap();
        assert_eq!(large.added, 60_000);
    }

    #[cfg(unix)]
    #[test]
    fn private_backups_restore_working_file_modes_on_revert_and_undo() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join("script");
        let store = CheckpointStore::new(ws.join("checkpoints"));
        fs::write(&file, "before").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
        store.begin_turn(ws);
        store.save(&file).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let undo = store.capture_files_state(ws, &["script".into()]).unwrap();
        fs::remove_file(&file).unwrap();
        CheckpointStore::restore_files(ws, &[store.finish_turn()]).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o751
        );
        CheckpointStore::restore_files(ws, &[undo]).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_dirs_and_backups_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let store_root = ws.join(".myriad/checkpoints");
        let file = ws.join("secret.txt");
        fs::write(&file, "secret").unwrap();
        // Make the source world-readable; the backup must still be 0o600.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

        let store = CheckpointStore::new(&store_root);
        let saved = store.save(&file).unwrap().expect("checkpoint");
        let dir_mode = fs::metadata(saved.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "checkpoint dir mode: {dir_mode:o}");
        let file_mode = fs::metadata(&saved).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600, "backup file mode: {file_mode:o}");

        let captured = store
            .capture_files_state(ws, &["secret.txt".to_string()])
            .unwrap();
        let undo = captured[0].backup.clone().expect("undo backup");
        let undo_mode = fs::metadata(&undo).unwrap().permissions().mode();
        assert_eq!(undo_mode & 0o777, 0o600, "undo backup mode: {undo_mode:o}");
        let undo_dir_mode = fs::metadata(undo.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            undo_dir_mode & 0o777,
            0o700,
            "undo dir mode: {undo_dir_mode:o}"
        );
    }
}
