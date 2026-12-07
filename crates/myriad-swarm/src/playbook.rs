//! Versioned Swarm Playbook: evidence-backed lessons extracted from real runs.
//!
//! Inspired by `opencode-ensemble`'s `playbook.ts` and `prime-agent`'s `/refine`:
//! after a swarm run finishes, concrete outcomes (clean model pairings, 429/retry
//! hotspots, failed tasks) are distilled into a versioned [`PlaybookEntry`] that
//! can be injected into Layer B of the system prompt and rolled back if needed.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One worker/task trajectory record from a completed swarm run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectoryRecord {
    pub worker: String,
    pub model: String,
    pub succeeded: bool,
    pub retries: u32,
    pub rate_limited: bool,
    pub note: Option<String>,
}

/// One versioned Playbook snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookEntry {
    pub version: u32,
    pub source_swarm: String,
    pub summary: String,
    pub lessons: Vec<String>,
    pub active: bool,
}

/// Extract concise, deduplicated lessons from a swarm's trajectory records.
pub fn extract_lessons(source_swarm: &str, records: &[TrajectoryRecord]) -> PlaybookEntry {
    let total = records.len();
    let ok = records.iter().filter(|r| r.succeeded).count();
    let summary = format!("Swarm `{source_swarm}`: {ok}/{total} tasks succeeded.");

    let mut seen = BTreeSet::new();
    let mut lessons = Vec::new();
    let mut push = |lesson: String| {
        let key = lesson.to_lowercase();
        if seen.insert(key) {
            lessons.push(lesson);
        }
    };

    for record in records {
        if record.succeeded && record.retries == 0 && !record.rate_limited {
            push(format!(
                "Clean pairing: `{}` completed cleanly on `{}` with 0 retries.",
                record.worker, record.model
            ));
        }
        if record.rate_limited {
            push(format!(
                "Rate-limit warning: `{}` hit 429/throttling; lower concurrency or stagger spawns.",
                record.model
            ));
        }
        if !record.succeeded {
            let detail = record
                .note
                .as_deref()
                .unwrap_or("verify task scope and add a stronger fallback model");
            push(format!(
                "Failure pattern on `{}` (`{}`): {detail}",
                record.worker, record.model
            ));
        } else if record.retries > 0 {
            push(format!(
                "Retry pattern: `{}` needed {} retry(s) on `{}` before succeeding.",
                record.worker, record.retries, record.model
            ));
        }
    }

    PlaybookEntry {
        version: 1,
        source_swarm: source_swarm.to_string(),
        summary,
        lessons,
        active: true,
    }
}

/// Render an active playbook entry for Layer B system-prompt injection.
pub fn format_for_prompt(entry: &PlaybookEntry) -> String {
    if entry.lessons.is_empty() {
        return String::new();
    }
    let mut out = format!("## Swarm Playbook (v{})\n{}", entry.version, entry.summary);
    for lesson in &entry.lessons {
        out.push_str(&format!("\n- {lesson}"));
    }
    out
}

/// Persistent versioned Playbook store (JSONL).
pub struct PlaybookStore {
    path: Option<PathBuf>,
    entries: Vec<PlaybookEntry>,
}

impl PlaybookStore {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: Vec::new(),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut entries = Vec::new();
        if path.exists() {
            let reader = BufReader::new(File::open(&path)?);
            for line in reader.lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<PlaybookEntry>(&line) {
                    entries.push(entry);
                }
            }
        }
        Ok(Self {
            path: Some(path),
            entries,
        })
    }

    pub fn entries(&self) -> &[PlaybookEntry] {
        &self.entries
    }

    pub fn active(&self) -> Option<&PlaybookEntry> {
        self.entries.iter().rev().find(|entry| entry.active)
    }

    /// Record a new versioned snapshot as the active playbook.
    pub fn record(
        &mut self,
        source_swarm: &str,
        records: &[TrajectoryRecord],
    ) -> anyhow::Result<PlaybookEntry> {
        let next_version = self
            .entries
            .iter()
            .map(|entry| entry.version)
            .max()
            .unwrap_or(0)
            + 1;
        for entry in &mut self.entries {
            entry.active = false;
        }
        let mut entry = extract_lessons(source_swarm, records);
        entry.version = next_version;
        entry.active = true;
        self.entries.push(entry.clone());
        self.flush()?;
        Ok(entry)
    }

    /// Roll back active selection to an earlier `version`.
    pub fn activate(&mut self, version: u32) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.entries.iter().any(|entry| entry.version == version),
            "unknown playbook version v{version}"
        );
        for entry in &mut self.entries {
            entry.active = entry.version == version;
        }
        self.flush()
    }

    fn flush(&self) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        for entry in &self.entries {
            serde_json::to_writer(&mut file, entry)?;
            file.write_all(b"\n")?;
        }
        file.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_persists_and_rolls_back_playbook_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("playbook.jsonl");
        let mut store = PlaybookStore::open(&path).unwrap();

        let v1 = store
            .record(
                "run-1",
                &[
                    TrajectoryRecord {
                        worker: "coder-1".into(),
                        model: "deepseek-v4.1-flash".into(),
                        succeeded: true,
                        retries: 0,
                        rate_limited: false,
                        note: None,
                    },
                    TrajectoryRecord {
                        worker: "coder-2".into(),
                        model: "deepseek-v4.1-flash".into(),
                        succeeded: false,
                        retries: 2,
                        rate_limited: true,
                        note: Some("missed test fixture".into()),
                    },
                ],
            )
            .unwrap();
        assert_eq!(v1.version, 1);
        assert!(format_for_prompt(&v1).contains("Rate-limit warning"));

        let v2 = store
            .record(
                "run-2",
                &[TrajectoryRecord {
                    worker: "coder-1".into(),
                    model: "deepseek-v4-pro".into(),
                    succeeded: true,
                    retries: 0,
                    rate_limited: false,
                    note: None,
                }],
            )
            .unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(store.active().unwrap().version, 2);

        // Roll back to v1 and verify persistence across reopen.
        store.activate(1).unwrap();
        drop(store);
        let reopened = PlaybookStore::open(&path).unwrap();
        assert_eq!(reopened.active().unwrap().version, 1);
    }
}
