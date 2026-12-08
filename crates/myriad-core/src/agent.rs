//! The single-agent turn loop.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

fn new_session_id() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("myriad-{stamp:x}-{seq:04x}")
}

use futures_util::StreamExt;
use myriad_tools::registry::ToolResult as LocalToolResult;
use myriad_tools::{CheckpointStore, FileBackup, ToolContext, ToolRegistry};
use myriad_wire::{
    ChatRequest, ContentBlock, Message, Provider, Role, StopReason, StreamEvent, ToolCall,
    ToolResult as WireToolResult, ToolSpec, Usage,
};

use crate::artifacts::ArtifactStore;
use crate::session::{SessionTree, TurnCheckpoint};

/// Static options for an [`Agent`].
#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub model: String,
    pub system: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<String>,
    pub max_tool_rounds: usize,
}

impl AgentOptions {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: crate::prompt::CODING_AGENT.to_string(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            max_tool_rounds: 16,
        }
    }
}

/// Incremental notifications emitted during a turn.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCallStarted {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    ToolCallFinished {
        id: String,
        name: String,
        arguments: serde_json::Value,
        result: LocalToolResult,
    },
}

/// Result of a completed turn.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub text: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
}

/// Result of a `/revert` or `/unrevert` operation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RevertOutcome {
    pub target_node_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub used_git_tree: bool,
    pub prefill_prompt: String,
}

#[derive(Debug, Clone)]
struct UndoSnapshot {
    previous_cursor: Option<String>,
    git_tree: Option<String>,
    files: Vec<FileBackup>,
}

