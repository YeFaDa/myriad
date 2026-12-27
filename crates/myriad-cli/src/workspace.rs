//! Workspace resolution helpers for CLI, TUI, Web, and REPL entry points.

use std::path::PathBuf;

/// Resolve the tool workspace and the workspace recorded in session metadata.
///
/// TUI supplies the launch directory by default (including `~`, which is
/// treated like any other workspace). Unscoped Web/REPL sessions run in a
/// temporary `/tmp` scratch directory with `session_workspace = None`.
pub(crate) fn resolve_workspace(explicit: Option<PathBuf>) -> (PathBuf, Option<PathBuf>) {
    match explicit {
        Some(path) => {
            let path = expand_home_path(path);
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            (canonical.clone(), Some(canonical))
        }
        None => (myriad_core::session::ephemeral_workspace(), None),
    }
}

pub(crate) fn expand_home_path(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| (raw == "~").then_some(""))
    else {
        return path;
    };
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(rest))
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::resolve_workspace;

    #[test]
    fn resolve_workspace_treats_home_like_any_workspace() {
        let (ephemeral_cwd, ephemeral_ws) = resolve_workspace(None);
        assert!(myriad_core::agent::is_ephemeral_workspace(&ephemeral_cwd));
        assert!(ephemeral_ws.is_none());

        let project = std::env::temp_dir().join(format!("myriad-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        let (proj_cwd, proj_ws) = resolve_workspace(Some(project.clone()));
        let expected = project.canonicalize().unwrap();
        assert_eq!(proj_cwd, expected);
        assert_eq!(proj_ws.as_deref(), Some(expected.as_path()));
        let _ = std::fs::remove_dir_all(&project);

        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home_path = std::path::PathBuf::from(home);
            let canonical_home = home_path.canonicalize().unwrap_or(home_path);
            let (home_cwd, home_ws) = resolve_workspace(Some(canonical_home.clone()));
            assert_eq!(home_cwd, canonical_home);
            assert_eq!(home_ws.as_deref(), Some(canonical_home.as_path()));
        }
    }
}
