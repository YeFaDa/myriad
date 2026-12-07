//! Self-optimization primitives for the Vertical Orchestrator and System Prompts.
//!
//! 1. **Orchestrator tuning**: analyses runtime metrics (step/failure rollbacks,
//!    mode switches) and proposes concrete guardrail adjustments.
//! 2. **Prompt refinement (`/refine-prompt`)**: aggregates real model friction
//!    events (Plan write violations, invalid tool args, verbose openings, tool
//!    overtriggering) into minimal, deduplicated additions for `profiles/<name>.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Observed counters for one or more Orchestrator sessions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrchestratorMetrics {
    pub turns: usize,
    pub mode_switches: usize,
    pub failure_rollbacks: usize,
    pub step_rollbacks: usize,
    pub total_tokens: u64,
}

/// Concrete tuning recommendation for [`crate::orchestrator::Guardrails`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuningRecommendation {
    pub suggested_max_steps: usize,
    pub suggested_max_consecutive_failures: usize,
    pub reasons: Vec<String>,
}

impl OrchestratorMetrics {
    /// Suggest guardrail tuning based on observed rollback rates.
    pub fn suggest_tuning(
        &self,
        current_max_steps: usize,
        current_max_failures: usize,
    ) -> TuningRecommendation {
        let mut suggested_steps = current_max_steps;
        let mut suggested_failures = current_max_failures;
        let mut reasons = Vec::new();

        if self.turns >= 5 && self.step_rollbacks * 4 >= self.turns {
            suggested_steps = (current_max_steps + 8).min(64);
            reasons.push(format!(
                "High step-limit rollback rate ({}/{}); consider raising max_steps to {suggested_steps}.",
                self.step_rollbacks, self.turns
            ));
        }
        if self.turns >= 5 && self.failure_rollbacks * 3 >= self.turns {
            suggested_failures = current_max_failures.saturating_sub(1).max(1);
            reasons.push(format!(
                "Frequent failure rollbacks ({}/{}); consider tightening failure threshold or upgrading Executor model.",
                self.failure_rollbacks, self.turns
            ));
        }
        if reasons.is_empty() {
            reasons.push("Guardrails look well-calibrated; no changes recommended.".into());
        }

        TuningRecommendation {
            suggested_max_steps: suggested_steps,
            suggested_max_consecutive_failures: suggested_failures,
            reasons,
        }
    }
}

/// Categories of model discipline / prompt friction observed at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrictionKind {
    /// Model attempted a write tool while in read-only Plan mode.
    PlanWriteViolation,
    /// Model emitted malformed JSON tool arguments.
    InvalidToolArgs,
    /// Model produced repetitive filler preamble instead of acting.
    VerboseOpening,
    /// Model triggered unnecessary tools when a direct answer sufficed.
    ToolOvertrigger,
}

impl FrictionKind {
    fn rule_line(self) -> &'static str {
        match self {
            Self::PlanWriteViolation => {
                "- Never call write tools (`Edit`, `Write`, `Bash`) in Plan mode; finish investigation and call `exit_plan_mode` first."
            }
            Self::InvalidToolArgs => {
                "- Always emit strictly valid JSON matching each tool's schema; verify required fields before calling."
            }
            Self::VerboseOpening => {
                "- Skip conversational preambles; act immediately or state the concrete result."
            }
            Self::ToolOvertrigger => {
                "- Only invoke tools when new workspace evidence is needed; avoid redundant reads."
            }
        }
    }
}

/// Accumulates runtime prompt-friction observations to drive `/refine-prompt`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromptFrictionLog {
    counts: BTreeMap<FrictionKind, usize>,
}

impl PromptFrictionLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, kind: FrictionKind) {
        *self.counts.entry(kind).or_insert(0) += 1;
    }

    pub fn count(&self, kind: FrictionKind) -> usize {
        self.counts.get(&kind).copied().unwrap_or(0)
    }

    /// Generate a minimal, deduplicated Markdown addendum for `existing_profile`
    /// covering every friction category that occurred at least `min_occurrences` times.
    ///
    /// Returns `None` when no new rules are needed.
    pub fn propose_profile_patch(
        &self,
        existing_profile: &str,
        min_occurrences: usize,
    ) -> Option<String> {
        let mut additions = Vec::new();
        for (kind, count) in &self.counts {
            if *count >= min_occurrences {
                let line = kind.rule_line();
                if !existing_profile.contains(line) {
                    additions.push(line);
                }
            }
        }
        if additions.is_empty() {
            return None;
        }
        let mut patch = String::from("## Refined Rules (evidence-backed)\n");
        for line in additions {
            patch.push_str(line);
            patch.push('\n');
        }
        Some(patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommends_orchestrator_tuning_when_rollbacks_spike() {
        let metrics = OrchestratorMetrics {
            turns: 10,
            mode_switches: 6,
            failure_rollbacks: 4,
            step_rollbacks: 3,
            total_tokens: 50_000,
        };
        let rec = metrics.suggest_tuning(12, 2);
        assert_eq!(rec.suggested_max_steps, 20);
        assert_eq!(rec.suggested_max_consecutive_failures, 1);
        assert_eq!(rec.reasons.len(), 2);
    }

    #[test]
    fn proposes_minimal_deduplicated_prompt_patch() {
        let mut log = PromptFrictionLog::new();
        log.record(FrictionKind::PlanWriteViolation);
        log.record(FrictionKind::PlanWriteViolation);
        log.record(FrictionKind::VerboseOpening);

        let existing = "# Coder Profile\n- Be concise.\n";
        let patch = log.propose_profile_patch(existing, 2).expect("patch");
        assert!(patch.contains("exit_plan_mode"));
        assert!(!patch.contains("Skip conversational preambles"));

        // Applying the patch again produces no duplicate diff.
        let updated = format!("{existing}\n{patch}");
        assert!(log.propose_profile_patch(&updated, 2).is_none());
    }
}
