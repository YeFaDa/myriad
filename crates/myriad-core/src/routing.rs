//! Planning ownership and delegation are independent. A route lives for one goal.
use serde::{Deserialize, Serialize};

pub const CHOICES: &[(&str, &str, &str)] = &[
    (
        "auto",
        "Auto",
        "Choose how to work and adapt as the task unfolds",
    ),
    ("solo", "Solo", "Keep the work with one agent"),
    ("plan", "Plan first", "Make a plan, then carry it out"),
    (
        "parallel",
        "Parallel",
        "Split independent tasks between workers",
    ),
    (
        "compare",
        "Compare",
        "Try two solutions in separate Git worktrees",
    ),
];

/// A single-turn override. The control prefix is never sent to the model.
pub fn command(input: &str) -> anyhow::Result<(Option<&str>, &str)> {
    let raw = input.trim_start();
    let mut parts = raw.splitn(2, char::is_whitespace);
    if parts.next() != Some("/route") {
        return Ok((None, input));
    }
    let mut args = parts
        .next()
        .unwrap_or_default()
        .trim_start()
        .splitn(2, char::is_whitespace);
    let name = args.next().unwrap_or_default();
    let goal = args.next().unwrap_or_default().trim_start();
    anyhow::ensure!(
        CHOICES.iter().any(|c| c.0 == name) && !goal.is_empty(),
        "Usage: /route auto|solo|plan|parallel|compare <goal>"
    );
    Ok((Some(name), goal))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Direct,
    Plan,
    Parallel,
    Hierarchical,
    Compete,
}
fn sequential_goal(text: &str) -> bool {
    [
        "串行",
        "不要并行",
        "不能并行",
        "不并行",
        "无需并行",
        "禁止并行",
        "不要委派",
        "do not delegate",
        "avoid parallel",
        "依次",
        "依赖上一步",
        "sequential",
        "do not parallel",
        "one at a time",
        "depends on",
        "no parallel",
    ]
    .iter()
    .any(|word| text.contains(word))
}

impl Strategy {
    pub fn choose(goal: &str, serial: bool) -> Self {
        let text = goal.to_lowercase();
        let has = |terms: &[&str]| terms.iter().any(|s| text.contains(s));
        let sequential = sequential_goal(&text);
        let parallel = !sequential
            && has(&[
                "parallel",
                "independent",
                "并行",
                "互不依赖",
                "独立模块",
                "分别处理",
            ]);
        let plan = text.chars().count() > 320
            || has(&[
                "refactor",
                "migration",
                "redesign",
                "重构",
                "迁移",
                "跨模块",
                "架构",
                "多阶段",
            ]);
        let compete = !sequential
            && has(&[
                "competing approaches",
                "compare implementations",
                "候选实现",
                "竞争方案",
                "两种实现",
            ]);
        if serial && (parallel || compete) {
            return Self::Plan;
        }
        if compete {
            return Self::Compete;
        }
        match (plan, parallel) {
            (false, false) => Self::Direct,
            (true, false) => Self::Plan,
            (false, true) => Self::Parallel,
            (true, true) => Self::Hierarchical,
        }
    }
    pub fn plans(self) -> bool {
        matches!(self, Self::Plan | Self::Hierarchical)
    }
    pub fn guidance(self) -> &'static str {
        match self {
            Self::Direct => "Handle directly without delegation.",
            Self::Plan => "Plan and verify serially. Keep dependent changes with one executor.",
            Self::Parallel | Self::Hierarchical => {
                "In Plan, identify dependencies and keep any investigation read-only. In Execute, delegate independent subtasks via Swarm. Use Subagent for a bounded question. Keep dependencies serial. The lead owns integration, verification and the final answer."
            }
            Self::Compete => {
                "In Plan, define shared acceptance checks without implementing. In Execute, spawn two competing Swarm workers in separate Git worktrees. Wait, use action=compare, and inspect both reports. Verify only the chosen candidate if implementation was requested. For comparison alone do not merge."
            }
        }
    }
}

/// Planning belongs to the orchestrator. This state only controls delegation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Lead,
    Parallel,
    Compare,
    Integrate,
}

#[derive(Debug, Clone)]
pub struct Route {
    work: Work,
    source: &'static str,
    reason: &'static str,
    pub serial: bool,
    pub planned: bool,
    dynamic: bool,
    failures: u8,
    git: bool,
}

