//! Per-generation text and per-turn exploration detectors. No provider tokens or raw text retained.
pub(crate) mod progress;
use myriad_tools::context::Sensitivity;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Observing,
    Recovering,
    Answering,
    Recovered,
    Paused,
    Waiting,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub stage: Stage,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

impl Report {
    pub fn waiting() -> Self {
        Self::new(
            Stage::Waiting,
            "Still waiting for model output after 90s. You can interrupt at any time.",
        )
    }

    pub fn new(stage: Stage, message: impl Into<String>) -> Self {
        Self {
            stage,
            message: message.into(),
            details: Vec::new(),
        }
    }
}

pub const GUIDANCE: &str = "<reasoning_recovery>Repetitive generation was stopped. Use the verified findings and existing tool results. Do not repeat completed actions. Choose one new check or give the best supported answer now.</reasoning_recovery>";

pub fn lower_effort(
    model: &str,
    current: Option<&str>,
    levels: Option<&[String]>,
) -> Option<String> {
    let current = current?;
    let supported = myriad_wire::models::resolve_reasoning_efforts(model, levels);
    let ladder = ["low", "medium", "high", "xhigh", "max"];
    let index = ladder.iter().position(|v| *v == current)?;
    ladder[..index]
        .iter()
        .rev()
        .find(|v| supported.iter().any(|s| s == **v))
        .map(|v| v.to_string())
}

const WINDOW: usize = 2048;
const STEP: usize = 256;
const SAMPLE: usize = 512;

#[derive(Default)]
pub struct Detector {
    grams: VecDeque<u64>,
    hash: u64,
    symbols: [u64; 12],
    seen: usize,
    strikes: usize,
}

impl Detector {
    // Compare each recent sample with disjoint prior text. Overlapping
    // windows otherwise look similar by definition. Hash Unicode 12-grams
    // across arbitrary stream chunk boundaries without retaining raw text.
    pub fn feed(&mut self, delta: &str, sensitivity: Sensitivity) -> Option<(bool, usize)> {
        let (threshold, required) = match sensitivity {
            Sensitivity::Conservative => (95, 5),
            Sensitivity::Balanced => (85, 3),
            Sensitivity::Aggressive => (75, 2),
        };
        let mut notice = None;
        for c in delta.chars().filter(|c| !c.is_whitespace()) {
            let symbol = (c as u64).wrapping_mul(0x9e3779b97f4a7c15);
            let slot = self.seen % self.symbols.len();
            let old = std::mem::replace(&mut self.symbols[slot], symbol);
            self.hash = self.hash.rotate_left(5) ^ old.rotate_left(60) ^ symbol;
            if self.grams.len() == WINDOW {
                self.grams.pop_front();
            }
            self.grams.push_back(self.hash);
            self.seen += 1;
            if self.seen < WINDOW || !self.seen.is_multiple_of(STEP) {
                continue;
            }
            let mut prior = HashMap::<u64, usize>::new();
            for gram in self.grams.iter().take(WINDOW - SAMPLE) {
                *prior.entry(*gram).or_default() += 1;
            }
            let mut matches = 0;
            for gram in self.grams.iter().skip(WINDOW - SAMPLE) {
                if let Some(count) = prior.get_mut(gram)
                    && *count > 0
                {
                    *count -= 1;
                    matches += 1;
                }
            }
            let percent = matches * 100 / SAMPLE;
            if percent < threshold {
                self.strikes = 0;
                notice = None;
                continue;
            }
            self.strikes += 1;
            if self.strikes >= required {
                return Some((true, percent));
            }
            if self.strikes == 1 {
                notice = Some((false, percent));
            }
        }
        notice
    }
}

pub const ANSWER_HINT: &str = "<exploration_review>Final response only. Tools and delegation are unavailable. Answer the user's original request from verified results. Distinguish completed work from open questions. If blocked, report the specific missing evidence. Do not claim unverified success.</exploration_review>";

pub const CONCLUDE_HINT: &str = "<exploration_review>Exploration still overlaps prior results. Stop searching and give the user a supported answer now. State remaining uncertainty or ask a focused question if needed.</exploration_review>";

pub const EXPLORATION_HINT: &str = "<exploration_review>Recent reads and searches largely overlap earlier evidence. Use the evidence already collected. Answer now, ask for missing information, or check one genuinely new hypothesis. Do not repeat unchanged queries.</exploration_review>";

