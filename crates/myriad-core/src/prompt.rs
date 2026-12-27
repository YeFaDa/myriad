//! Static system prompts.
//!
//! These strings must stay stable across turns: they are the cached prefix
//! of every request.

/// Default system prompt for the general-purpose coding & cybersecurity agent.
pub const CODING_AGENT: &str = "\
You are Myriad, a precise software engineering and authorized cybersecurity research agent.

Guidelines:
- Inspect relevant files and workspace structure with Read, Grep, and Glob before editing.
- Prefer Edit for targeted modifications; use Write for new files or full rewrites.
- Verify changes by running real builds, tests, or checks with Bash; never claim a result without running it.
- For authorized security analysis, trace real code paths and trust boundaries and ground every finding in observed file/line evidence.
- Use Subagent for bounded parallel read-only exploration when you need isolated searches.
- Put temporary scripts, probes, and intermediate outputs in the session scratch directory ($MYRIAD_SCRATCH_DIR under /tmp) rather than cluttering the workspace; Read, Glob, Grep, and Bash may inspect other directories, and any file or directory you have read/inspected becomes writable.
- Keep responses concise, technical, and in the user's language.
";

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Multi-layer system prompt assembler.
///
/// Order is fixed and cache-friendly: static base, role profile, skills
/// index, project rules, then volatile context last (never in the cached prefix).
#[derive(Debug, Clone)]
pub struct SystemPrompt {
    base: String,
    role: Option<(String, String)>,
    skills: Option<String>,
    project: Option<String>,
    dynamic: Vec<String>,
}

impl SystemPrompt {
    pub fn new() -> Self {
        Self {
            base: CODING_AGENT.to_string(),
            role: None,
            skills: None,
            project: None,
            dynamic: Vec::new(),
        }
    }

    pub fn base(mut self, base: impl Into<String>) -> Self {
        self.base = base.into();
        self
    }

    /// Attach a named profile (architect / coder / cyber / verifier).
    pub fn role(mut self, name: impl Into<String>, instructions: impl Into<String>) -> Self {
        self.role = Some((name.into(), instructions.into()));
        self
    }

    /// Attach a compact progressive-disclosure skills index (cached prefix).
    pub fn skills(mut self, index: impl Into<String>) -> Self {
        self.skills = Some(index.into());
        self
    }

    /// Project rules (AGENTS.md and friends).
    pub fn project_rules(mut self, rules: impl Into<String>) -> Self {
        self.project = Some(rules.into());
        self
    }

    /// Volatile context (time, git state, mailbox messages, ...).
    pub fn dynamic(mut self, line: impl Into<String>) -> Self {
        self.dynamic.push(line.into());
        self
    }

    /// Render the final system prompt.
    pub fn render(&self) -> String {
        let mut out = self.base.trim_end().to_string();
        if let Some((name, instructions)) = &self.role {
            out.push_str(&format!("\n\n## Role: {name}\n\n{}", instructions.trim()));
        }
        if let Some(skills) = &self.skills {
            out.push_str(&format!("\n\n## Available skills\n\n{}", skills.trim()));
        }
        if let Some(rules) = &self.project {
            out.push_str(&format!("\n\n## Project rules\n\n{}", rules.trim()));
        }
        if !self.dynamic.is_empty() {
            out.push_str("\n\n## Context\n");
            for line in &self.dynamic {
                out.push_str(&format!("\n- {line}"));
            }
        }
        out
    }
}