impl Route {
    pub fn select(
        goal: &str,
        requested: &str,
        orch: bool,
        history: bool,
        capacity: bool,
        git: bool,
    ) -> Self {
        let auto = requested == "auto";
        let inferred = Strategy::choose(goal, false);
        let initial = match requested {
            "solo" => Strategy::Direct,
            "parallel" => Strategy::Parallel,
            "compare" => Strategy::Compete,
            _ => inferred,
        };
        let mut planned = orch || requested == "plan" || (requested != "solo" && inferred.plans());
        let mut work = match initial {
            Strategy::Direct | Strategy::Plan => Work::Lead,
            Strategy::Parallel | Strategy::Hierarchical => Work::Parallel,
            Strategy::Compete => Work::Compare,
        };
        let mut reason = if !auto {
            "Selected for this turn"
        } else {
            match initial {
                Strategy::Direct => "No independent work identified",
                Strategy::Plan => "Multi-step or cross-module change",
                Strategy::Parallel => "Independent work can run together",
                Strategy::Hierarchical => "Plan dependencies before splitting work",
                Strategy::Compete => "Compare alternative implementations",
            }
        };
        let mut serial = requested == "solo"
            || ((auto || requested == "plan") && sequential_goal(&goal.to_lowercase()));
        if work != Work::Lead {
            let fallback = if !capacity {
                Some("Fewer than two worker slots available")
            } else if work == Work::Compare && !git {
                Some("Comparison needs a Git worktree")
            } else if (auto || requested == "plan") && history {
                Some("Two recent integration checks failed")
            } else {
                None
            };
            if let Some(why) = fallback {
                planned |= work == Work::Compare || history;
                work = Work::Lead;
                serial = true;
                reason = why;
            }
        }
        Self {
            work,
            planned,
            serial,
            git,
            failures: 0,
            dynamic: !serial,
            source: if auto { "Auto" } else { "Manual" },
            reason,
        }
    }

    pub fn guidance(&self) -> &'static str {
        match self.work {
            Work::Lead if self.planned => Strategy::Plan.guidance(),
            Work::Lead => Strategy::Direct.guidance(),
            Work::Parallel => Strategy::Parallel.guidance(),
            Work::Compare => Strategy::Compete.guidance(),
            Work::Integrate => {
                "No new workers. Collect outstanding results, inspect failures and finish with the lead. Only integrate a passing candidate if implementation was requested. Never merge for comparison alone."
            }
        }
    }

    pub fn integrating(&self) -> bool {
        self.work == Work::Integrate
    }

    pub fn blocks_new_worker(&self, tool: &str, args: &serde_json::Value) -> bool {
        self.integrating() && (tool == "Subagent" || (tool == "Swarm" && args["action"] == "spawn"))
    }

    /// Enforce serial and integration limits at dispatch time so tool schemas stay cache-stable.
    pub fn dispatch_block_reason(
        &self,
        tool: &str,
        args: &serde_json::Value,
    ) -> Option<&'static str> {
        if self.serial && matches!(tool, "Subagent" | "Swarm") {
            Some("Routing is serial for this turn. Handle directly without delegation.")
        } else if self.blocks_new_worker(tool, args) {
            Some("Routing switched to lead review. Collect existing work without spawning more workers.")
        } else {
            None
        }
    }

    /// Acyclic within a goal. Never change model slots, permissions, or budgets.
    pub fn observe(
        &mut self,
        tool: &str,
        args: &serde_json::Value,
        result: &myriad_tools::registry::ToolResult,
        available: usize,
    ) -> bool {
        if !self.dynamic || self.work == Work::Integrate {
            return false;
        }
        let action = if tool == "Swarm" {
            args["action"].as_str().unwrap_or("")
        } else if tool == "Bash" && self.work == Work::Lead {
            "command"
        } else {
            return false;
        };
        let report = || serde_json::from_str::<serde_json::Value>(&result.content).ok();
        let (next, reason) = match action {
            "spawn" if result.is_error => (
                Work::Integrate,
                "Worker launch failed. Collect existing work",
            ),
            "wait" if !result.is_error && self.work == Work::Parallel => {
                let Some(data) = report() else { return false };
                let Some(rows) = data.as_object() else {
                    return false;
                };
                if rows.values().any(|v| v["state"] == "running")
                    || !rows.values().any(|v| v["state"] == "failed")
                {
                    return false;
                }
                (
                    Work::Integrate,
                    "Worker failed. Collect completed work and review locally",
                )
            }
            "compare" if !result.is_error => {
                let Some(data) = report() else { return false };
                let Some(rows) = data["candidates"].as_array().filter(|r| !r.is_empty()) else {
                    return false;
                };
                (
                    Work::Integrate,
                    if rows.iter().any(|row| row["passed"] == true) {
                        "Comparison complete. Review passing candidates"
                    } else {
                        "No candidate passed. Review failures locally"
                    },
                )
            }
            "command" | "check" | "verify" => {
                let failed = if action == "command" {
                    result.is_error && result.content.starts_with("exit code ")
                } else {
                    let Some(passed) = report().and_then(|v| v["passed"].as_bool()) else {
                        return false;
                    };
                    !passed
                };
                self.failures = if failed { self.failures + 1 } else { 0 };
                if self.failures < 2 {
                    return false;
                }
                if available < 2 {
                    (
                        Work::Integrate,
                        "Two failures and fewer than two available worker slots",
                    )
                } else if self.work == Work::Lead {
                    (
                        Work::Parallel,
                        "Two failures. Delegate independent investigation",
                    )
                } else if self.work == Work::Parallel && self.git {
                    (
                        Work::Compare,
                        "Two failed checks. Compare isolated alternatives",
                    )
                } else {
                    (Work::Integrate, "Repeated checks failed. Review locally")
                }
            }
            _ => return false,
        };
        self.source = "Adaptive";
        self.work = next;
        self.reason = reason;
        self.failures = 0;
        true
    }

    pub fn event(&self, phase: &str, model: &str) -> RouteEvent {
        let label = match self.work {
            Work::Lead if self.planned => "Plan → Execute",
            Work::Lead => "Solo",
            Work::Parallel if self.planned => "Plan + Parallel",
            Work::Parallel => "Parallel",
            Work::Compare if self.planned => "Plan + Compare",
            Work::Compare => "Compare",
            Work::Integrate => "Lead review",
        };
        RouteEvent {
            label: label.into(),
            source: self.source.into(),
            reason: self.reason.into(),
            phase: phase.into(),
            model: model.into(),
        }
    }
}

