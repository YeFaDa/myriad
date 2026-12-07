//! Tool trait, registry and result types.

use async_trait::async_trait;
use serde_json::Value;

use crate::context::ToolContext;
use crate::hooks::HookDecision;

/// Description of a tool exposed to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Outcome of a tool invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// A callable tool.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult;
}

/// Fixed set of tools available to an agent.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// Registry containing the six core tools.
    pub fn core() -> Self {
        Self {
            tools: crate::tools::core_tools(),
        }
    }

    pub fn push(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(tool);
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|tool| tool.spec()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|tool| tool.spec().name).collect()
    }

    /// Execute `name` with `input`, returning an error result when unknown.
    pub async fn execute(&self, ctx: &ToolContext, name: &str, input: Value) -> ToolResult {
        if let HookDecision::Deny(reason) = ctx.hooks().run_pre_tool_use(name, &input) {
            return ToolResult::error(format!("blocked by PreToolUse hook: {reason}"));
        }
        match self.tools.iter().find(|tool| tool.spec().name == name) {
            Some(tool) => tool.run(ctx, input).await,
            None => ToolResult::error(format!("unknown tool `{name}`")),
        }
    }
}
