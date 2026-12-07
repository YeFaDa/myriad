//! Git worktree pool: isolated workspaces for parallel writers.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

/// One checked-out worktree.
#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
}

/// Creates, inspects, merges and reclaims worktrees of one repository.
#[derive(Debug, Clone)]
pub struct WorktreePool {
    repo: PathBuf,
    root: PathBuf,
}

impl WorktreePool {
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        let repo = repo.into();
        let root = repo.join(".myriad/worktrees");
        Self { repo, root }
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Create `branch` in a fresh worktree based on `base` (e.g. `HEAD`).
    pub fn create(&self, branch: &str, base: &str) -> anyhow::Result<Worktree> {
        std::fs::create_dir_all(&self.root)?;
        let path = self.root.join(sanitize(branch));
        if path.exists() {
            let _ = self.git_in(
                &self.repo,
                &["worktree", "remove", "--force", path.to_str().unwrap()],
            );
            let _ = std::fs::remove_dir_all(&path);
            let _ = self.git_in(&self.repo, &["branch", "-D", branch]);
        }
        self.git_in(
            &self.repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                path.to_str().unwrap(),
                base,
            ],
        )
        .with_context(|| format!("creating worktree `{branch}`"))?;
        Ok(Worktree {
            path,
            branch: branch.to_string(),
        })
    }

    /// Uncommitted diff of a worktree (staged + unstaged).
    pub fn diff(&self, worktree: &Worktree) -> anyhow::Result<String> {
        // Record intent-to-add so brand-new files appear in the diff.
        self.git_in(&worktree.path, &["add", "-N", "-A"])?;
        self.git_in(&worktree.path, &["diff", "HEAD"])
    }

    /// Short diff stat, used by the verifier gate.
    pub fn diff_stat(&self, worktree: &Worktree) -> anyhow::Result<String> {
        self.git_in(&worktree.path, &["add", "-N", "-A"])?;
        self.git_in(&worktree.path, &["diff", "--stat", "HEAD"])
    }

    /// Commit everything in the worktree.
    pub fn commit_all(&self, worktree: &Worktree, message: &str) -> anyhow::Result<()> {
        self.git_in(&worktree.path, &["add", "-A"])?;
        self.git_in(&worktree.path, &["commit", "-m", message])?;
        Ok(())
    }

    /// Merge a worktree branch into `target` (the main checkout).
    pub fn merge(&self, worktree: &Worktree, target: &str) -> anyhow::Result<()> {
        let dirty = self.git_in(
            &self.repo,
            &["status", "--porcelain", "--untracked-files=no"],
        )?;
        if !dirty.trim().is_empty() {
            bail!("main worktree has uncommitted changes; commit or stash before merging");
        }
        let current = self.git_in(&self.repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        if current.trim() != target {
            self.git_in(&self.repo, &["checkout", target])?;
        }
        self.git_in(
            &self.repo,
            &[
                "merge",
                "--no-ff",
                &worktree.branch,
                "-m",
                &format!("merge {}", worktree.branch),
            ],
        )?;
        Ok(())
    }

    /// Reclaim a worktree (force: discard uncommitted changes).
    pub fn release(&self, worktree: &Worktree, force: bool) -> anyhow::Result<()> {
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        let path = worktree.path.to_str().unwrap().to_string();
        args.push(&path);
        self.git_in(&self.repo, &args)?;
        Ok(())
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> anyhow::Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .context("running git")?;
        if !output.status.success() {
            bail!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn sanitize(branch: &str) -> String {
    branch
        .chars()
        .map(|c| if c == '/' { '-' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path) {
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-b", "main"]);
        std::fs::write(dir.join("main.txt"), "base\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "base"]);
    }

    #[test]
    fn create_diff_merge_and_release() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let pool = WorktreePool::new(dir.path());

        let worktree = pool.create("worker/one", "HEAD").unwrap();
        std::fs::write(worktree.path.join("feature.txt"), "feature\n").unwrap();
        let diff = pool.diff(&worktree).unwrap();
        assert!(diff.contains("feature.txt"), "{diff}");
        assert!(!pool.diff_stat(&worktree).unwrap().is_empty());

        pool.commit_all(&worktree, "add feature").unwrap();
        pool.merge(&worktree, "main").unwrap();
        assert!(dir.path().join("feature.txt").exists());

        pool.release(&worktree, true).unwrap();
        assert!(!worktree.path.exists());
    }
}