/// Shared by terminal, Web and daemon. This describes policy, not a worker count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteEvent {
    pub label: String,
    pub source: String,
    pub reason: String,
    pub phase: String,
    pub model: String,
}
impl RouteEvent {
    pub fn summary(&self) -> String {
        format!(
            "{} · {}  /  {} · {}  —  {}",
            self.source, self.label, self.phase, self.model, self.reason
        )
    }
}

#[test]
fn routes() {
    use Strategy::*;
    for (goal, expected) in [
        ("rename variable", Direct),
        ("重构接口", Plan),
        ("并行查看", Parallel),
        ("并行重构", Hierarchical),
        ("候选实现", Compete),
        ("不要并行，依次处理", Direct),
    ] {
        assert_eq!(Strategy::choose(goal, false), expected);
    }
    assert_eq!(Strategy::choose("并行重构", true), Plan);
    let fallback = Route::select("并行重构", "auto", false, true, true, true);
    assert!(fallback.serial && fallback.planned);
    assert_eq!(fallback.work, Work::Lead);
    assert_eq!(
        Route::select("x", "compare", true, false, true, true)
            .event("Plan", "p")
            .label,
        "Plan + Compare"
    );
    assert_eq!(
        Route::select("x", "parallel", true, false, true, true)
            .event("Plan", "p")
            .label,
        "Plan + Parallel"
    );
    assert!(Route::select("x", "compare", false, false, true, false).serial);
    assert!(Route::select("并行", "auto", false, false, false, true).serial);
    assert_eq!(
        Route::select("hi", "auto", false, true, true, true).work,
        Work::Lead
    );
    assert_eq!(
        command("/route parallel  中文\nmore").unwrap(),
        (Some("parallel"), "中文\nmore")
    );
    assert!(command("/route unknown goal").is_err());
    assert!(command("/route solo").is_err());
}

#[test]
fn dynamic_transitions_are_bounded_and_leave_cleanup_available() {
    use myriad_tools::registry::ToolResult;
    use serde_json::json;
    let mut r = Route::select("fix", "auto", true, false, true, true);
    let failure = ToolResult::error("exit code 1");
    assert!(!r.observe("Bash", &json!({}), &failure, 2));
    assert!(!r.observe("Bash", &json!({}), &ToolResult::ok("ok"), 2));
    assert!(!r.observe("Bash", &json!({}), &failure, 2));
    assert!(r.observe("Bash", &json!({}), &failure, 2));
    assert_eq!(r.event("Execute", "x").label, "Plan + Parallel");
    let check = json!({"action":"check"});
    let failed = ToolResult::ok(r#"{"passed":false}"#);
    assert!(!r.observe("Swarm", &check, &failed, 2));
    assert!(r.observe("Swarm", &check, &failed, 2));
    assert_eq!(r.event("Execute", "x").label, "Plan + Compare");
    assert!(r.observe(
        "Swarm",
        &json!({"action":"compare"}),
        &ToolResult::ok(r#"{"candidates":[{"passed":true}]}"#),
        2
    ));
    assert!(r.blocks_new_worker("Swarm", &json!({"action":"spawn"})));
    assert!(r.blocks_new_worker("Subagent", &json!({})));
    assert!(!r.blocks_new_worker("Swarm", &json!({"action":"wait"})));
    assert!(!r.observe("Swarm", &check, &failed, 2));
}

#[test]
fn dynamic_respects_fixed_choices_and_capacity() {
    use myriad_tools::registry::ToolResult;
    use serde_json::json;
    let mut solo = Route::select("parallel", "solo", false, false, true, true);
    assert!(solo.serial && !solo.dynamic);
    assert!(!solo.observe(
        "Swarm",
        &json!({"action":"spawn"}),
        &ToolResult::error("failed"),
        2
    ));
    assert!(Route::select("不要并行", "auto", false, false, true, true).serial);
    let planned = Route::select("并行处理", "plan", false, false, true, true);
    assert!(planned.dynamic && planned.planned && planned.work == Work::Parallel);
    assert!(command("/route solo+parallel fix").is_err());
    assert!(command("/route plan+parallel+dynamic fix").is_err());
    let mut route = Route::select("重构", "parallel", false, false, true, true);
    assert!(route.planned);
    for _ in 0..2 {
        route.observe(
            "Swarm",
            &json!({"action":"verify"}),
            &ToolResult::ok(r#"{"passed":false}"#),
            1,
        );
    }
    assert!(route.integrating());
}
