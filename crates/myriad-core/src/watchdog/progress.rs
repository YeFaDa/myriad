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
    searched: bool,
}

impl Evidence {
    pub fn record(&mut self, root: &Path, tool: &str, args: &serde_json::Value, output: &str) {
        let path = match tool {
            "Read" => args["path"].as_str(),
            "Grep" => None,
            "context" | "Symbols" | "Glob" => return,
            _ => {
                self.reset = true;
                return;
            }
        };
        self.searched = true;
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
            self.lines.insert(hash.finish());
            if self.lines.len() > CAPACITY {
                self.reset = true;
                return;
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Progress {
    // Value is true after a second visit. Count each location once per batch.
    seen: HashMap<u64, bool>,
    order: VecDeque<u64>,
    recent: VecDeque<(bool, bool)>,
    level: usize,
}

impl Progress {
    // Exact repeats and overlapping reads share one escalation sequence.
    pub fn review(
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
        if !batch.searched {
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
        let mut detector = Progress::default();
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
            if let Some(report) = detector.review(batch, Sensitivity::default(), None) {
                events.push((index + 1, report.stage));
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
                (30, Stage::Paused)
            ]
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