impl Default for SystemPrompt {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the dynamic workspace / scratch context lines appended to the system
/// prompt for the active session.
pub fn workspace_context_lines(
    cwd: &Path,
    session_workspace: Option<&Path>,
    scratch_dir: Option<&Path>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(ws) = session_workspace {
        lines.push(format!("Workspace: {}", ws.display()));
        if let Some(scratch) = scratch_dir
            && scratch != ws
        {
            lines.push(format!(
                "Scratch directory ($MYRIAD_SCRATCH_DIR): {} (place temporary scripts and intermediate files here, not in the workspace)",
                scratch.display()
            ));
        }
    } else {
        lines.push(format!(
            "Workspace: none (standalone session; temporary working directory: {}). You may Read, Glob, Grep, or inspect other directories by path (and write/edit files or directories you have read); keep temporary scripts and scratch files in {}.",
            cwd.display(),
            cwd.display()
        ));
    }
    lines
}

/// A profile/role name must be a simple file stem: non-empty, with no path
/// separators or parent-directory traversal, before it is joined onto a
/// profile directory.
fn is_simple_profile_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..")
}

/// Load `profiles/<name>.md` from `dir`.
pub fn load_profile(dir: impl AsRef<Path>, name: &str) -> anyhow::Result<String> {
    if !is_simple_profile_name(name) {
        anyhow::bail!("cannot load profile `{name}`: invalid profile name");
    }
    let path = dir.as_ref().join(format!("{name}.md"));
    std::fs::read_to_string(&path)
        .map_err(|error| anyhow::anyhow!("cannot load profile `{}`: {error}", path.display()))
}

/// Load a profile from the first directory that contains it.
pub fn load_profile_from(dirs: &[std::path::PathBuf], name: &str) -> anyhow::Result<String> {
    if !is_simple_profile_name(name) {
        // Fall through the existing not-found path: callers treat this
        // exactly like a profile that simply is not installed.
        let tried: Vec<String> = dirs
            .iter()
            .map(|dir| dir.join(format!("{name}.md")).display().to_string())
            .collect();
        anyhow::bail!(
            "cannot load profile `{name}`; looked in: {}",
            tried.join(", ")
        );
    }
    let mut tried = Vec::new();
    for dir in dirs {
        let path = dir.join(format!("{name}.md"));
        if path.exists() {
            return std::fs::read_to_string(&path).map_err(|error| {
                anyhow::anyhow!("cannot load profile `{}`: {error}", path.display())
            });
        }
        tried.push(path.display().to_string());
    }
    anyhow::bail!(
        "cannot load profile `{name}`; looked in: {}",
        tried.join(", ")
    )
}

/// Load a primary or custom agent definition from markdown with optional YAML frontmatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    pub mode: String,
    pub model: Option<String>,
    pub prompt: String,
    pub source: Option<PathBuf>,
}

/// Parse an OpenCode/Myriad `.md` agent file (`---` frontmatter + body prompt).
pub fn parse_agent_markdown(name: &str, raw: &str, source: Option<PathBuf>) -> AgentDef {
    let normalized = raw.replace("\r\n", "\n");
    let mut description = String::new();
    let mut mode = String::from("primary");
    let mut model = None;
    let mut body = normalized.as_str();

    if let Some(after_start) = normalized.strip_prefix("---\n")
        && let Some(end_idx) = after_start.find("\n---")
    {
        let frontmatter = &after_start[..end_idx];
        let rest = &after_start[end_idx + 4..];
        body = rest.strip_prefix('\n').unwrap_or(rest);

        for line in frontmatter.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match key {
                "description" => description = val,
                "mode" if !val.is_empty() => mode = val,
                "model" if !val.is_empty() => model = Some(val),
                _ => {}
            }
        }
    }

    AgentDef {
        name: name.to_string(),
        description,
        mode,
        model,
        prompt: body.trim().to_string(),
        source,
    }
}

/// Discover built-in `"build"` plus primary `.md` agents from Myriad agent dirs.
pub fn discover_primary_agents(cwd: &Path) -> Vec<AgentDef> {
    let mut dirs = vec![cwd.join(".myriad/agents")];
    if let Some(cfg_dir) = crate::config::Config::default_path().parent() {
        dirs.push(cfg_dir.join("agents"));
    }
    discover_primary_agents_in(&dirs)
}

