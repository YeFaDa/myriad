//! Outcome-based verifier gate.
//!
//! A worker is never trusted to claim completion: the gate inspects the real
//! diff and the exit codes of build/test/lint commands.

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

/// One command to run in the worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckSpec {
    pub name: String,
    pub command: String,
}

impl CheckSpec {
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            command: command.into(),
        }
    }
}

/// Result of one check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    pub output: String,
}

/// Full gate result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReport {
    pub diff_stat: String,
    pub diff_non_empty: bool,
    pub checks: Vec<CheckResult>,
}

impl VerificationReport {
    /// Passes only with a real diff and every check green.
    pub fn passed(&self) -> bool {
        self.diff_non_empty
            && !self.checks.is_empty()
            && self.checks.iter().all(|check| check.passed)
    }
}

/// Runs the gate in a directory.
#[derive(Debug, Clone, Default)]
pub struct Verifier {
    pub checks: Vec<CheckSpec>,
}

impl Verifier {
    pub fn new(checks: Vec<CheckSpec>) -> Self {
        Self { checks }
    }

    /// Run every check and inspect the diff of `dir`.
    pub fn verify(&self, dir: &Path, require_diff: bool) -> VerificationReport {
        let diff_stat = git(dir, &["diff", "--stat", "HEAD"]).unwrap_or_default();
        // `git diff` misses untracked files; status catches them.
        let status = git(dir, &["status", "--porcelain"]).unwrap_or_default();
        let diff_non_empty = !diff_stat.trim().is_empty() || !status.trim().is_empty();
        let checks = self
            .checks
            .iter()
            .map(|spec| {
                let output = Command::new("bash")
                    .arg("-c")
                    .arg(&spec.command)
                    .current_dir(dir)
                    .output();
                match output {
                    Ok(output) => CheckResult {
                        name: spec.name.clone(),
                        passed: output.status.success(),
                        output: format!(
                            "{}{}",
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        ),
                    },
                    Err(error) => CheckResult {
                        name: spec.name.clone(),
                        passed: false,
                        output: error.to_string(),
                    },
                }
            })
            .collect();
        VerificationReport {
            diff_stat,
            diff_non_empty: diff_non_empty || !require_diff,
            checks,
        }
    }

    /// Convenience for a git worktree.
    pub fn verify_worktree(&self, dir: &Path) -> VerificationReport {
        self.verify(dir, true)
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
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
        assert!(status.success());
    }

    #[test]
    fn gate_requires_diff_and_green_checks() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "base"]);

        let verifier = Verifier::new(vec![
            CheckSpec::new("ok", "true"),
            CheckSpec::new("bad", "false"),
        ]);
        let report = verifier.verify_worktree(dir.path());
        assert!(!report.passed(), "no diff yet");
        assert!(!report.checks[1].passed);

        std::fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
        let report = verifier.verify_worktree(dir.path());
        assert!(report.diff_non_empty);
        assert!(!report.passed(), "one check fails");

        let green = Verifier::new(vec![CheckSpec::new("ok", "true")]);
        assert!(green.verify_worktree(dir.path()).passed());
    }
}
