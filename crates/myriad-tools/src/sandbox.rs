//! OS sandbox policy for tool execution.
//!
//! On Linux the policy is enforced with Landlock in the child process right
//! before `exec` (same approach as openai/codex `linux-sandbox`): read access
//! is granted to the whole filesystem, write access only to the configured
//! roots (plus `/dev/null`).

use std::path::PathBuf;
use std::process::Command;

/// What a sandboxed command may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    /// Reads everywhere, no writes (except `/dev/null`).
    ReadOnly,
    /// Reads everywhere, writes under the workspace root.
    WorkspaceWrite,
}

/// Sandbox configuration attached to a tool context.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub writable_roots: Vec<PathBuf>,
}

impl SandboxPolicy {
    pub fn read_only() -> Self {
        Self {
            mode: SandboxMode::ReadOnly,
            writable_roots: Vec::new(),
        }
    }

    pub fn workspace_write(root: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::WorkspaceWrite,
            writable_roots: vec![root.into()],
        }
    }

    /// Register the policy on a child process (runs between fork and exec).
    pub fn apply_to(&self, command: &mut Command) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let policy = self.clone();
            // SAFETY: the child only builds and applies a Landlock ruleset
            // before exec; failure is reported as an io::Error.
            unsafe {
                command.pre_exec(move || {
                    policy
                        .apply_landlock()
                        .map_err(|error| std::io::Error::other(error.to_string()))
                });
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn apply_landlock(&self) -> anyhow::Result<()> {
        use landlock::{
            ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr,
            RulesetCreatedAttr, RulesetStatus,
        };

        let abi = ABI::V5;
        let access_rw = AccessFs::from_all(abi);
        let access_ro = AccessFs::from_read(abi);

        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(access_rw)?
            .create()?
            .add_rules(landlock::path_beneath_rules(&["/"], access_ro))?
            .add_rules(landlock::path_beneath_rules(&["/dev/null"], access_rw))?
            .no_new_privs(true);
        let existing_roots: Vec<PathBuf> = self
            .writable_roots
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();
        if !existing_roots.is_empty() {
            ruleset = ruleset.add_rules(landlock::path_beneath_rules(
                &existing_roots,
                access_rw,
            ))?;
        }
        let status = ruleset.restrict_self()?;
        anyhow::ensure!(
            status.ruleset != RulesetStatus::NotEnforced,
            "Landlock is not enforced by this kernel"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn run(policy: &SandboxPolicy, dir: &std::path::Path, script: &str) -> std::process::Output {
        let mut command = Command::new("bash");
        command.arg("-c").arg(script).current_dir(dir);
        policy.apply_to(&mut command).unwrap();
        command.output().unwrap()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn read_only_blocks_writes_but_allows_reads() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("existing.txt");
        std::fs::write(&file, "hello").unwrap();
        let policy = SandboxPolicy::read_only();

        let read = run(&policy, dir.path(), &format!("cat {}", file.display()));
        assert!(
            read.status.success(),
            "{}",
            String::from_utf8_lossy(&read.stderr)
        );

        let write = run(
            &policy,
            dir.path(),
            &format!("echo x > {}/blocked.txt", dir.path().display()),
        );
        assert!(!write.status.success(), "write must be denied");
        assert!(!dir.path().join("blocked.txt").exists());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn workspace_write_allows_root_only() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::workspace_write(workspace.path());

        let inside = run(
            &policy,
            workspace.path(),
            &format!("echo x > {}/allowed.txt", workspace.path().display()),
        );
        assert!(
            inside.status.success(),
            "{}",
            String::from_utf8_lossy(&inside.stderr)
        );
        assert!(workspace.path().join("allowed.txt").exists());

        let escaped = run(
            &policy,
            workspace.path(),
            &format!("echo x > {}/denied.txt", outside.path().display()),
        );
        assert!(
            !escaped.status.success(),
            "write outside root must be denied"
        );
        assert!(!outside.path().join("denied.txt").exists());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn workspace_write_allows_additional_read_file_without_unlocking_siblings() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let allowed_file = outside.path().join("allowed.txt");
        let locked_file = outside.path().join("locked.txt");
        std::fs::write(&allowed_file, "before\n").unwrap();
        std::fs::write(&locked_file, "secret\n").unwrap();

        let mut policy = SandboxPolicy::workspace_write(workspace.path());
        policy.writable_roots.push(allowed_file.clone());

        let write_allowed = run(
            &policy,
            workspace.path(),
            &format!("echo after > {}", allowed_file.display()),
        );
        assert!(
            write_allowed.status.success(),
            "{}",
            String::from_utf8_lossy(&write_allowed.stderr)
        );
        assert_eq!(std::fs::read_to_string(&allowed_file).unwrap(), "after\n");

        let write_locked = run(
            &policy,
            workspace.path(),
            &format!("echo hacked > {}", locked_file.display()),
        );
        assert!(
            !write_locked.status.success(),
            "sibling outside file must stay locked"
        );
        assert_eq!(std::fs::read_to_string(&locked_file).unwrap(), "secret\n");
    }
}