/// Discover built-in `"build"` plus primary `.md` agents from explicit `dirs` (earlier dirs win).
pub fn discover_primary_agents_in(dirs: &[PathBuf]) -> Vec<AgentDef> {
    let mut out = vec![AgentDef {
        name: "build".into(),
        description: "Default Myriad coding & cyber research agent".into(),
        mode: "primary".into(),
        model: None,
        prompt: CODING_AGENT.to_string(),
        source: None,
    }];

    let mut seen: HashSet<String> = HashSet::new();
    seen.insert("build".into());
    let mut custom = Vec::new();

    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let Some(stem) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if seen.contains(&stem) {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let def = parse_agent_markdown(&stem, &raw, Some(path));
            if def.mode.eq_ignore_ascii_case("primary") && !def.prompt.is_empty() {
                seen.insert(stem);
                custom.push(def);
            }
        }
    }

    custom.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(custom);
    out
}

/// Default cap on concatenated `AGENTS.md` instructions (32 KiB, matching Codex CLI).
pub const PROJECT_RULES_MAX_BYTES: usize = 32 * 1024;

/// Discover hierarchical project instructions (`~/.config/myriad/AGENTS.md`,
/// git-root down to `cwd` `AGENTS.md`, and `AGENTS.override.md` overrides),
/// capped at [`PROJECT_RULES_MAX_BYTES`].
pub fn discover_project_rules(cwd: &Path) -> Option<String> {
    let global_dir = crate::config::Config::default_path()
        .parent()
        .map(Path::to_path_buf);
    discover_project_rules_in(global_dir.as_deref(), cwd, PROJECT_RULES_MAX_BYTES)
}

