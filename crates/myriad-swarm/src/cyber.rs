//! Cyber & security audit workflow template: `Hunt -> Refute -> Verify`.
//!
//! 1. **Hunt**: parallel scouts discover candidate vulnerabilities/findings.
//! 2. **Refute**: independent adversarial refuters try to disprove false positives.
//! 3. **Verify**: only surviving findings are reproduced and verified with concrete PoC/tests.

use serde::{Deserialize, Serialize};

use crate::task::TaskGraph;

/// Severity of a security finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

/// Candidate issue produced during the `Hunt` phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub target: String,
    pub title: String,
    pub severity: Severity,
    pub evidence: String,
}

/// Adversarial review verdict produced during the `Refute` phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refutation {
    pub finding_id: String,
    pub refuted: bool,
    pub rationale: String,
}

/// Concrete reproduction outcome produced during the `Verify` phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub finding_id: String,
    pub confirmed: bool,
    pub repro_command: String,
}

/// Builds a 3-stage `Hunt -> Refute -> Verify` [`TaskGraph`] for `targets`.
pub fn build_audit_graph(targets: &[&str]) -> TaskGraph {
    let mut graph = TaskGraph::new();
    let mut hunt_ids = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        let hunt_id = format!("hunt-{}", idx + 1);
        graph.add(&hunt_id, format!("Hunt findings in {target}"), vec![]);
        let refute_id = format!("refute-{}", idx + 1);
        graph.add(
            &refute_id,
            format!("Adversarially refute findings from {hunt_id}"),
            vec![hunt_id.clone()],
        );
        let verify_id = format!("verify-{}", idx + 1);
        graph.add(
            &verify_id,
            format!("Verify surviving findings from {refute_id}"),
            vec![refute_id],
        );
        hunt_ids.push(hunt_id);
    }
    graph
}

/// Filter `findings` to only those NOT disproven by `refutations`.
pub fn surviving_findings<'a>(
    findings: &'a [Finding],
    refutations: &[Refutation],
) -> Vec<&'a Finding> {
    findings
        .iter()
        .filter(|finding| {
            !refutations
                .iter()
                .any(|refutation| refutation.finding_id == finding.id && refutation.refuted)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_three_stage_audit_dag_and_filters_refuted_findings() {
        let graph = build_audit_graph(&["auth", "parser"]);
        assert_eq!(graph.len(), 6);
        let ready: Vec<&str> = graph.ready().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ready, vec!["hunt-1", "hunt-2"]);
        assert_eq!(graph.get("refute-1").unwrap().deps, vec!["hunt-1"]);
        assert_eq!(graph.get("verify-1").unwrap().deps, vec!["refute-1"]);

        let findings = vec![
            Finding {
                id: "F1".into(),
                target: "auth".into(),
                title: "Missing signature check".into(),
                severity: Severity::Critical,
                evidence: "auth.rs:42".into(),
            },
            Finding {
                id: "F2".into(),
                target: "parser".into(),
                title: "Possible overflow".into(),
                severity: Severity::Medium,
                evidence: "parser.rs:88".into(),
            },
        ];
        let refutations = vec![
            Refutation {
                finding_id: "F1".into(),
                refuted: false,
                rationale: "Reproducible with forged JWT".into(),
            },
            Refutation {
                finding_id: "F2".into(),
                refuted: true,
                rationale: "Guarded by checked_add on line 85".into(),
            },
        ];
        let survivors = surviving_findings(&findings, &refutations);
        assert_eq!(survivors.len(), 1);
        assert_eq!(survivors[0].id, "F1");
    }
}