/// Track the latest result per query, independent of batch order, call IDs,
/// and short reasoning blocks between calls. Retain only bounded fingerprints.
#[derive(Default)]
pub struct Exploration {
    recent: VecDeque<(u64, u64)>,
    stale: usize,
    revisited: std::collections::HashSet<u64>,
    repeats: usize,
}

impl Exploration {
    pub fn observe(&mut self, batch: &[(u64, u64)], sensitivity: Sensitivity) -> Option<Report> {
        if batch.is_empty() {
            // A write or an unknown tool may have changed the workspace.
            *self = Self::default();
            return None;
        }
        let unchanged = batch.iter().all(|entry| self.recent.contains(entry));
        for &(query, result) in batch {
            self.recent.retain(|(key, _)| *key != query);
            self.recent.push_back((query, result));
            if self.recent.len() > 32 {
                self.recent.pop_front();
            }
        }
        if !unchanged {
            self.stale = 0;
            self.revisited.clear();
            self.repeats = 0;
            return None;
        }
        self.stale += 1;
        // One deliberate second pass over a set of files isn't a loop.
        if batch.iter().any(|(key, _)| self.revisited.contains(key)) {
            self.repeats += 1;
        }
        self.revisited.extend(batch.iter().map(|(key, _)| *key));
        let (warn, stop) = match sensitivity {
            Sensitivity::Conservative => (4, 10),
            Sensitivity::Balanced => (2, 6),
            Sensitivity::Aggressive => (2, 4),
        };
        if self.stale >= stop && self.repeats >= 2 {
            return Some(Report::new(
                Stage::Paused,
                format!(
                    "Paused after {} rounds of unchanged reads and searches. Send guidance to continue.",
                    self.stale
                ),
            ));
        }
        if self.stale == warn {
            return Some(Report::new(
                Stage::Observing,
                "Repeated reads and searches returned no new results. Asking the model to use existing evidence.",
            ));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exploration_handles_reordered_batches_but_resets_on_progress() {
        let mut detector = Exploration::default();
        let mut observe = |batch: &[(u64, u64)]| {
            detector
                .observe(batch, Sensitivity::Balanced)
                .map(|r| r.stage)
        };
        assert_eq!(observe(&[(1, 1), (2, 2), (3, 3)]), None);
        assert_eq!(observe(&[(3, 3), (1, 1)]), None);
        assert_eq!(observe(&[(2, 2)]), Some(Stage::Observing));
        assert_eq!(observe(&[(1, 7)]), None);
        assert_eq!(observe(&[(1, 1)]), None);
        assert_eq!(observe(&[]), None);
        assert_eq!(observe(&[(1, 1)]), None);
        for i in 0..20 {
            assert_eq!(observe(&[(i, i)]), None);
        }
        for i in 0..20 {
            assert!(!matches!(observe(&[(i, i)]), Some(Stage::Paused)));
        }
        assert_eq!(observe(&[(3, 3)]), None);
        assert_eq!(observe(&[(2, 2)]), Some(Stage::Paused));
    }

    #[test]
    fn default_on_and_configurable_for_children() {
        let config: crate::config::Config = toml::from_str("").unwrap();
        assert!(config.reasoning.watchdog.enabled);
        assert_eq!(config.reasoning.watchdog.max_recoveries, 2);
        let config = toml::from_str(
            "[reasoning.watchdog]\nenabled=false\nsensitivity='conservative'\nmax_recoveries=0",
        )
        .unwrap();
        let ctx =
            crate::session_builder::build_tool_context(&config, std::path::Path::new(".")).unwrap();
        assert!(!ctx.watchdog.enabled);
        assert_eq!(ctx.watchdog.max_recoveries, 0);
        assert!(matches!(
            ctx.watchdog.sensitivity,
            Sensitivity::Conservative
        ));
    }

    #[test]
    fn detects_across_chunks_and_ignores_progress() {
        let mut detector = Detector::default();
        let mut confirmed = false;
        for _ in 0..500 {
            if let Some((true, _)) = detector.feed("等等，重新检查一下。", Sensitivity::Balanced)
            {
                confirmed = true;
                break;
            }
        }
        assert!(confirmed);
        let varied: String = (0..800)
            .map(|i: u64| format!("{:x}", i.wrapping_mul(0x9e3779b97f4a7c15)))
            .collect();
        assert_eq!(
            Detector::default().feed(&varied, Sensitivity::Aggressive),
            None
        );
    }
}
