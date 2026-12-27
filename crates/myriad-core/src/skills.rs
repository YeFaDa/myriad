//! Progressive-disclosure skills (`SKILL.md` discovery and compact index).
//!
//! Skills live under `$MYRIAD_HOME/skills/<name>/SKILL.md` (global) and
//! `<workspace>/.myriad/skills/<name>/SKILL.md` (project override). Only a
//! compact index is injected into the static system prompt prefix; the full
//! `SKILL.md` body is loaded on demand with `Read`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One discovered skill entry shown in the compact index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

/// Discover skills from `$MYRIAD_HOME/skills` and `<workspace>/.myriad/skills`.
pub fn discover_skills(workspace: &Path) -> Vec<SkillSummary> {
    let global = crate::session::default_home().join("skills");
    let local = workspace.join(".myriad/skills");
    discover_skills_in(Some(&global), Some(&local))
}

/// Testable skill discovery over explicit global and workspace skill dirs.
/// Workspace entries override global entries with the same name.
pub fn discover_skills_in(
    global_dir: Option<&Path>,
    workspace_dir: Option<&Path>,
) -> Vec<SkillSummary> {
    let mut map: BTreeMap<String, SkillSummary> = BTreeMap::new();
    for dir in [global_dir, workspace_dir].into_iter().flatten() {
        scan_skills_dir(dir, &mut map);
    }
    map.into_values().collect()
}

fn scan_skills_dir(dir: &Path, out: &mut BTreeMap<String, SkillSummary>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_file = path.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&skill_file) else {
            continue;
        };
        let fallback_name = entry.file_name().to_string_lossy().into_owned();
        let (name, description) = parse_skill_header(&content, &fallback_name);
        out.insert(
            name.clone(),
            SkillSummary {
                name,
                description,
                path: skill_file,
            },
        );
    }
}

fn parse_skill_header(content: &str, fallback_name: &str) -> (String, String) {
    let mut name = fallback_name.to_string();
    let mut description = String::new();
    let mut body_start = 0usize;

    let normalized = content.trim_start_matches('\u{feff}');
    if let Some(rest) = normalized.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---")
    {
        let front = &rest[..end];
        for line in front.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("name:") {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    name = cleaned.to_string();
                }
            } else if let Some(val) = trimmed.strip_prefix("description:") {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    description = cleaned.to_string();
                }
            }
        }
        body_start = 4 + end + 4;
    }

    if description.is_empty() {
        let body = normalized.get(body_start..).unwrap_or(normalized);
        description = body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#') && *line != "---")
            .unwrap_or("Skill instructions")
            .to_string();
    }

    (name, clip_desc(&description, 160))
}

fn clip_desc(text: &str, max_chars: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let prefix: String = clean.chars().take(max_chars).collect();
        format!("{prefix}\u{2026}")
    }
}

/// Render a compact progressive-disclosure index for the cached system prefix.
pub fn format_skills_index(skills: &[SkillSummary]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Read the matching SKILL.md with `Read` before following a skill workflow.\n",
    );
    for skill in skills {
        out.push_str(&format!(
            "\n- `{}` ({}): {}",
            skill.name,
            skill.path.display(),
            skill.description
        ));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_skills_parses_frontmatter_and_overrides_by_workspace() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("global");
        let local = root.path().join("local");
        std::fs::create_dir_all(global.join("audit")).unwrap();
        std::fs::create_dir_all(global.join("docs")).unwrap();
        std::fs::create_dir_all(local.join("audit")).unwrap();

        std::fs::write(
            global.join("audit/SKILL.md"),
            "---\nname: audit\ndescription: Global audit guide\n---\n\nBody.\n",
        )
        .unwrap();
        std::fs::write(
            global.join("docs/SKILL.md"),
            "# Docs\n\nWrite crisp technical documentation.\n",
        )
        .unwrap();
        std::fs::write(
            local.join("audit/SKILL.md"),
            "---\nname: audit\ndescription: Project audit override\n---\n\nLocal.\n",
        )
        .unwrap();

        let skills = discover_skills_in(Some(&global), Some(&local));
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "audit");
        assert_eq!(skills[0].description, "Project audit override");
        assert_eq!(skills[1].name, "docs");
        assert_eq!(skills[1].description, "Write crisp technical documentation.");

        let index = format_skills_index(&skills).unwrap();
        assert!(index.contains("`audit`"));
        assert!(index.contains("Project audit override"));
        assert!(format_skills_index(&[]).is_none());
    }
}
