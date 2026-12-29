//! Per-generation repetition detector. No provider tokens or raw text retained.
use myriad_tools::context::Sensitivity;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Observing,
    Recovering,
    Recovered,
    Paused,
    Waiting,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub stage: Stage,
    pub message: String,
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

#[cfg(test)]
mod tests {
    use super::*;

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