/// A conversational agent bound to one provider, tool set and workspace.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    ctx: ToolContext,
    options: AgentOptions,
    session_id: String,
    session: SessionTree,
    artifacts: ArtifactStore,
    allowlist: Option<Vec<String>>,
    denylist: Option<Vec<String>>,
    turn_suffix: Option<String>,
    last_revert: Option<UndoSnapshot>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        ctx: ToolContext,
        options: AgentOptions,
    ) -> Self {
        let artifacts = ArtifactStore::new(ctx.root().join(".myriad/artifacts"));
        Self {
            provider,
            tools,
            ctx,
            options,
            session_id: new_session_id(),
            session: SessionTree::in_memory(),
            artifacts,
            allowlist: None,
            denylist: None,
            turn_suffix: None,
            last_revert: None,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    /// Restrict which tools may run and are advertised (used by Plan mode).
    pub fn set_allowlist(&mut self, tools: Option<Vec<String>>) {
        self.allowlist = tools;
    }

    /// Hide specific tools from schema and reject at dispatch (e.g. control tools when `/orch` is off).
    pub fn set_denylist(&mut self, tools: Option<Vec<String>>) {
        self.denylist = tools;
    }

    /// Dynamic suffix appended at the end of the system prompt (preserves static prefix cache).
    pub fn set_turn_suffix(&mut self, suffix: Option<String>) {
        self.turn_suffix = suffix;
    }

    pub fn reasoning_effort(&self) -> Option<&str> {
        self.options.reasoning_effort.as_deref()
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        self.options.reasoning_effort = effort;
    }

    pub fn set_provider(&mut self, provider: Arc<dyn Provider>) {
        self.provider = provider;
    }

    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    pub fn model(&self) -> &str {
        &self.options.model
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.options.model = model.into();
    }

    pub fn set_system(&mut self, system: impl Into<String>) {
        self.options.system = system.into();
    }

    pub fn tools_mut(&mut self) -> &mut ToolRegistry {
        &mut self.tools
    }

    /// Use a persistent (or pre-populated) session tree.
    pub fn with_session(mut self, session: SessionTree) -> Self {
        if !session.id().is_empty() {
            self.session_id = session.id().to_string();
        }
        self.session = session;
        self
    }

    /// Replace the active session tree (e.g. on `/resume` or `/new`).
    pub fn replace_session(&mut self, session: SessionTree) {
        self.session_id = if session.id().is_empty() {
            new_session_id()
        } else {
            session.id().to_string()
        };
        self.session = session;
        self.last_revert = None;
    }

    pub fn session(&self) -> &SessionTree {
        &self.session
    }

    /// Mutable session tree access (branching / rewinding the cursor).
    pub fn session_mut(&mut self) -> &mut SessionTree {
        &mut self.session
    }

    /// Active branch messages, oldest first.
    pub fn history(&self) -> Vec<Message> {
        self.session.active_history()
    }

    pub fn clear_history(&mut self) -> anyhow::Result<()> {
        self.session_id = new_session_id();
        self.last_revert = None;
        self.session.clear()
    }

    pub fn can_unrevert(&self) -> bool {
        self.last_revert.is_some()
    }

    /// Rewind the session to just before `user_node_id` and restore workspace files.
    pub fn revert_to_user_node(&mut self, user_node_id: &str) -> anyhow::Result<RevertOutcome> {
        let active_ids = self.session.active_node_ids();
        let Some(pos) = active_ids.iter().position(|id| id == user_node_id) else {
            anyhow::bail!("node `{user_node_id}` is not on the active branch");
        };
        let node = self
            .session
            .node(user_node_id)
            .ok_or_else(|| anyhow::anyhow!("unknown node `{user_node_id}`"))?
            .clone();
        anyhow::ensure!(
            node.message.role == Role::User,
            "can only revert to a user turn"
        );
        let prefill_prompt = node
            .message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        let mut turns_newest_first: Vec<Vec<FileBackup>> = Vec::new();
        let mut touched_paths: Vec<String> = Vec::new();
        for id in active_ids[pos..].iter().rev() {
            if let Some(ckpt) = self.session.checkpoint_for(id)
                && !ckpt.files.is_empty()
            {
                for f in &ckpt.files {
                    if !touched_paths.contains(&f.rel_path) {
                        touched_paths.push(f.rel_path.clone());
                    }
                }
                turns_newest_first.push(ckpt.files.clone());
            }
        }

        let target_git_tree = self
            .session
            .checkpoint_for(user_node_id)
            .and_then(|c| c.git_tree.clone());

        let undo = UndoSnapshot {
            previous_cursor: self.session.cursor().map(str::to_string),
            git_tree: CheckpointStore::capture_git_tree(
                self.ctx.root(),
                self.ctx.checkpoints().root(),
            ),
            files: self
                .ctx
                .checkpoints()
                .capture_files_state(self.ctx.root(), &touched_paths)?,
        };

        let report = if let Some(tree) = &target_git_tree {
            CheckpointStore::restore_git_tree(
                self.ctx.root(),
                self.ctx.checkpoints().root(),
                tree,
            )?
        } else {
            CheckpointStore::restore_files(self.ctx.root(), &turns_newest_first)?
        };

        self.session.rewind_to(node.parent.as_deref())?;
        self.last_revert = Some(undo);

        Ok(RevertOutcome {
            target_node_id: user_node_id.to_string(),
            restored_files: report.restored_files,
            deleted_files: report.deleted_files,
            used_git_tree: report.used_git_tree,
            prefill_prompt,
        })
    }

    /// Restore the conversation and workspace state from the most recent `/revert`.
    pub fn unrevert(&mut self) -> anyhow::Result<RevertOutcome> {
        let undo = self
            .last_revert
            .take()
            .ok_or_else(|| anyhow::anyhow!("nothing to unrevert"))?;
        let report = if let Some(tree) = &undo.git_tree {
            CheckpointStore::restore_git_tree(
                self.ctx.root(),
                self.ctx.checkpoints().root(),
                tree,
            )?
        } else {
            CheckpointStore::restore_files(self.ctx.root(), &[undo.files])?
        };
        self.session.rewind_to(undo.previous_cursor.as_deref())?;
        Ok(RevertOutcome {
            target_node_id: undo.previous_cursor.unwrap_or_default(),
            restored_files: report.restored_files,
            deleted_files: report.deleted_files,
            used_git_tree: report.used_git_tree,
            prefill_prompt: String::new(),
        })
    }

    /// Run one user turn, following tool calls until the model stops.
    pub async fn run_turn(
        &mut self,
        input: impl Into<String>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> anyhow::Result<TurnOutcome> {
        self.last_revert = None;
        let pre_git_tree = CheckpointStore::capture_git_tree(
            self.ctx.root(),
            self.ctx.checkpoints().root(),
        );
        self.ctx.checkpoints().begin_turn(self.ctx.root());
        let user_node_id = self.session.append(Message::user(input.into()))?;
        let timestamp_ms = self
            .session
            .node(&user_node_id)
            .map(|n| n.timestamp_ms)
            .unwrap_or(0);
        if pre_git_tree.is_some() {
            let _ = self.session.record_checkpoint(TurnCheckpoint {
                user_node_id: user_node_id.clone(),
                timestamp_ms,
                git_tree: pre_git_tree.clone(),
                files: Vec::new(),
            });
        }

        let res = self.run_turn_loop(&mut on_event).await;
        let files = self.ctx.checkpoints().finish_turn();
        if !files.is_empty() {
            let _ = self.session.record_checkpoint(TurnCheckpoint {
                user_node_id,
                timestamp_ms,
                git_tree: pre_git_tree,
                files,
            });
        }
        res
    }

    async fn run_turn_loop(
        &mut self,
        on_event: &mut impl FnMut(AgentEvent),
    ) -> anyhow::Result<TurnOutcome> {

        let mut rounds = 0;
        loop {
            rounds += 1;
            if rounds > self.options.max_tool_rounds {
                anyhow::bail!("exceeded {} tool rounds", self.options.max_tool_rounds);
            }

            let system = match &self.turn_suffix {
                Some(suffix) if !suffix.trim().is_empty() => {
                    format!("{}\n\n{}", self.options.system.trim_end(), suffix.trim())
                }
                _ => self.options.system.clone(),
            };
            let request = ChatRequest {
                model: self.options.model.clone(),
                system: Some(system),
                messages: self.session.active_history(),
                // Plan mode hides write tools from the schema as well as
                // rejecting them at dispatch time (defence in depth).
                tools: self
                    .tools
                    .specs()
                    .into_iter()
                    .filter(|spec| {
                        let allowed = match &self.allowlist {
                            Some(allowed) => allowed.iter().any(|name| name == &spec.name),
                            None => true,
                        };
                        let denied = match &self.denylist {
                            Some(denied) => denied.iter().any(|name| name == &spec.name),
                            None => false,
                        };
                        allowed && !denied
                    })
                    .map(|spec| ToolSpec {
                        name: spec.name,
                        description: spec.description,
                        input_schema: spec.input_schema,
                    })
                    .collect(),
                max_tokens: self.options.max_tokens,
                temperature: self.options.temperature,
                reasoning_effort: self.options.reasoning_effort.clone(),
                session_id: Some(self.session_id.clone()),
            };
            let mut stream = self.provider.stream(request).await?;

            let mut text = String::new();
            let mut thinking = String::new();
            let mut pending: Vec<PendingCall> = Vec::new();
            let mut by_id: HashMap<String, usize> = HashMap::new();
            let mut usage = Usage::default();
            let mut stop_reason = StopReason::EndTurn;

            while let Some(event) = stream.next().await {
                match event? {
                    StreamEvent::TextDelta { text: delta } => {
                        text.push_str(&delta);
                        on_event(AgentEvent::TextDelta(delta));
                    }
                    StreamEvent::ThinkingDelta { text: delta } => {
                        thinking.push_str(&delta);
                        on_event(AgentEvent::ThinkingDelta(delta));
                    }
                    StreamEvent::ToolCallStart { id, name } => {
                        by_id.insert(id.clone(), pending.len());
                        pending.push(PendingCall {
                            id,
                            name,
                            arguments: String::new(),
                        });
                    }
                    StreamEvent::ToolCallDelta {
                        id,
                        arguments_delta,
                    } => {
                        if let Some(index) = by_id.get(&id) {
                            pending[*index].arguments.push_str(&arguments_delta);
                        }
                    }
                    StreamEvent::Done {
                        stop_reason: reason,
                        usage: reported,
                    } => {
                        stop_reason = reason;
                        usage = reported;
                    }
                }
            }

            let mut blocks = Vec::new();
            if !thinking.is_empty() {
                blocks.push(ContentBlock::Thinking(thinking));
            }
            if !text.is_empty() {
                blocks.push(ContentBlock::Text(text.clone()));
            }

            let mut calls = Vec::new();
            for call in pending {
                let (arguments, parse_error) = if call.arguments.trim().is_empty() {
                    (serde_json::json!({}), None)
                } else {
                    match serde_json::from_str(&call.arguments) {
                        Ok(value) => (value, None),
                        Err(error) => (
                            serde_json::json!({}),
                            Some(format!("invalid tool arguments: {error}")),
                        ),
                    }
                };
                blocks.push(ContentBlock::ToolCall(ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: arguments.clone(),
                }));
                calls.push(Call {
                    id: call.id,
                    name: call.name,
                    arguments,
                    parse_error,
                });
            }
            self.session.append(Message::assistant(blocks))?;

            if calls.is_empty() {
                return Ok(TurnOutcome {
                    text,
                    usage,
                    stop_reason,
                });
            }

            // All tool results of this round go into a single message:
            // Anthropic rejects consecutive `user` messages, so parallel
            // tool calls must not produce one message per result.
            let mut result_blocks = Vec::new();
            for call in calls {
                let result = match call.parse_error {
                    Some(error) => LocalToolResult::error(error),
                    None => {
                        on_event(AgentEvent::ToolCallStarted {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        });
                        let is_allowed = match &self.allowlist {
                            Some(allowed) => allowed.iter().any(|name| name == &call.name),
                            None => true,
                        };
                        let is_denied = match &self.denylist {
                            Some(denied) => denied.iter().any(|name| name == &call.name),
                            None => false,
                        };
                        if !is_allowed || is_denied {
                            LocalToolResult::error(format!(
                                "tool `{}` is disabled in the current mode",
                                call.name
                            ))
                        } else {
                            self.tools
                                .execute(&self.ctx, &call.name, call.arguments.clone())
                                .await
                        }
                    }
                };
                on_event(AgentEvent::ToolCallFinished {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    result: result.clone(),
                });
                let stored = self
                    .artifacts
                    .externalize(&result.content)
                    .unwrap_or_else(|_| result.content.clone());
                result_blocks.push(ContentBlock::ToolResult(WireToolResult {
                    tool_call_id: call.id,
                    content: stored,
                    is_error: result.is_error,
                }));
            }
            self.session
                .append(Message::new(Role::Tool, result_blocks))?;
        }
    }
}

struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

struct Call {
    id: String,
    name: String,
    arguments: serde_json::Value,
    parse_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use myriad_wire::{EventStream, Result as WireResult};

    use super::*;

    /// Provider that replays scripted event sequences.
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
            let stream = futures_util::stream::iter(events.into_iter().map(Ok));
            Ok(Box::pin(stream))
        }
    }

    fn agent_with(scripts: Vec<Vec<StreamEvent>>, dir: &std::path::Path) -> Agent {
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(scripts.into()),
        });
        Agent::new(
            provider,
            ToolRegistry::core(),
            ToolContext::new(dir),
            AgentOptions::new("test-model"),
        )
    }

    #[tokio::test]
    async fn executes_tool_calls_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "call_1".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "call_1".into(),
                        arguments_delta: "{\"path\":\"a.txt\"}".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        text: "The file says hello.".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage {
                            input_tokens: 5,
                            output_tokens: 4,
                        },
                    },
                ],
            ],
            dir.path(),
        );

        let mut tool_finished = false;
        let outcome = agent
            .run_turn("read a.txt", |event| {
                if let AgentEvent::ToolCallFinished { result, .. } = event {
                    tool_finished = !result.is_error;
                }
            })
            .await
            .unwrap();

        assert!(tool_finished);
        assert_eq!(outcome.text, "The file says hello.");
        assert_eq!(outcome.usage.total(), 9);
        // user, assistant(tool call), tool result, assistant(text)
        assert_eq!(agent.history().len(), 4);
    }

    #[tokio::test]
    async fn reports_invalid_tool_arguments_as_error_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "call_1".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "call_1".into(),
                        arguments_delta: "{oops".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }],
            ],
            dir.path(),
        );
        let outcome = agent.run_turn("go", |_| {}).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        let history = agent.history();
        let tool_message = history
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool result");
        match &tool_message.content[0] {
            ContentBlock::ToolResult(result) => assert!(result.is_error),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn revert_and_unrevert_restore_files_and_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        std::fs::write(&target, "before").unwrap();

        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "Write".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: serde_json::json!({
                            "path": "note.txt",
                            "content": "after"
                        })
                        .to_string(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        text: "updated".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ],
            ],
            dir.path(),
        );

        agent.run_turn("update note", |_| {}).await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert_eq!(agent.history().len(), 4);

        let turn_id = agent.session().user_turns()[0].node_id.clone();
        let reverted = agent.revert_to_user_node(&turn_id).unwrap();
        assert_eq!(reverted.prefill_prompt, "update note");
        assert_eq!(reverted.restored_files, vec!["note.txt"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
        assert!(agent.history().is_empty());
        assert!(agent.can_unrevert());

        let unrev = agent.unrevert().unwrap();
        assert_eq!(unrev.restored_files, vec!["note.txt"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert_eq!(agent.history().len(), 4);
        assert!(!agent.can_unrevert());
    }
}
