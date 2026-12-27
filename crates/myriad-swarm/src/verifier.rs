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
#[derive(Debug, Clone)]
pub struct Verifier {
    pub checks: Vec<CheckSpec>,
    pub timeout_secs: u64,
}

impl Default for Verifier {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            timeout_secs: 300,
        }
    }
}

impl Verifier {
    pub fn new(checks: Vec<CheckSpec>) -> Self {
        Self {
            checks,
            timeout_secs: 300,
        }
    }

    pub fn from_config(
        repo: &Path,
        configured_checks: &[String],
        configured_timeout_secs: Option<u64>,
    ) -> Self {
        let mut checks = vec![CheckSpec::new("diff-check", "git diff --check HEAD")];
        if let Ok(raw) = std::env::var("MYRIAD_VERIFY_CHECKS")
            && raw.split(',').any(|s| !s.trim().is_empty())
        {
            checks.extend(
                raw.split(',')
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(|c| CheckSpec::new(c, c)),
            );
        } else if configured_checks.iter().any(|s| !s.trim().is_empty()) {
            checks.extend(
                configured_checks
                    .iter()
                    .map(|s| s.trim())
                    .filter(|c| !c.is_empty())
                    .map(|c| CheckSpec::new(c, c)),
            );
        } else if repo.join("Cargo.toml").is_file() {
            checks.push(CheckSpec::new("workspace", "cargo test --workspace"));
        }
        let timeout_secs = std::env::var("MYRIAD_VERIFY_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&t| t > 0)
            .or_else(|| configured_timeout_secs.filter(|&t| t > 0))
            .unwrap_or(300);
        Self {
            checks,
            timeout_secs,
        }
    }

    pub fn configured(repo: &Path) -> Self {
        Self::from_config(repo, &[], None)
    }

    pub fn verify(&self, dir: &Path, require_diff: bool) -> VerificationReport {
        self.run(
            dir,
            require_diff,
            &std::sync::atomic::AtomicBool::new(false),
        )
    }

    pub(crate) fn run(
        &self,
        dir: &Path,
        require_diff: bool,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> VerificationReport {
        let stat = git(dir, &["diff", "--stat", "HEAD"]);
        let status = git(dir, &["status", "--porcelain"]);
        let valid = stat.is_some() && status.is_some();
        let diff_non_empty =
            valid && (!require_diff || status.is_some_and(|v| !v.trim().is_empty()));
        let timeout = std::env::var("MYRIAD_VERIFY_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&t| t > 0)
            .unwrap_or(if self.timeout_secs > 0 {
                self.timeout_secs
            } else {
                300
            });
        let mut checks = vec![];
        for spec in &self.checks {
            if cancel.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let (passed, output) = run_check(dir, &spec.command, timeout, cancel)
                .unwrap_or_else(|e| (false, e.to_string()));
            checks.push(CheckResult {
                name: spec.name.clone(),
                passed,
                output,
            });
        }
        VerificationReport {
            diff_stat: stat.unwrap_or_default(),
            diff_non_empty: diff_non_empty && checks.len() == self.checks.len(),
            checks,
        }
    }

    /// Convenience for a git worktree.
    pub fn verify_worktree(&self, dir: &Path) -> VerificationReport {
        self.verify(dir, true)
    }
}

// Runs on the blocking pool. File-backed output avoids pipe deadlocks and
// bounds the bytes copied into the report, including for verbose builds.
fn run_check(
    dir: &Path,
    command: &str,
    seconds: u64,
    cancel: &std::sync::atomic::AtomicBool,
) -> std::io::Result<(bool, String)> {
    use std::io::{Read, Seek, SeekFrom};
    use std::time::{Duration, Instant};
    let mut log = tempfile::tempfile()?;
    let mut cmd = Command::new("bash");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .spawn()?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            log.seek(SeekFrom::Start(log.metadata()?.len().saturating_sub(32768)))?;
            let mut buf = vec![];
            log.take(32768).read_to_end(&mut buf)?;
            return Ok((status.success(), String::from_utf8_lossy(&buf).into_owned()));
        }
        let stopped = cancel.load(std::sync::atomic::Ordering::Acquire);
        if stopped || started.elapsed() >= Duration::from_secs(seconds) {
            // SAFETY: the live child was placed in its own process group above.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok((
                false,
                if stopped {
                    "cancelled"
                } else {
                    "verification timed out"
                }
                .into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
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
    #[test]
    fn from_config_uses_configured_checks_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let verifier = Verifier::from_config(
            dir.path(),
            &["cargo fmt --check".into(), "cargo test".into()],
            Some(600),
        );
        assert_eq!(verifier.timeout_secs, 600);
        let names: Vec<_> = verifier.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["diff-check", "cargo fmt --check", "cargo test"]);
    }
}

#[test]
fn timeout_and_bounded_log() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let (ok, msg) = run_check(dir.path(), "sleep 10", 0, &cancel).unwrap();
    assert!(!ok && msg.contains("timed out"));
    let (ok, msg) = run_check(dir.path(), "printf '%040000d' 0", 5, &cancel).unwrap();
    assert!(ok);
    assert_eq!(msg.len(), 32768);
}
