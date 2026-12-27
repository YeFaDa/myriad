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
        let root = Self::root_for(&repo);
        Self { repo, root }
    }

    pub fn root_for(repo: &Path) -> PathBuf {
        let path = repo.canonicalize().unwrap_or_else(|_| repo.to_owned());
        myriad_core::session::default_home()
            .join("worktrees")
            .join(format!(
                "{:016x}",
                path_hash(path.as_os_str().as_encoded_bytes())
            ))
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Create `branch` in a fresh worktree based on `base` (e.g. `HEAD`).
    pub fn create(&self, branch: &str, base: &str) -> anyhow::Result<Worktree> {
        std::fs::create_dir_all(&self.root)?;
        let path = self.root.join(sanitize(branch));
        let path_str = path
            .to_str()
            .with_context(|| format!("worktree path `{}` is not valid UTF-8", path.display()))?;
        anyhow::ensure!(
            !path.exists(),
            "worktree already exists: {}",
            path.display()
        );
        self.git_in(
            &self.repo,
            &["worktree", "add", "-b", branch, path_str, base],
        )
        .with_context(|| format!("creating worktree `{branch}`"))?;
        Ok(Worktree {
            path,
            branch: branch.to_string(),
        })
    }

    pub(crate) fn recover(&self, path: &Path) -> anyhow::Result<Worktree> {
        let path = path.canonicalize()?;
        anyhow::ensure!(
            path.parent() == Some(self.root.canonicalize()?.as_path()),
            "unexpected worktree location"
        );
        let common = |dir: &Path| {
            self.git_in(
                dir,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
        };
        anyhow::ensure!(
            common(&path)? == common(&self.repo)?,
            "worktree belongs to another repository"
        );
        let branch = self
            .git_in(&path, &["symbolic-ref", "--short", "HEAD"])?
            .trim()
            .to_owned();
        anyhow::ensure!(
            self.root.join(sanitize(&branch)).canonicalize()? == path,
            "worker branch changed"
        );
        Ok(Worktree { branch, path })
    }

    /// Candidate diff, including commits made by prior checks.
    pub fn diff(&self, worktree: &Worktree) -> anyhow::Result<String> {
        // Record intent-to-add so brand-new files appear in the diff.
        self.git_in(&worktree.path, &["add", "-N", "-A"])?;
        let base = self.git_in(
            &worktree.path,
            &[
                "merge-base",
                "HEAD",
                self.git_in(&self.repo, &["rev-parse", "HEAD"])?.trim(),
            ],
        )?;
        self.git_in(&worktree.path, &["diff", base.trim()])
    }

    /// Short diff stat, used by the verifier gate.
    pub fn diff_stat(&self, worktree: &Worktree) -> anyhow::Result<String> {
        self.git_in(&worktree.path, &["add", "-N", "-A"])?;
        self.git_in(&worktree.path, &["diff", "--stat", "HEAD"])
    }

    /// Build an isolated merge against the exact target tip. The index of
    /// this checkout includes new files and is frozen before running checks.
    pub(crate) fn integrate(
        &self,
        worker: &Worktree,
        target: &str,
        verifier: &crate::Verifier,
        cancel: &std::sync::atomic::AtomicBool,
        publish: bool,
    ) -> anyhow::Result<crate::VerificationReport> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("merge.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let tip = || -> anyhow::Result<String> {
            anyhow::ensure!(
                self.git_in(&self.repo, &["symbolic-ref", "--short", "HEAD"])?
                    .trim()
                    == target,
                "check out target branch {target} before verifying"
            );
            Ok(self
                .git_in(&self.repo, &["rev-parse", "HEAD"])?
                .trim()
                .to_owned())
        };
        let base = tip()?;
        anyhow::ensure!(
            !cancel.load(std::sync::atomic::Ordering::Acquire),
            "verification cancelled"
        );
        if !self
            .git_in(&worker.path, &["status", "--porcelain"])?
            .trim()
            .is_empty()
        {
            self.commit_all(worker, "Myriad worker candidate")?;
        }
        let candidate = self.git_in(&worker.path, &["rev-parse", "HEAD"])?;
        let tmp = tempfile::tempdir_in(&self.root)?;
        let dir = tmp.path().join("integration");
        let path = dir.to_str().context("invalid integration path")?;
        self.git_in(&self.repo, &["worktree", "add", "--detach", path, &base])?;
        let result = (|| {
            let git = |args: &[&str]| self.git_in(&dir, args);
            git(&["merge", "--no-ff", "--no-commit", candidate.trim()])?;
            let tree = git(&["write-tree"])?;
            let report = verifier.run(&dir, true, cancel);
            if report.passed() {
                anyhow::ensure!(
                    git(&["write-tree"])? == tree && git(&["diff", "--name-only"])?.is_empty(),
                    "checks changed integration files"
                );
                if !publish {
                    return Ok(report);
                }
                git(&["commit", "-m", &format!("merge {}", worker.branch)])?;
                anyhow::ensure!(
                    git(&["rev-parse", "HEAD^{tree}"])? == tree,
                    "commit changed verified tree"
                );
                let sha = git(&["rev-parse", "HEAD"])?;
                anyhow::ensure!(
                    tip()? == base
                        && self
                            .git_in(
                                &self.repo,
                                &["status", "--porcelain", "--untracked-files=no"]
                            )?
                            .is_empty(),
                    "target moved or dirty"
                );
                anyhow::ensure!(
                    !cancel.load(std::sync::atomic::Ordering::Acquire),
                    "verification cancelled"
                );
                self.git_in(&self.repo, &["merge", "--ff-only", sha.trim()])?;
            }
            Ok(report)
        })();
        let _ = self.git_in(&self.repo, &["worktree", "remove", "--force", path]);
        result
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
        let path = worktree
            .path
            .to_str()
            .with_context(|| {
                format!(
                    "worktree path `{}` is not valid UTF-8",
                    worktree.path.display()
                )
            })?
            .to_string();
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

fn sanitize(branch: &str) -> String {
    // Flatten separators for the filesystem, then suffix a short FNV-1a
    // hash of the *original* branch: the flattening alone is many-to-one
    // (`worker/a/b` and `worker/a-b` collide), and a collision would make
    // the second create force-delete the first worker's live worktree.
    let mut out: String = branch
        .chars()
        .map(|c| if c == '/' { '-' } else { c })
        .collect();
    out.push_str(&format!("-{:08x}", path_hash(branch.as_bytes()) as u32));
    out
}

fn path_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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
        assert!(
            worktree
                .path
                .starts_with(myriad_core::session::default_home())
        );
        assert!(!dir.path().join(".myriad").exists());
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
