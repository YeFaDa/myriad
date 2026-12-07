//! Built-in `Subagent` tool so every default Myriad agent can delegate focused
//! read-only research, implementation, or verification work to child agents.

use std::sync::Arc;

use async_trait::async_trait;
use myriad_tools::registry::{Tool, ToolResult, ToolSpec};
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::Provider;
use serde_json::{Value, json};

use crate::agent::{Agent, AgentOptions};
use crate::prompt::SystemPrompt;

/// Tool that spawns a bounded child [`Agent`] sharing the parent's provider.
pub struct SubagentTool {
    provider: Arc<dyn Provider>,
    default_model: String,
    profile_dirs: Vec<std::path::PathBuf>,
}

impl SubagentTool {
    pub fn new(
        provider: Arc<dyn Provider>,
        default_model: impl Into<String>,
        profile_dirs: Vec<std::path::PathBuf>,
    ) -> Self {
        Self {
            provider,
            default_model: default_model.into(),
            profile_dirs,
        }
    }
}

#[async_trait]
impl Tool for SubagentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Subagent".into(),
            description: "Delegate a focused sub-task to an isolated child agent (e.g. codebase research, verification, or narrow implementation). Returns the child agent's final summary.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Clear, self-contained instructions for the child agent."
                    },
                    "role": {
                        "type": "string",
                        "description": "Optional role profile (architect, coder, cyber, verifier)."
                    },
                    "read_only": {
                        "type": "boolean",
                        "description": "When true (default), restrict the child agent to Read, Grep, and Glob.",
                        "default": true
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model override for this subagent."
                    }
                },
                "required": ["task"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(task) = input.get("task").and_then(Value::as_str) else {
            return ToolResult::error("missing `task`");
        };
        let role = input.get("role").and_then(Value::as_str);
        let read_only = input
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let model = input
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&self.default_model);

        let mut system = SystemPrompt::new();
        if let Some(role_name) = role
            && let Ok(instructions) = crate::prompt::load_profile_from(&self.profile_dirs, role_name)
        {
            system = system.role(role_name, instructions);
        }
        system = system.dynamic(format!(
            "Subagent mode (read_only={read_only}). Return a concise, evidence-backed summary."
        ));

        let mut options = AgentOptions::new(model);
        options.system = system.render();
        options.max_tool_rounds = 8;

        // Child gets core tools (without recursive Subagent to avoid runaway nesting).
        let mut child = Agent::new(
            Arc::clone(&self.provider),
            ToolRegistry::core(),
            ctx.clone(),
            options,
        );
        if read_only {
            child.set_allowlist(Some(vec![
                "Read".into(),
                "Grep".into(),
                "Glob".into(),
                "web_search".into(),
                "web_fetch".into(),
            ]));
        }

        match child.run_turn(task, |_| {}).await {
            Ok(outcome) => {
                let role_label = role.unwrap_or("general");
                ToolResult::ok(format!(
                    "[subagent:{role_label} model={model} tokens={}/{}]\n{}",
                    outcome.usage.input_tokens, outcome.usage.output_tokens, outcome.text
                ))
            }
            Err(error) => ToolResult::error(format!("subagent failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use myriad_wire::{ChatRequest, EventStream, Result as WireResult, StopReason, StreamEvent, Usage};

    use super::*;

    struct ScriptedProvider {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    #[tokio::test]
    async fn subagent_runs_read_only_task_and_returns_summary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello subagent\n").unwrap();

        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(
                vec![
                    vec![
                        StreamEvent::ToolCallStart {
                            id: "c1".into(),
                            name: "Read".into(),
                        },
                        StreamEvent::ToolCallDelta {
                            id: "c1".into(),
                            arguments_delta: r#"{"path":"note.txt"}"#.into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                            usage: Usage::default(),
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            text: "Found note: hello subagent".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage {
                                input_tokens: 10,
                                output_tokens: 5,
                            },
                        },
                    ],
                ]
                .into(),
            ),
        });

        let tool = SubagentTool::new(provider, "test-model", vec![]);
        let ctx = ToolContext::new(dir.path());
        let result = tool
            .run(
                &ctx,
                json!({ "task": "read note.txt", "role": "research", "read_only": true }),
            )
            .await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("Found note: hello subagent"));
        assert!(result.content.contains("subagent:research"));
    }
}
