//! Explicit, project-scoped memories. The caller decides when the user has
//! requested a write or deletion. Only the cleaned index is intended for recall.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use ring::digest::{SHA256, digest};

const INDEX: &str = "MEMORY.md";
const MAX_LINES: usize = 200;
const MAX_CHARS: usize = 25_000;
const PENDING: &str = ".memory.pending";
const NEXT_INDEX: &str = ".memory.index.tmp";
const NEXT_FACT: &str = ".memory.fact.tmp";

#[derive(Clone, Debug)]
pub struct ProjectMemory {
    home: PathBuf,
    dir: PathBuf,
}

impl ProjectMemory {
    /// `home` is Myriad's storage root (normally `~/.myriad`). Like path.resolve,
    /// workspace identity is lexical and does not depend on the path existing.
    pub fn new(home: &Path, workspace: &Path) -> Self {
        let absolute = std::path::absolute(workspace).unwrap_or_else(|_| workspace.to_owned());
        let mut normalized = PathBuf::new();
        for part in absolute.components() {
            match part {
                Component::CurDir => (),
                Component::ParentDir => {
                    normalized.pop();
                }
                _ => normalized.push(part),
            }
        }
        let basename = normalized.file_name().unwrap_or_default().to_string_lossy();
        let mut slug = basename
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-'))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .trim_matches('-')
            .to_owned();
        slug.truncate(48);
        if slug.is_empty() {
            slug.push_str("project");
        }
        #[cfg(windows)]
        let normalized = PathBuf::from(normalized.to_string_lossy().to_lowercase());
        let hash = digest(&SHA256, normalized.as_os_str().as_encoded_bytes());
        let suffix: String = hash.as_ref()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let dir = home
            .join("memories/projects")
            .join(format!("{slug}-{suffix}"))
            .join("memory");
        Self {
            home: home.to_owned(),
            dir,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The display limits never apply to the on-disk read/modify/write cycle.
    pub fn index(&self) -> Result<String> {
        let _lock = self.lock()?;
        let raw = self.raw_index()?;
        let mut visible = String::new();
        scan_index(&raw, |part, text| {
            if part != Part::Hidden {
                visible.push_str(text);
            }
        });
        Ok(limit_index(visible.trim()))
    }

    /// Return one complete Markdown file, including its frontmatter.
    pub fn read(&self, name: &str) -> Result<String> {
        let name = fact_name(name)?;
        let _lock = self.lock()?;
        let path = self.dir.join(format!("{name}.md"));
        ensure!(regular_file(&path)?, "memory {name} not found");
        Ok(fs::read_to_string(path)?)
    }

    pub fn write(&self, name: &str, kind: &str, description: &str, body: &str) -> Result<()> {
        self.save(name, kind, description, body, false)
    }

    pub(crate) fn insert_if_absent(
        &self,
        name: &str,
        kind: &str,
        description: &str,
        body: &str,
    ) -> Result<()> {
        self.save(name, kind, description, body, true)
    }

    fn save(
        &self,
        name: &str,
        kind: &str,
        description: &str,
        body: &str,
        only_new: bool,
    ) -> Result<()> {
        let name = fact_name(name)?;
        ensure!(
            matches!(
                kind,
                "user" | "feedback" | "project" | "reference" | "procedure"
            ),
            "invalid memory type"
        );
        ensure!(
            !description.trim().is_empty()
                && !description.contains(['\u{2028}', '\u{2029}'])
                && !description.chars().any(char::is_control),
            "expected a one-line memory description"
        );
        ensure!(
            !body.trim().is_empty() && !body.contains('\0'),
            "expected a Markdown fact"
        );
        let description = description.trim();
        // JSON strings are valid quoted YAML scalars, including ':' and '#'.
        let quoted = serde_json::to_string(description)?;
        let fact = format!(
            "---\nname: {name}\ndescription: {quoted}\nmetadata:\n  type: {kind}\n---\n\n{}\n",
            body.trim_end_matches(['\r', '\n'])
        );
        self.change(name, Some((description, &fact)), only_new)
    }

    /// Idempotent, including when only a stale index pointer remains.
    pub fn forget(&self, name: &str) -> Result<()> {
        self.change(fact_name(name)?, None, false)
    }

    // Lock a stable sibling, never an inode replaced by rename. Readers also
    // take the lock so they can finish a transaction interrupted by process exit.
    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.home)?;
        let mut dir = self.home.clone();
        for component in self.dir.strip_prefix(&self.home)?.components() {
            dir.push(component);
            match fs::create_dir(&dir) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    ensure!(
                        fs::symlink_metadata(&dir)?.is_dir(),
                        "unsafe memory directory: {}",
                        dir.display()
                    );
                }
                result => result?,
            }
        }
        let path = dir.join(".memory.lock");
        regular_file(&path)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        FileExt::lock_exclusive(&lock)?;
        let pending = dir.join(PENDING);
        if regular_file(&pending)? {
            self.finish(&fs::read_to_string(pending)?)?;
        }
        Ok(lock)
    }

    // Only fixed labels and booleans cross the persistence boundary. Never
    // persist arbitrary commands, model text, file contents, or environment.
    pub(crate) fn observations(&self, update: Option<(&str, bool)>) -> Result<Vec<(String, bool)>> {
        let _lock = self.lock()?;
        let path = self.dir.join(".outcomes.json");
        let mut rows: Vec<(String, bool)> = if regular_file(&path)? {
            serde_json::from_str(&fs::read_to_string(&path)?)?
        } else {
            vec![]
        };
        if let Some((label, ok)) = update {
            rows.push((label.into(), ok));
            rows.drain(..rows.len().saturating_sub(32));
            let tmp = self.dir.join(".outcomes.tmp");
            stage(&tmp, &serde_json::to_string(&rows)?)?;
            fs::rename(tmp, path)?;
        }
        Ok(rows)
    }

    pub(crate) fn clear_observations(&self) -> Result<()> {
        let _lock = self.lock()?;
        let path = self.dir.join(".outcomes.json");
        if regular_file(&path)? {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn raw_index(&self) -> Result<String> {
        let path = self.dir.join(INDEX);
        if regular_file(&path)? {
            Ok(fs::read_to_string(path)?)
        } else {
            Ok(String::new())
        }
    }

    fn change(&self, name: &str, entry: Option<(&str, &str)>, only_new: bool) -> Result<()> {
        let _lock = self.lock()?;
        let exists = regular_file(&self.dir.join(format!("{name}.md")))?;
        if only_new && exists {
            return Ok(());
        }
        let raw = self.raw_index()?;
        let updated = update_index(&raw, name, entry.map(|(description, _)| description));
        if entry.is_none() && !exists && updated == raw {
            return Ok(());
        }

        // Fully stage both files before publishing the commit marker. Before
        // that rename a failed write leaves the old pair intact. Afterwards
        // finish() can repeat either step safely under the same project lock.
        stage(&self.dir.join(NEXT_INDEX), &updated)?;
        let command = if let Some((_, fact)) = entry {
            stage(&self.dir.join(NEXT_FACT), fact)?;
            format!("write {name}")
        } else {
            format!("forget {name}")
        };
        let marker = self.dir.join(".memory.pending.tmp");
        stage(&marker, &command)?;
        fs::rename(marker, self.dir.join(PENDING))?;
        self.finish(&command)
    }

    fn finish(&self, command: &str) -> Result<()> {
        let (op, name) = command
            .split_once(' ')
            .context("invalid memory transaction")?;
        let fact = self.dir.join(format!("{}.md", fact_name(name)?));
        let index = self.dir.join(INDEX);
        let exists = regular_file(&fact)?;
        regular_file(&index)?;
        match op {
            "write" => {
                let next = self.dir.join(NEXT_FACT);
                if regular_file(&next)? {
                    fs::rename(next, fact)?;
                } else {
                    ensure!(exists, "missing staged memory");
                }
            }
            "forget" => {
                if exists {
                    fs::remove_file(fact)?;
                }
            }
            _ => anyhow::bail!("invalid memory transaction"),
        }
        let next = self.dir.join(NEXT_INDEX);
        if regular_file(&next)? {
            fs::rename(next, index)?;
        }
        fs::remove_file(self.dir.join(PENDING))?;
        Ok(())
    }
}

fn fact_name(name: &str) -> Result<&str> {
    let slug = name.strip_suffix(".md").unwrap_or(name);
    ensure!(
        slug.len() <= 80
            && slug.split('-').all(|part| !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
            && !matches!(slug, "memory" | "con" | "prn" | "aux" | "nul")
            && !(slug.len() == 4
                && (slug.starts_with("com") || slug.starts_with("lpt"))
                && slug.as_bytes()[3].is_ascii_digit()),
        "expected a short kebab-case memory name, optionally ending in .md"
    );
    Ok(slug)
}

fn regular_file(path: &Path) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(meta.is_file(), "unsafe memory file: {}", path.display());
    #[cfg(unix)]
    ensure!(
        std::os::unix::fs::MetadataExt::nlink(&meta) == 1,
        "hard-linked memory file: {}",
        path.display()
    );
    Ok(true)
}

fn stage(path: &Path, content: &str) -> Result<()> {
    // A stale, uncommitted stage may remain after an interrupted write.
    if regular_file(path)? {
        fs::remove_file(path)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

#[derive(PartialEq)]
enum Part {
    Hidden,
    Literal,
    Text,
}

/// Keep original slices (including line endings) for edits. Only frontmatter
/// and standalone HTML comments are hidden. Fenced examples are never pointers.
fn scan_index(mut raw: &str, mut visit: impl FnMut(Part, &str)) {
    if let Some((first, rest)) = raw.split_once('\n') {
        if first.trim_end() == "---" {
            let mut end = first.len() + 1;
            for line in rest.split_inclusive('\n') {
                end += line.len();
                if line.trim_end() == "---" {
                    visit(Part::Hidden, &raw[..end]);
                    raw = &raw[end..];
                    break;
                }
            }
        }
    }
    let mut fence = None;
    let mut in_list = false;
    while !raw.is_empty() {
        let end = raw.find('\n').map_or(raw.len(), |i| i + 1);
        let line = &raw[..end];
        let text = line.trim_start_matches(' ');
        let indent = line.len() - text.len();
        if indent == 0 && !text.trim().is_empty() {
            in_list = text.starts_with(['-', '+', '*']) && text[1..].starts_with(' ')
                || text
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .starts_with(". ");
        }
        if let Some((marker, count)) = fence {
            let rest = text.trim_start_matches(marker);
            if indent < 4 && text.len() - rest.len() >= count && rest.trim().is_empty() {
                fence = None;
            }
            visit(Part::Literal, line);
        } else if indent < 4 && (text.starts_with("```") || text.starts_with("~~~")) {
            let marker = text.as_bytes()[0] as char;
            fence = Some((marker, text.len() - text.trim_start_matches(marker).len()));
            visit(Part::Literal, line);
        } else if indent < 4 && !(indent > 0 && in_list) && text.starts_with("<!--") {
            if let Some(close) = raw[indent + 4..].find("-->") {
                let end = indent + 4 + close + 3;
                let tail = &raw[end..];
                let trailing = tail.split_inclusive('\n').next().unwrap_or("");
                let end = if trailing.trim().is_empty() {
                    end + trailing.len()
                } else {
                    end
                };
                visit(Part::Hidden, &raw[..end]);
                raw = &raw[end..];
                continue;
            }
            visit(Part::Literal, line);
        } else {
            visit(Part::Text, line);
        }
        raw = &raw[end..];
    }
}

fn update_index(raw: &str, name: &str, description: Option<&str>) -> String {
    let target = format!("{name}.md)");
    let mut pointer = description.map(|hook| format!("- [{name}]({name}.md) — {hook}"));
    let mut result = String::new();
    scan_index(raw, |part, line| {
        let suffix = line
            .strip_prefix("- [")
            .and_then(|s| s.split_once("]("))
            .and_then(|(_, link)| link.strip_prefix(&target));
        if part == Part::Text && suffix.is_some_and(|s| s.trim().is_empty() || s.starts_with(" — "))
        {
            if let Some(pointer) = pointer.take() {
                result.push_str(&pointer);
                result.push_str(&line[line.trim_end_matches(['\r', '\n']).len()..]);
            }
        } else {
            result.push_str(line);
        }
    });
    if let Some(pointer) = pointer {
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        if !result.is_empty() && !result.ends_with('\n') {
            result.push_str(newline);
        }
        result.push_str(&pointer);
        result.push_str(newline);
    }
    result
}

fn limit_index(text: &str) -> String {
    let lines = text.split('\n').count();
    let chars = text.chars().count();
    if lines <= MAX_LINES && chars <= MAX_CHARS {
        return text.to_owned();
    }
    let mut kept = text
        .match_indices('\n')
        .nth(MAX_LINES - 1)
        .map_or(text, |(i, _)| &text[..i]);
    if let Some((end, _)) = kept.char_indices().nth(MAX_CHARS) {
        let cut = kept.as_bytes()[..=end]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap_or(end);
        kept = &kept[..cut];
    }
    let omitted = if let Some(rest) = text[kept.len()..].strip_prefix('\n') {
        let count = kept.split('\n').count();
        let first = rest.lines().next().unwrap_or("").trim();
        let preview = if first.is_empty() {
            String::new()
        } else if first.chars().nth(80).is_none() {
            format!(" (\"{first}\")")
        } else {
            let prefix = &first[..first.char_indices().nth(79).unwrap().0];
            let words = prefix
                .rsplit_once(char::is_whitespace)
                .map(|(s, _)| s.trim_end());
            let preview = words
                .filter(|s| s.chars().count() > 40)
                .unwrap_or(prefix.trim_end());
            format!(" (\"{preview}…\")")
        };
        format!(
            "{} of {lines} lines were cut off, starting at line {}{preview}",
            lines - count,
            count + 1
        )
    } else {
        format!("everything after the first {MAX_CHARS} characters of line 1 was cut off")
    };
    let size = if chars <= MAX_CHARS {
        format!("{lines} lines (limit: {MAX_LINES})")
    } else if lines <= MAX_LINES {
        format!("{chars} characters (limit: {MAX_CHARS})")
    } else {
        format!("{lines} lines and {chars} characters")
    };
    format!(
        "{kept}\n\n> WARNING: MEMORY.md is {size}. Only part of it was loaded: {omitted}. Keep index entries to one line under ~200 chars; move detail into topic files."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ProjectMemory) {
        let home = tempfile::tempdir().unwrap();
        let memory = ProjectMemory::new(home.path(), &home.path().join("repo"));
        (home, memory)
    }

    #[cfg(unix)]
    #[test]
    fn project_path_hashes_the_normalized_absolute_path() {
        let home = Path::new("/tmp/.myriad");
        let m = ProjectMemory::new(home, Path::new("/tmp/tmp/../My Project!/./"));
        assert_eq!(
            m.dir(),
            home.join("memories/projects/my-project-904053e313bbd6a3/memory")
        );
        assert_ne!(
            m.dir(),
            ProjectMemory::new(home, Path::new("/other/My Project!")).dir()
        );
        assert!(
            ProjectMemory::new(home, Path::new("/tmp/测试"))
                .dir()
                .to_string_lossy()
                .contains("/project-")
        );
    }

    #[test]
    fn round_trip_replaces_one_fact_and_forgets_idempotently() -> Result<()> {
        let (_home, m) = store();
        assert_eq!(m.index()?, "");
        assert!(m.read("test-policy").is_err());
        for kind in ["user", "project", "feedback", "reference"] {
            m.write(
                "test-policy.md",
                kind,
                "tests: #1",
                "Use [[db]].\n\n**Why:** isolation.",
            )?;
            assert_eq!(
                m.read("test-policy")?,
                format!(
                    "---\nname: test-policy\ndescription: \"tests: #1\"\nmetadata:\n  type: {kind}\n---\n\nUse [[db]].\n\n**Why:** isolation.\n"
                )
            );
            assert_eq!(m.index()?, "- [test-policy](test-policy.md) — tests: #1");
        }
        m.write("test-policy", "project", "new", "新事实")?;
        assert!(m.read("test-policy.md")?.ends_with("\n新事实\n"));
        assert_eq!(m.index()?, "- [test-policy](test-policy.md) — new");
        m.forget("test-policy.md")?;
        m.forget("test-policy")?;
        assert!(m.read("test-policy").is_err());
        assert_eq!(m.index()?, "");
        Ok(())
    }

    #[test]
    fn rejects_invalid_names_and_fields_before_creating_files() {
        let (_home, m) = store();
        for name in [
            "",
            ".",
            "..",
            "../a",
            "a/b",
            "a\\b",
            "/tmp/a",
            "x.txt",
            "memory",
            "MEMORY.md",
            "memory.md",
            "aux",
            "a.md.md",
            "-a",
            "x--y",
            "a\0b",
            &"x".repeat(81),
        ] {
            assert!(m.write(name, "user", "desc", "body").is_err(), "{name:?}");
            assert!(m.forget(name).is_err());
            assert!(m.read(name).is_err());
        }
        for (kind, desc, body) in [
            ("note", "ok", "ok"),
            ("user", "  ", "ok"),
            ("user", "desc\n- fake", "ok"),
            ("project", "desc", "\t"),
        ] {
            assert!(m.write("abc", kind, desc, body).is_err());
        }
        assert!(!m.dir().exists());
    }

    #[test]
    fn edits_preserve_manual_lines_comments_examples_and_hidden_tail() -> Result<()> {
        let (_home, m) = store();
        fs::create_dir_all(m.dir())?;
        let index = m.dir().join(INDEX);
        let manual = "---\r\naudience: hidden\r\n---\r\n<!-- private\r\n- [old](db.md) — example\r\n-->\r\n# Notes\r\n- [db-prod](db-prod.md) — production\r\n  <!-- nested -->\r\nKeep [db](db.md) <!-- inline -->\r\n> <!-- quote -->\r\n```md\r\n<!-- sample -->\r\n- [db](db.md) — sample\r\n```\r\n";
        let tail = format!("{}end", "note\r\n".repeat(210));
        fs::write(
            &index,
            format!("{manual}- [old](db.md) — stale\r\n- [db](db.md) — duplicate\r\n{tail}"),
        )?;
        m.write("db", "project", "current", "local")?;
        assert_eq!(
            fs::read_to_string(&index)?,
            format!("{manual}- [db](db.md) — current\r\n{tail}")
        );
        let visible = m.index()?;
        assert!(visible.starts_with("# Notes"));
        for token in [
            "nested",
            "inline",
            "quote",
            "<!-- sample -->",
            "current",
            "WARNING",
        ] {
            assert!(visible.contains(token), "{token}");
        }
        m.forget("db")?;
        assert_eq!(fs::read_to_string(index)?, format!("{manual}{tail}"));
        Ok(())
    }

    #[test]
    fn truncates_at_whole_lines_or_unicode_character_boundaries() {
        let exact = (1..=200)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(limit_index(&exact), exact);
        let more = limit_index(&format!("{exact}\n201"));
        assert!(more.starts_with(&format!("{exact}\n\n> WARNING")));
        assert!(more.contains("starting at line 201 (\"201\")"));
        let two_lines = format!("a\n{}", "汉".repeat(MAX_CHARS - 2));
        assert!(
            limit_index(&format!("{two_lines}\nextra"))
                .starts_with(&format!("{two_lines}\n\n> WARNING"))
        );
        let long = "𠮷".repeat(MAX_CHARS);
        assert_eq!(limit_index(&long), long);
        assert!(limit_index(&format!("{long}后")).starts_with(&format!("{long}\n\n> WARNING")));
        assert!(limit_index(&format!("first\n{long}")).starts_with("first\n\n> WARNING"));
        assert!(limit_index(&format!("{long}\nnext")).starts_with(&format!("{long}\n\n> WARNING")));
    }

    #[test]
    fn staging_failure_keeps_previous_pair_and_recovery_finishes_a_commit() -> Result<()> {
        let (_home, m) = store();
        m.write("db", "user", "old", "old")?;
        let dir = m.dir();
        fs::create_dir(dir.join(NEXT_FACT))?;
        assert!(m.write("db", "user", "new", "new").is_err());
        assert!(m.read("db")?.ends_with("old\n"));
        assert!(m.index()?.ends_with("old"));
        fs::remove_dir(dir.join(NEXT_FACT))?;
        // Simulate exit after the first rename and before the second.
        fs::write(dir.join("db.md"), "new\n")?;
        fs::write(dir.join(PENDING), "write db")?;
        assert_eq!(m.index()?, "- [db](db.md) — new");
        assert!(!dir.join(PENDING).exists());
        fs::write(dir.join(NEXT_INDEX), "")?;
        fs::write(dir.join(PENDING), "forget db")?;
        assert!(m.read("db").is_err());
        assert_eq!(m.index()?, "");
        assert!(!dir.join("db.md").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_links_in_the_storage_tree() -> Result<()> {
        use std::os::unix::fs::symlink;
        let (home, m) = store();
        let outside = home.path().join("outside");
        fs::write(&outside, "untouched")?;
        fs::create_dir_all(m.dir())?;
        symlink(&outside, m.dir().join("db.md"))?;
        assert!(m.read("db").is_err());
        assert!(m.write("db", "user", "d", "b").is_err());
        assert!(m.forget("db").is_err());
        symlink(&outside, m.dir().join(INDEX))?;
        assert!(m.index().is_err());
        assert!(m.write("other", "user", "d", "b").is_err());
        assert!(!m.dir().join("other.md").exists());
        assert_eq!(fs::read_to_string(outside)?, "untouched");
        let (home, m) = store();
        symlink(home.path(), home.path().join("memories"))?;
        assert!(m.write("db", "user", "d", "b").is_err());
        assert!(!home.path().join("projects").exists());
        Ok(())
    }

    #[test]
    fn concurrent_sessions_keep_every_pointer_and_the_matching_body() -> Result<()> {
        let (home, m) = store();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let session = ProjectMemory::new(home.path(), &home.path().join("repo"));
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let name = format!("topic-{i}");
                    session.write(&name, "project", &name, &name).unwrap();
                    session.write("shared", "user", &name, &name).unwrap();
                    if i % 2 == 0 {
                        session.forget(&name).unwrap();
                    }
                });
            }
        });
        let index = m.index()?;
        assert_eq!(index.lines().count(), 5);
        for i in 0..8 {
            assert_eq!(index.contains(&format!("(topic-{i}.md)")), i % 2 == 1);
        }
        let shared = m.read("shared")?;
        assert!(index.contains(&format!(
            "- [shared](shared.md) — {}",
            shared.lines().last().unwrap()
        )));
        Ok(())
    }
}

#[test]
fn bounded_project_outcomes_and_reset() {
    let dir = tempfile::tempdir().unwrap();
    let first = ProjectMemory::new(dir.path(), Path::new("/project-a"));
    let second = ProjectMemory::new(dir.path(), Path::new("/project-b"));
    for n in 0..35 {
        first.observations(Some(("cargo test", n != 0))).unwrap();
    }
    let rows = first.observations(None).unwrap();
    assert_eq!(rows.len(), 32);
    assert!(rows.iter().all(|(_, ok)| *ok));
    assert!(second.observations(None).unwrap().is_empty());
    first.clear_observations().unwrap();
    assert!(first.observations(None).unwrap().is_empty());
}
