//! Turn-local evidence shared by numbered Read output and Grep hits.
use super::{Report, Sensitivity, Stage};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

const CAPACITY: usize = 16_384;
const WINDOW: usize = 10;

#[derive(Default)]
pub(crate) struct Evidence {
    lines: HashSet<u64>,
    reset: bool,
    reads: usize,
    searches: usize,
    files: Vec<String>,
    first_read: Vec<(u64, usize)>,
    edits: usize,
    commands: usize,
}

impl Evidence {
    pub fn record(&mut self, root: &Path, tool: &str, args: &serde_json::Value, output: &str) {
        let path = match tool {
            "Read" => args["path"].as_str(),
            "Grep" => None,
            "context" | "Symbols" | "Glob" => return,
            _ => {
                self.edits += usize::from(matches!(tool, "Write" | "Edit" | "apply_patch"));
                self.commands += usize::from(tool == "Bash");
                self.reset = true;
                return;
            }
        };
        if tool == "Read" {
            self.reads += 1;
            // Only bounded, sanitized basenames can enter an ephemeral reminder.
            if let Some(name) = path.and_then(|p| Path::new(p).file_name()) {
                self.files.push(
                    name.to_string_lossy()
                        .chars()
                        .take(48)
                        .map(|c| {
                            if c.is_alphanumeric() || "._-".contains(c) {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect(),
                );
            }
        } else {
            self.searches += 1;
        }
        for line in output.lines() {
            let entry = match path {
                Some(file) => line
                    .split_once('\t')
                    .map(|(n, text)| (file, n.trim(), text)),
                None if tool == "Grep" => line.split_once(": ").and_then(|(location, text)| {
                    location.rsplit_once(':').map(|(file, n)| (file, n, text))
                }),
                None => None,
            };
            let Some((file, number, text)) = entry else {
                continue;
            };
            let Ok(number) = number.parse::<usize>() else {
                continue;
            };
            let file = Path::new(file);
            let rel = file.strip_prefix(root).unwrap_or(file);
            let rel = rel.strip_prefix(".").unwrap_or(rel);
            let mut hash = DefaultHasher::new();
            (rel, number, text).hash(&mut hash);
            let key = hash.finish();
            if path.is_some() && self.reads == 1 && self.first_read.len() < CAPACITY {
                self.first_read.push((key, number));
            }
            self.lines.insert(key);
            if self.lines.len() > CAPACITY {
                self.reset = true;
                return;
            }
        }
    }
}

#[derive(Default)]
struct Progress {
    // Value is true after a second visit. Count each location once per batch.
    seen: HashMap<u64, bool>,
    order: VecDeque<u64>,
    recent: VecDeque<(bool, bool)>,
    level: usize,
    reads: usize,
    searches: usize,
    files: HashMap<String, usize>,
    latest: Option<(usize, usize)>,
    new_lines: Option<String>,
}

impl Progress {
    fn ledger(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "{} reads · {} searches · {} distinct lines retained",
            self.reads,
            self.searches,
            self.seen.len()
        )];
        if let Some((fresh, total)) = self.latest {
            lines.push(format!(
                "Last batch: {fresh}/{total} new lines · {}% overlap",
                (total - fresh) * 100 / total
            ));
        }
        if let Some(sample) = &self.new_lines {
            lines.push(sample.clone());
        }
        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_by_key(|(file, n)| (std::cmp::Reverse(**n), *file));
        if !files.is_empty() {
            lines.push(format!(
                "Most read: {}",
                files
                    .iter()
                    .take(4)
                    .map(|(file, n)| format!("{file} ×{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        lines
    }

    // Exact repeats and overlapping reads share one escalation sequence.
    fn review(
        &mut self,
        batch: Evidence,
        sensitivity: Sensitivity,
        exact: Option<Report>,
    ) -> Option<Report> {
        let overlap = self.observe(batch, sensitivity);
        match exact {
            Some(r) if r.stage == Stage::Paused => Some(r),
            Some(r) if self.level == 0 => {
                if self.recent.iter().any(|r| r.0) {
                    self.level = 1;
                }
                Some(r)
            }
            _ => overlap,
        }
    }

    fn observe(&mut self, batch: Evidence, sensitivity: Sensitivity) -> Option<Report> {
        if batch.reset {
            *self = Self::default();
            return None;
        }
        self.reads += batch.reads;
        self.searches += batch.searches;
        self.new_lines = None;
        if self.level > 0 || !self.recent.is_empty() {
            if let Some(file) = batch.files.first() {
                let sample: Vec<_> = batch
                    .first_read
                    .iter()
                    .filter(|(key, _)| !self.seen.contains_key(key))
                    .take(6)
                    .map(|(_, n)| n.to_string())
                    .collect();
                if !sample.is_empty() {
                    self.new_lines =
                        Some(format!("New lines in {file} include {}", sample.join(", ")));
                }
            }
        }
        for file in batch.files {
            if self.files.len() < 64 || self.files.contains_key(&file) {
                *self.files.entry(file).or_default() += 1;
            }
        }
        self.latest = None;
        if batch.reads + batch.searches == 0 {
            return None;
        }
        let total = batch.lines.len();
        if total == 0 {
            // A new negative search result is neither repetition nor fresh evidence.
            return None;
        }
        let mut fresh = 0;
        let mut third_visit = false;
        for key in batch.lines {
            if let Some(revisited) = self.seen.get_mut(&key) {
                third_visit |= *revisited;
                *revisited = true;
            } else {
                fresh += 1;
                self.seen.insert(key, false);
                self.order.push_back(key);
            }
        }
        while self.order.len() > CAPACITY {
            self.seen.remove(&self.order.pop_front().unwrap());
        }
        self.latest = Some((fresh, total));
        let low = fresh * 3 <= total;
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back((low, third_visit));
        if !low {
            if self.recent.iter().rev().take(2).all(|r| !r.0) {
                self.recent.clear();
                self.level = 0;
            }
            return None;
        }
        let stale = self.recent.iter().filter(|r| r.0).count();
        let warn = match sensitivity {
            Sensitivity::Conservative => 6,
            Sensitivity::Balanced => 4,
            Sensitivity::Aggressive => 3,
        };
        let (stage, message) = match self.level {
            0 if stale >= warn => (
                Stage::Observing,
                "Most results overlap earlier reads. Asking the model to use existing evidence.",
            ),
            1 if stale >= warn + 2 => (
                Stage::Recovering,
                "Little new evidence after the reminder. Asking for a conclusion now.",
            ),
            2 if stale >= warn + 4 && self.recent.iter().filter(|r| r.0 && r.1).count() >= 2 => (
                Stage::Paused,
                "Paused after repeated exploration of the same lines. Send guidance to continue.",
            ),
            _ => return None,
        };
        self.level += 1;
        Some(Report::new(
            stage,
            format!(
                "{message} ({stale} of {} rounds with at least two-thirds overlap.)",
                self.recent.len()
            ),
        ))
    }
}

/// One governor per agent turn. The route, user settings and cached history
/// remain immutable; only the next request's controls and suffix can change.
#[derive(Default)]
pub(crate) struct Governor {
    progress: Progress,
    depth: usize,
    pub folds: usize,
    pub answer_only: bool,
    pub pending: Option<Report>,
    edits: usize,
    commands: usize,
}

impl Governor {
    pub fn observe(
        &mut self,
        batch: Evidence,
        sensitivity: Sensitivity,
        exact: Option<Report>,
        hard_stop: bool,
    ) {
        self.edits += batch.edits;
        self.commands += batch.commands;
        let reset = batch.reset;
        let before = self.progress.level;
        let report = self.progress.review(batch, sensitivity, exact);
        if hard_stop || report.as_ref().is_some_and(|r| r.stage == Stage::Paused) {
            self.answer_only = true;
            self.depth = 3;
            self.pending = Some(Report::new(
                Stage::Answering,
                "Preparing an answer · tools off",
            ));
        } else if let Some(report) = report {
            self.depth = if report.stage == Stage::Recovering {
                2
            } else {
                1
            };
            self.pending = Some(report);
        } else if self.depth > 0
            && self.progress.level == 0
            && (reset || before > 0 || self.progress.latest.is_some())
        {
            self.depth = 0;
            self.pending = Some(Report::new(Stage::Recovered, "Exploration resumed"));
        }
    }

    pub fn concluding(&self) -> bool {
        self.depth >= 2
    }

    pub fn effort(
        &self,
        model: &str,
        requested: Option<&str>,
        levels: Option<&[String]>,
        usage: &myriad_wire::Usage,
    ) -> Option<String> {
        let mut effort = requested.map(str::to_owned);
        // Cost alone never triggers intervention. Only after persistent
        // overlap can a reasoning-heavy turn or repeated folds skip a rung.
        let costly = self.folds >= 2
            || (usage.reasoning_tokens >= 8192
                && usage.reasoning_tokens >= usage.output_tokens.saturating_mul(3) / 4);
        for _ in 0..self.depth + usize::from(self.concluding() && costly) {
            let Some(next) = super::lower_effort(model, effort.as_deref(), levels) else {
                break;
            };
            effort = Some(next);
        }
        effort
    }

    pub fn prepare(
        &mut self,
        requested: Option<&str>,
        effort: Option<&str>,
        reasoning_tokens: u64,
        route: Option<&str>,
        reminders: &mut Vec<String>,
    ) -> Option<Report> {
        let mut report = self.pending.take()?;
        let mut details = if self.progress.reads + self.progress.searches > 0 {
            self.progress.ledger()
        } else {
            Vec::new()
        };
        details.push(format!(
            "Turn: {} edit calls · {} shell calls",
            self.edits, self.commands
        ));
        details.push(format!(
            "{reasoning_tokens} reported reasoning tokens · {} automatic folds",
            self.folds
        ));
        if let Some(route) = route {
            details.push(format!("Workflow: {route}"));
        }
        let hint = match report.stage {
            Stage::Answering => Some(super::ANSWER_HINT),
            Stage::Recovering => Some(super::CONCLUDE_HINT),
            Stage::Observing => Some(super::EXPLORATION_HINT),
            _ => None,
        };
        if let Some(hint) = hint {
            reminders.push(format!(
                "{hint}\n<evidence_ledger>\n{}\n</evidence_ledger>",
                details.join("\n")
            ));
        }
        if matches!(report.stage, Stage::Observing | Stage::Recovering) {
            details.push(report.message);
            report.message = if report.stage == Stage::Observing {
                "Reviewing repeated exploration"
            } else {
                "Consolidating evidence"
            }
            .into();
        }
        if let Some(current) = effort {
            if let Some(original) = requested.filter(|v| *v != current) {
                report
                    .message
                    .push_str(&format!(" · {original} → {current}"));
            } else {
                report.message.push_str(&format!(" · {current}"));
            }
        }
        report.details = details;
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(batch: &mut Evidence, file: &str, start: usize, count: usize, text: &str) {
        let output = (start..start + count)
            .map(|n| format!("{n:>6}\t{text}\n"))
            .collect::<String>();
        batch.record(
            Path::new("/repo"),
            "Read",
            &json!({"path":file, "offset":start, "limit":count}),
            &output,
        );
    }

    #[test]
    fn cache_investigation_trace() {
        // Anonymized production turn. Each row is a batch, Rfile.start+count
        // is a numbered read, Gfile.line,... lists actual hits, B is opaque.
        // No original text, paths, shell commands or search terms are stored.
        let trace = include_str!("../../tests/fixtures/cache_exploration.txt");
        assert_eq!(
            (trace.lines().count(), trace.split_whitespace().count()),
            (57, 93)
        );
        let mut detector = Governor::default();
        let mut events = Vec::new();
        for (index, row) in trace.lines().enumerate() {
            let mut batch = Evidence::default();
            for token in row.split_whitespace() {
                let root = Path::new("/repo");
                if let Some(range) = token.strip_prefix('R') {
                    let (file, range) = range.split_once('.').unwrap();
                    let (first, count) = range.split_once('+').unwrap();
                    read(
                        &mut batch,
                        &format!("/repo/{file}"),
                        first.parse().unwrap(),
                        count.parse().unwrap(),
                        "line",
                    );
                } else if let Some(hits) = token.strip_prefix('G') {
                    let mut output = String::new();
                    for hit in hits.split(',').filter(|s| !s.is_empty()) {
                        let (file, line) = hit.split_once('.').unwrap();
                        // One long source line was truncated only by Grep.
                        let text = if hit == "6.825" { "short" } else { "line" };
                        output.push_str(&format!("{file}:{line}: {text}\n"));
                    }
                    batch.record(root, "Grep", &json!({}), &output);
                } else {
                    let tool = match token {
                        "B" => "Bash",
                        "search" | "unfold" => "context",
                        _ => panic!("unknown fixture entry"),
                    };
                    batch.record(root, tool, &json!({"action":token}), "");
                }
            }
            if matches!(index, 21 | 26 | 46) {
                detector.folds += 1;
            }
            detector.observe(batch, Sensitivity::default(), None, false);
            if let Some(report) = detector.pending.take() {
                events.push((index + 1, report.stage));
            }
            if detector.answer_only {
                assert_eq!(detector.folds, 2);
                break;
            }
        }
        // Rounds 20, 22, 23, 25 are the first four low-novelty batches.
        // Round 24 only navigates context. Round 26 brings fresh evidence,
        // then four more overlapping batches follow before progress resumes.
        assert_eq!(
            events,
            [
                (25, Stage::Observing),
                (28, Stage::Recovering),
                (30, Stage::Answering)
            ]
        );
    }

    #[test]
    fn cost_only_modulates_stalled_turns_and_progress_restores_effort() {
        let mut governor = Governor::default();
        let levels = ["low", "medium", "high", "max"].map(String::from);
        let costly = myriad_wire::Usage {
            reasoning_tokens: 12000,
            output_tokens: 13000,
            ..Default::default()
        };
        let effort = |g: &Governor, usage: &myriad_wire::Usage| {
            g.effort("test", Some("max"), Some(&levels), usage).unwrap()
        };
        assert_eq!(effort(&governor, &costly), "max");
        for start in 1..=7 {
            let mut batch = Evidence::default();
            read(&mut batch, "file", start, 50, "test");
            governor.observe(batch, Sensitivity::Balanced, None, false);
        }
        assert_eq!(effort(&governor, &Default::default()), "medium");
        assert_eq!(effort(&governor, &costly), "low");
        assert_eq!(
            governor
                .effort("unknown", Some("max"), None, &costly)
                .as_deref(),
            Some("max")
        );
        governor.folds = 2;
        assert_eq!(effort(&governor, &Default::default()), "low");
        for start in [100, 200] {
            let mut batch = Evidence::default();
            read(&mut batch, "file", start, 50, "test");
            governor.observe(batch, Sensitivity::Balanced, None, false);
        }
        assert_eq!(effort(&governor, &costly), "max");
        assert_eq!(governor.pending.unwrap().stage, Stage::Recovered);
    }

    #[test]
    fn recovery_after_edit_omits_zeroed_read_ledger() {
        let mut governor = Governor::default();
        for start in 1..=7 {
            let mut batch = Evidence::default();
            read(&mut batch, "file", start, 50, "test");
            governor.observe(batch, Sensitivity::Balanced, None, false);
        }
        let mut edit = Evidence::default();
        edit.record(Path::new("/repo"), "Edit", &json!({}), "");
        governor.observe(edit, Sensitivity::Balanced, None, false);
        let mut reminders = Vec::new();
        let report = governor
            .prepare(Some("high"), Some("high"), 0, None, &mut reminders)
            .unwrap();
        assert_eq!(report.stage, Stage::Recovered);
        assert!(
            !report
                .details
                .iter()
                .any(|d| d.contains("0 reads · 0 searches")),
            "{:?}",
            report.details
        );
        assert!(
            report
                .details
                .iter()
                .any(|d| d == "Turn: 1 edit calls · 0 shell calls"),
            "{:?}",
            report.details
        );
    }

    #[test]
    fn fresh_content_and_mutations_allow_new_investigation() {
        let mut detector = Progress::default();
        for i in 0..20 {
            let mut batch = Evidence::default();
            read(&mut batch, "a", 1, 40, &i.to_string());
            assert!(detector.observe(batch, Sensitivity::Balanced).is_none());
        }
        for _ in 0..4 {
            for _ in 0..3 {
                let mut batch = Evidence::default();
                read(&mut batch, "a", 1, 40, "19");
                assert!(detector.observe(batch, Sensitivity::Balanced).is_none());
            }
            let mut batch = Evidence::default();
            batch.record(Path::new("/repo"), "Edit", &json!({}), "");
            assert!(detector.observe(batch, Sensitivity::Balanced).is_none());
        }
    }

    #[test]
    fn two_fresh_batches_clear_escalation_and_history_is_bounded() {
        let mut detector = Progress::default();
        for i in 0..7 {
            let mut batch = Evidence::default();
            read(&mut batch, "a", 1, 10, "value");
            let _ = detector.observe(batch, Sensitivity::Balanced);
            if i == 6 {
                assert_eq!(detector.level, 2);
            }
        }
        for start in [11, CAPACITY + 11] {
            let mut batch = Evidence::default();
            read(&mut batch, "a", start, CAPACITY, "value");
            assert!(detector.observe(batch, Sensitivity::Balanced).is_none());
            assert_eq!(detector.seen.len(), CAPACITY);
        }
        assert_eq!(detector.level, 0);
    }

    #[test]
    fn empty_searches_do_not_reset_escalation_and_dot_prefix_aligns() {
        let mut detector = Progress::default();
        let root = Path::new("/repo");
        let mut first = Evidence::default();
        read(&mut first, "./src/a.rs", 1, 1, "same");
        assert!(detector.observe(first, Sensitivity::Balanced).is_none());

        for round in 0..4 {
            let mut grep = Evidence::default();
            grep.record(root, "Grep", &json!({}), "src/a.rs:1: same\n");
            let report = detector.observe(grep, Sensitivity::Balanced);
            if round == 3 {
                assert_eq!(report.map(|r| r.stage), Some(Stage::Observing));
            }
        }
        assert_eq!(detector.level, 1);

        for _ in 0..2 {
            let mut empty = Evidence::default();
            empty.record(root, "Grep", &json!({}), "");
            assert!(detector.observe(empty, Sensitivity::Balanced).is_none());
        }
        assert_eq!(detector.level, 1);
    }

    #[test]
    fn a_second_pass_alone_cannot_pause() {
        let mut detector = Progress::default();
        for _ in 0..2 {
            for i in 1..20 {
                let mut batch = Evidence::default();
                read(&mut batch, "a", i, 1, "same");
                let report = detector.observe(batch, Sensitivity::Balanced);
                assert!(!matches!(report.map(|r| r.stage), Some(Stage::Paused)));
            }
        }
    }
}
