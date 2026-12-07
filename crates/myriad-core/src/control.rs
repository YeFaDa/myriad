//! Model-callable mode handoff tools.
//!
//! The tools only record intent: the orchestrator observes their results
//! after the turn and performs the actual Plan <-> Execute switch.

use async_trait::async_trait;
use myriad_tools::registry::Tool;
use myriad_tools::{ToolContext, ToolResult, ToolSpec};
use serde_json::{Value, json};

pub const ENTER_PLAN_MODE: &str = "enter_plan_mode";
pub const EXIT_PLAN_MODE: &str = "exit_plan_mode";

/// Ask the orchestrator to pause execution and re-plan.
pub struct EnterPlanMode;

#[async_trait]
impl Tool for EnterPlanMode {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: ENTER_PLAN_MODE.into(),
            description: "Pause execution and hand control back for review or re-planning when blocked, after repeated failures, or when a decision is needed.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "reason": { "type": "string", "description": "Why re-planning is needed (or handoff status report)." },
                    "report": { "type": "string", "description": "Optional status report of what succeeded, what failed, and what remains." }
                },
                "required": ["reason"]
            }),
        }
    }

    async fn run(&self, _ctx: &ToolContext, input: Value) -> ToolResult {
        let reason = input
            .get("reason")
            .and_then(Value::as_str)
            .or_else(|| input.get("report").and_then(Value::as_str))
            .unwrap_or("unspecified");
        ToolResult::ok(format!("plan mode requested: {reason}"))
    }
}

/// Hand an approved plan to the executor.
pub struct ExitPlanMode;

#[async_trait]
impl Tool for ExitPlanMode {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: EXIT_PLAN_MODE.into(),
            description: "Finish planning and hand the concrete plan to the executor model.".into(),
            input_schema: json!({
                "type": "object",
                "properties": { "plan": { "type": "string", "description": "Step-by-step plan to execute." } },
                "required": ["plan"]
            }),
        }
    }

    async fn run(&self, _ctx: &ToolContext, input: Value) -> ToolResult {
        let plan = input
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or("unspecified");
        ToolResult::ok(format!("execute mode requested with plan: {plan}"))
    }
}
