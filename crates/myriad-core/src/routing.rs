//! Opt-in, deterministic task routing. Never override an explicit mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Direct,
    Plan,
    Parallel,
    Hierarchical,
    Compete,
}
impl Strategy {
    pub fn choose(goal: &str, serial: bool) -> Self {
        let text = goal.to_lowercase();
        let has = |terms: &[&str]| terms.iter().any(|s| text.contains(s));
        if !serial
            && has(&[
                "competing approaches",
                "compare implementations",
                "候选实现",
                "竞争方案",
            ])
        {
            return Self::Compete;
        }
        let parallel = !serial
            && has(&["parallel", "independent", "并行", "互不依赖", "独立模块"])
            && !has(&["串行", "不要并行", "sequential", "do not parallel"]);
        let plan = serial
            || text.chars().count() > 320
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
                "Use Swarm for independent tasks if available. Use isolated worktrees for edits. Serialize dependent work and verify integrations."
            }
            Self::Compete => {
                "For implementation work in Git, spawn two competing Swarm workers on separate worktrees. Wait, compare with action=compare, review their changes, and verify only the selected candidate. Do not merge if the user only requested comparison."
            }
        }
    }
}
#[test]
fn routes() {
    for (goal, expected) in [
        ("rename variable", Strategy::Direct),
        ("重构接口", Strategy::Plan),
        ("并行查看", Strategy::Parallel),
        ("并行重构", Strategy::Hierarchical),
        ("候选实现", Strategy::Compete),
    ] {
        assert_eq!(Strategy::choose(goal, false), expected)
    }
    assert_eq!(Strategy::choose("并行重构", true), Strategy::Plan);
}