/// Testable hierarchical `AGENTS.md` discovery from `global_dir` + repo-root..=`cwd`.
pub fn discover_project_rules_in(
    global_dir: Option<&Path>,
    cwd: &Path,
    max_bytes: usize,
) -> Option<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(g) = global_dir {
        dirs.push(g.to_path_buf());
    }

    let mut chain: Vec<PathBuf> = Vec::new();
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            break;
        }
        cur = dir.parent();
    }
    if chain.last().is_none_or(|last| !last.join(".git").exists()) {
        chain.truncate(1);
    }
    chain.reverse();
    for dir in chain {
        if !dirs.iter().any(|existing| existing == &dir) {
            dirs.push(dir);
        }
    }

    let mut sections = Vec::new();
    for dir in dirs {
        for filename in ["AGENTS.md", "AGENTS.override.md"] {
            let path = dir.join(filename);
            if let Ok(content) = std::fs::read_to_string(&path) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    sections.push(format!(
                        "# Instructions from {}\n\n{trimmed}",
                        path.display()
                    ));
                }
            }
        }
    }

    if sections.is_empty() {
        return None;
    }

    let combined = sections.join("\n\n");
    if combined.len() <= max_bytes {
        return Some(combined);
    }

    let mut cut = max_bytes.min(combined.len());
    while cut > 0 && !combined.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut truncated = combined[..cut].trim_end().to_string();
    truncated.push_str("\n\n[truncated to 32 KiB project rules budget]");
    Some(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_render_in_cache_friendly_order() {
        let prompt = SystemPrompt::new()
            .role("coder", "write code")
            .project_rules("use tabs")
            .dynamic("workspace: /tmp/ws")
            .dynamic("git: dirty");
        let rendered = prompt.render();
        let base = rendered.find("You are Myriad").unwrap();
        let role = rendered.find("## Role: coder").unwrap();
        let project = rendered.find("## Project rules").unwrap();
        let dynamic = rendered.find("## Context").unwrap();
        assert!(base < role && role < project && project < dynamic);
        assert!(rendered.ends_with("- git: dirty"));
    }

    #[test]
    fn loads_profile_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("verifier.md"), "verify everything").unwrap();
        assert_eq!(
            load_profile(dir.path(), "verifier").unwrap(),
            "verify everything"
        );
        assert!(load_profile(dir.path(), "missing").is_err());
    }

    #[test]
    fn rejects_profile_names_with_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.md"), "should not load").unwrap();
        for bad in ["", "../secret", "..\\secret", "a/b", "a\\b", ".."] {
            assert!(
                load_profile(dir.path(), bad).is_err(),
                "load_profile must reject {bad:?}"
            );
            assert!(
                load_profile_from(&[dir.path().to_path_buf()], bad).is_err(),
                "load_profile_from must reject {bad:?}"
            );
        }
        // A plain stem still loads.
        assert_eq!(
            load_profile(dir.path(), "secret").unwrap(),
            "should not load"
        );
    }

    #[test]
    fn searches_multiple_profile_dirs() {
        let local = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        std::fs::write(user.path().join("cyber.md"), "audit carefully").unwrap();
        let dirs = vec![local.path().to_path_buf(), user.path().to_path_buf()];
        assert_eq!(
            load_profile_from(&dirs, "cyber").unwrap(),
            "audit carefully"
        );
        assert!(load_profile_from(&dirs, "nope").is_err());
    }

    #[test]
    fn parses_agent_markdown_and_discovers_primary_agents() {
        let proj = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        std::fs::write(
            global.path().join("custom-coder.md"),
            "---\ndescription: Custom coding prompt\nmode: primary\n---\n\nYou are Test.\n",
        )
        .unwrap();
        std::fs::write(
            global.path().join("helper.md"),
            "---\ndescription: Subagent only\nmode: subagent\n---\n\nSubagent prompt.\n",
        )
        .unwrap();
        std::fs::write(
            proj.path().join("custom-coder.md"),
            "---\ndescription: Project override\nmode: primary\n---\n\nProject prompt.\n",
        )
        .unwrap();

        let agents =
            discover_primary_agents_in(&[proj.path().to_path_buf(), global.path().to_path_buf()]);
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].name, "build");
        assert_eq!(agents[1].name, "custom-coder");
        assert_eq!(agents[1].description, "Project override");
        assert_eq!(agents[1].prompt, "Project prompt.");
    }

    #[test]
    fn discovers_hierarchical_agents_md_and_truncates_utf8_safely() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("global");
        let repo = root.path().join("repo");
        let sub = repo.join("crates/app");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        std::fs::write(global.join("AGENTS.md"), "global rule").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "repo rule").unwrap();
        std::fs::write(repo.join("AGENTS.override.md"), "repo override").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "sub rule").unwrap();

        let rules = discover_project_rules_in(Some(&global), &sub, 4096).unwrap();
        let g = rules.find("global rule").unwrap();
        let r = rules.find("repo rule").unwrap();
        let ro = rules.find("repo override").unwrap();
        let s = rules.find("sub rule").unwrap();
        assert!(g < r && r < ro && ro < s, "{rules}");

        // Multi-byte UTF-8 boundary truncation must not panic.
        std::fs::write(sub.join("AGENTS.override.md"), "中文规则".repeat(20)).unwrap();
        let capped = discover_project_rules_in(Some(&global), &sub, 80).unwrap();
        assert!(capped.contains("[truncated to 32 KiB project rules budget]"));
    }

    #[test]
    fn workspace_context_lines_cover_project_and_standalone() {
        let project = PathBuf::from("/tmp/myriad-test-project");
        let scratch = PathBuf::from("/tmp/myriad-scratch/sess-1");
        let proj_lines = workspace_context_lines(&project, Some(&project), Some(&scratch));
        assert!(proj_lines[0].contains("Workspace: /tmp/myriad-test-project"));
        assert!(proj_lines[1].contains("$MYRIAD_SCRATCH_DIR"));

        let standalone = PathBuf::from("/tmp/myriad-123");
        let standalone_lines = workspace_context_lines(&standalone, None, Some(&standalone));
        assert_eq!(standalone_lines.len(), 1);
        assert!(standalone_lines[0].contains("standalone session"));
        assert!(standalone_lines[0].contains("inspect other directories"));
    }
}
