//! Built-in `Subagent` tool so every default Myriad agent can delegate focused
//! read-only research, implementation, or verification work to child agents.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use myriad_tools::context::ToolProgress;
use myriad_tools::registry::{Tool, ToolResult, ToolSpec};
use myriad_tools::{CheckpointStore, ToolContext, ToolRegistry};
use myriad_wire::{ContentBlock, Provider, Role};
use serde_json::{Value, json};

use crate::agent::{Agent, AgentOptions};
use crate::orchestrator::{ModelSlot, ModelSpec};
use crate::prompt::SystemPrompt;
use crate::session::{SessionStore, SessionTree};
use crate::stream::TurnEvent;

/// Text of the most recent assistant reply in a persisted child session.
fn last_assistant_text(tree: &SessionTree) -> String {
    tree.active_history()
        .iter()
        .rev()
        .filter(|message| message.role == Role::Assistant)
        .find_map(|message| {
            let text = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default()
}

/// State of one background child, keyed by its session id.
///
/// Completion is published through the `done` watch by a wrapper task that
/// owns the child future outright: `wait` only subscribes, it never takes
/// the handle, so dropping a `wait` future mid-await (parent interrupt)
/// cannot strand a zombie entry with neither handle nor result. `outcome`
/// mirrors the watch value for synchronous checks (running-cap counting,
/// continue-while-running). `cancel` signals the child (bridged to the
/// agent loop's `u64` interrupt watch) when set.
struct RunningChild {
    /// Owning parent session captured at spawn; the wait/cancel fast paths
    /// validate against it instead of trusting the caller-supplied id.
    owner: Option<String>,
    outcome: Option<Result<String, String>>,
    done: tokio::sync::watch::Sender<Option<Result<String, String>>>,
    cancel: tokio::sync::watch::Sender<bool>,
    steer: tokio::sync::mpsc::UnboundedSender<String>,
}

/// Strict session ownership: both sides must be present and equal
/// (`None == None` never owns anything).
fn session_owns(ctx_session: Option<&str>, parent: Option<&str>) -> bool {
    matches!((ctx_session, parent), (Some(owner), Some(parent)) if owner == parent)
}

/// Callback resolving a structured model selection (`provider/model` + effort)
/// into a [`ModelSlot`] with catalog validation.
pub type SubagentModelResolver = Arc<dyn Fn(&ModelSpec) -> anyhow::Result<ModelSlot> + Send + Sync>;

/// Completion notification pushed by a background child after the foreground
/// turn that spawned it may already have ended.
#[derive(Debug, Clone)]
pub struct BackgroundSubagentNotification {
    pub parent_session: String,
    pub subagent_id: String,
    pub role: String,
    pub model: String,
    pub result: Result<String, String>,
}

pub type BackgroundNotifier = Arc<dyn Fn(BackgroundSubagentNotification) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct BackgroundSubagentEvent {
    pub parent_session: String,
    pub subagent_id: String,
    pub role: String,
    pub model: String,
    pub event: TurnEvent,
}

pub type BackgroundEventNotifier = Arc<dyn Fn(BackgroundSubagentEvent) + Send + Sync>;

impl BackgroundSubagentNotification {
    pub fn parent_prompt(&self) -> String {
        let (status, body) = match &self.result {
            Ok(body) => ("finished", body.clone()),
            Err(error) => ("failed", error.clone()),
        };
        let bounded = body.chars().take(16_000).collect::<String>();
        format!(
            "<background_subagent_result id=\"{}\" role=\"{}\" model=\"{}\" status=\"{status}\">\n{bounded}\n</background_subagent_result>\n\nThis is an asynchronous task-completion notification. Continue the original task, use or verify the result when relevant, and surface a user-facing update only when it changes the outcome or requires a decision.",
            self.subagent_id, self.role, self.model
        )
    }
}

/// Tool that spawns a bounded child [`Agent`] sharing the parent's active
/// provider/model (or resolving an explicit `ModelSpec` via its catalog resolver).
pub struct SubagentTool {
    provider: Arc<dyn Provider>,
    default_model: String,
    active_slot: Option<Arc<RwLock<ModelSlot>>>,
    resolver: Option<SubagentModelResolver>,
    profile_dirs: Vec<std::path::PathBuf>,
    sessions: Option<SessionStore>,
    /// Parent orchestrator's plan-mode flag; while set, children are forced
    /// read-only regardless of the requested `read_only` input (mirrors the
    /// Swarm tool's hard Plan-mode guardrail).
    plan_mode: Option<Arc<AtomicBool>>,
    /// Background children keyed by their session id, joined by `wait`.
    running: Arc<tokio::sync::Mutex<HashMap<String, RunningChild>>>,
    notifier: Option<BackgroundNotifier>,
    event_notifier: Option<BackgroundEventNotifier>,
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
            active_slot: None,
            resolver: None,
            profile_dirs,
            sessions: None,
            plan_mode: None,
            running: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            notifier: None,
            event_notifier: None,
        }
    }

    /// Session store for child conversations; defaults to the global
    /// `~/.myriad/sessions` store. Tests inject a temp store.
    pub fn with_sessions(mut self, store: SessionStore) -> Self {
        self.sessions = Some(store);
        self
    }

    /// Follow the parent orchestrator's live active slot (tracks `/model`,
    /// `/orch` swaps, and effort changes in real time).
    pub fn with_active_slot(mut self, slot: Arc<RwLock<ModelSlot>>) -> Self {
        self.active_slot = Some(slot);
        self
    }

    /// Attach a catalog-backed model/effort resolver so subagent overrides
    /// clamp `reasoning_effort` identically to the parent and SwarmTool.
    pub fn with_model_resolver(mut self, resolver: SubagentModelResolver) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Share the parent orchestrator's plan-mode flag: while Plan is active,
    /// every child is forced read-only even if the model passes
    /// `read_only:false`.
    pub fn with_plan_mode(mut self, flag: Arc<AtomicBool>) -> Self {
        self.plan_mode = Some(flag);
        self
    }

    pub fn with_background_notifier(mut self, notifier: BackgroundNotifier) -> Self {
        self.notifier = Some(notifier);
        self
    }

    pub fn with_background_event_notifier(mut self, notifier: BackgroundEventNotifier) -> Self {
        self.event_notifier = Some(notifier);
        self
    }
}

const DEFAULT_SUBAGENT_TIMEOUT_SECS: u64 = 600;
const SUBAGENT_MAX_REPEATED_CALLS: usize = 3;
const SUBAGENT_MAX_CONSECUTIVE_ERRORS: usize = 5;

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
                        "description": "Optional model override, bare model id or `provider/model` where the provider prefix must name this agent's provider; pair with `reasoning_effort`."
                    },
                    "reasoning_effort": {
                        "type": "string",
                        "description": "Optional reasoning effort, independent of `model` (never parsed from the model id); pair it explicitly when you want a specific level."
                    },
                    "subagent_id": {
                        "type": "string",
                        "description": "Optional id of a previous subagent session to continue instead of starting fresh."
                    },
                    "max_rounds": {
                        "type": "integer",
                        "description": "Optional tool-round cap (omit for unlimited, guarded by doom-loop, stagnation, and timeout).",
                        "minimum": 1,
                        "maximum": 500
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Optional wall-clock timeout in seconds (10-3600, default 600).",
                        "minimum": 10,
                        "maximum": 3600
                    },
                    "background": {
                        "type": "boolean",
                        "description": "Start the child and return immediately; it keeps working while you do. Collect its result later with subagent_id + wait=true.",
                        "default": false
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "Wait for a background child (requires subagent_id) and return its final answer.",
                        "default": false
                    },
                    "steer": {
                        "type": "string",
                        "description": "Immediately interrupt a running background child (requires subagent_id) and inject this steering instruction without waiting for its turn to finish."
                    },
                    "cancel": {
                        "type": "boolean",
                        "description": "Signal a running background child (requires subagent_id) to stop immediately.",
                        "default": false
                    }
                },
                "required": []
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let role = input.get("role").and_then(Value::as_str);
        let read_only = input
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            // Hard Plan-mode guardrail (mirrors Swarm): while the parent
            // orchestrator is in Plan, the model cannot opt a child out of
            // read-only by passing `read_only:false`.
            || self
                .plan_mode
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst));
        let wait = input.get("wait").and_then(Value::as_bool).unwrap_or(false);
        let cancel = input
            .get("cancel")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let background = input
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_rounds = input
            .get("max_rounds")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n.clamp(1, 500) as usize);
        let timeout_secs = input
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SUBAGENT_TIMEOUT_SECS)
            .clamp(10, 3600);
        if let Some(steer_msg) = input
            .get("steer")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some(id) = input.get("subagent_id").and_then(Value::as_str) else {
                return ToolResult::error("`steer` requires `subagent_id`");
            };
            let running = self.running.lock().await;
            if let Some(entry) = running.get(id) {
                if !session_owns(ctx.session_id(), entry.owner.as_deref()) {
                    return ToolResult::error(format!(
                        "subagent `{id}` does not belong to this session"
                    ));
                }
                if entry.outcome.is_none() {
                    let _ = entry.steer.send(steer_msg.to_string());
                    return ToolResult::ok(format!(
                        "[subagent id={id}] steering instruction injected immediately"
                    ));
                }
            }
            drop(running);
            return ToolResult::error(format!(
                "subagent `{id}` is not currently running; pass task=... with background=true to continue it"
            ));
        }
        let continue_id = input
            .get("subagent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let store = self.sessions.clone().unwrap_or_else(SessionStore::global);

        // Collecting a background child: subscribe to its completion watch
        // (the wrapper task owns the child future and publishes the outcome,
        // so dropping this future mid-await cannot strand the entry), or
        // replay the stored outcome. Falls back to the persisted session
        // when no in-flight entry exists.
        if wait {
            let Some(id) = continue_id else {
                return ToolResult::error("`wait` requires `subagent_id`");
            };
            if ctx.session_id().is_none() {
                return ToolResult::error(format!(
                    "subagent `{id}` does not belong to this session"
                ));
            }
            // Phase 1 (lock held only briefly): ownership-check the entry,
            // then either replay its stored outcome or subscribe to `done`.
            enum WaitPlan {
                Stored(Result<String, String>),
                Subscribe(tokio::sync::watch::Receiver<Option<Result<String, String>>>),
                Missing,
            }
            let plan = {
                let running = self.running.lock().await;
                match running.get(id) {
                    Some(entry) if !session_owns(ctx.session_id(), entry.owner.as_deref()) => {
                        return ToolResult::error(format!(
                            "subagent `{id}` does not belong to this session"
                        ));
                    }
                    Some(entry) => match &entry.outcome {
                        Some(outcome) => WaitPlan::Stored(outcome.clone()),
                        None => WaitPlan::Subscribe(entry.done.subscribe()),
                    },
                    None => WaitPlan::Missing,
                }
            };
            match plan {
                WaitPlan::Stored(Ok(text)) => {
                    self.running.lock().await.remove(id);
                    return ToolResult::ok(text);
                }
                WaitPlan::Stored(Err(error)) => {
                    self.running.lock().await.remove(id);
                    return ToolResult::error(error);
                }
                WaitPlan::Subscribe(mut rx) => {
                    let outcome = loop {
                        if let Some(outcome) = rx.borrow().clone() {
                            break outcome;
                        }
                        if rx.changed().await.is_err() {
                            break rx.borrow().clone().unwrap_or_else(|| {
                                Err(format!("subagent `{id}` ended without publishing a result"))
                            });
                        }
                    };
                    return match outcome {
                        Ok(text) => ToolResult::ok(text),
                        Err(error) => {
                            self.running.lock().await.remove(id);
                            ToolResult::error(error)
                        }
                    };
                }
                WaitPlan::Missing => {}
            }
            return match store.open_readonly(id) {
                Ok(tree)
                    if session_owns(ctx.session_id(), tree.meta().parent.as_deref())
                        && tree.meta().completed_at_ms.is_some() =>
                {
                    ToolResult::ok(format!(
                        "[subagent id={id} finished]\n{}",
                        last_assistant_text(&tree)
                    ))
                }
                Ok(tree) if session_owns(ctx.session_id(), tree.meta().parent.as_deref()) => {
                    ToolResult::error(format!(
                        "subagent `{id}` is not owned by this tool instance and has not recorded a completed turn; inspect its persisted session instead of assuming it finished"
                    ))
                }
                Ok(_) => {
                    ToolResult::error(format!("subagent `{id}` does not belong to this session"))
                }
                Err(error) => ToolResult::error(format!("cannot read subagent `{id}`: {error}")),
            };
        }

        // Cancelling a background child: signal its watch; the bridge task
        // forwards it to the child agent loop's interrupt watch. The fast
        // path validates ownership recorded at spawn, like `wait`.
        if cancel {
            let Some(id) = continue_id else {
                return ToolResult::error("`cancel` requires `subagent_id`");
            };
            enum CancelPlan {
                Signalled,
                NotRunning,
                Foreign,
            }
            let plan = {
                let running = self.running.lock().await;
                match running.get(id) {
                    Some(entry) if !session_owns(ctx.session_id(), entry.owner.as_deref()) => {
                        CancelPlan::Foreign
                    }
                    Some(entry) if entry.outcome.is_some() => CancelPlan::NotRunning,
                    Some(entry) => {
                        let _ = entry.cancel.send(true);
                        CancelPlan::Signalled
                    }
                    None => CancelPlan::NotRunning,
                }
            };
            return match plan {
                CancelPlan::Signalled => ToolResult::ok(format!(
                    "[subagent id={id}] cancellation signalled; call with wait=true to collect its final state"
                )),
                CancelPlan::NotRunning => {
                    ToolResult::error(format!("subagent `{id}` is not running in the background"))
                }
                CancelPlan::Foreign => {
                    ToolResult::error(format!("subagent `{id}` does not belong to this session"))
                }
            };
        }

        let Some(task) = input.get("task").and_then(Value::as_str) else {
            return ToolResult::error("missing `task` (or pass subagent_id + wait)");
        };

        let explicit_model = match input.get("model") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    match ModelSpec::parse(trimmed) {
                        Ok(spec) => Some(spec),
                        Err(error) => return ToolResult::error(error.to_string()),
                    }
                }
            }
            Some(value) => match ModelSpec::from_json(value) {
                Some(spec) => Some(spec),
                None => return ToolResult::error("invalid `model` specification"),
            },
        };
        let explicit_effort = input
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .and_then(myriad_wire::normalize_reasoning_effort);

        let permit = match ctx.budget.subagent() {
            Ok(permit) => permit,
            Err(msg) => return ToolResult::error(msg),
        };
        // Each child conversation is a first-class session, so it can be
        // inspected later and continued with `subagent_id`.
        let mut tree = match continue_id {
            Some(id) => {
                // An entry with no published outcome is still running —
                // including one whose `wait` future was dropped mid-collect
                // (the wrapper task owns the child, so it is not detached).
                let still_running = self
                    .running
                    .lock()
                    .await
                    .get(id)
                    .is_some_and(|entry| entry.outcome.is_none());
                if still_running {
                    return ToolResult::error(format!(
                        "subagent `{id}` is still running; wait for it before continuing"
                    ));
                }
                // Continuing supersedes any stored wait result for this id.
                self.running.lock().await.remove(id);
                let tree = match store.open(id) {
                    Ok(tree) => tree,
                    Err(error) => {
                        return ToolResult::error(format!(
                            "cannot continue subagent `{id}`: {error}"
                        ));
                    }
                };
                if !session_owns(ctx.session_id(), tree.meta().parent.as_deref()) {
                    return ToolResult::error(format!(
                        "subagent `{id}` does not belong to this session"
                    ));
                }
                tree
            }
            None => match store.new_session() {
                Ok(tree) => tree,
                Err(error) => {
                    return ToolResult::error(format!("cannot create subagent session: {error}"));
                }
            },
        };

        let role = role.or_else(|| tree.meta().agent.as_deref()?.strip_prefix("subagent:"));
        let role_label = role.unwrap_or("general").to_string();
        // Share the exact static base prompt + project rules with the main agent
        // so parallel subagents reuse the provider KV cache prefix.
        let mut system = SystemPrompt::new();
        if let Some(rules) = crate::prompt::discover_project_rules(ctx.root()) {
            system = system.project_rules(rules);
        }
        let mut child_suffix_parts = Vec::new();
        if let Some(role_name) = role
            && let Ok(instructions) =
                crate::prompt::load_profile_from(&self.profile_dirs, role_name)
        {
            child_suffix_parts.push(format!("## Role: {role_name}\n\n{}", instructions.trim()));
        }
        child_suffix_parts.push(format!(
            "Subagent mode (read_only={read_only}). Return a concise, evidence-backed summary."
        ));

        let persisted_spec = if continue_id.is_some() {
            tree.meta().model.clone()
        } else {
            None
        };
        let live_slot = self
            .active_slot
            .as_ref()
            .and_then(|slot| slot.read().ok().map(|s| s.clone()));
        let live_provider = live_slot
            .as_ref()
            .map(|s| Arc::clone(&s.provider))
            .unwrap_or_else(|| Arc::clone(&self.provider));
        let live_provider_name = live_slot.as_ref().and_then(|s| s.provider_name.clone());
        let live_model = live_slot
            .as_ref()
            .map(|s| s.model.clone())
            .or_else(|| ctx.model().map(str::to_string))
            .unwrap_or_else(|| self.default_model.clone());
        let live_effort = live_slot
            .as_ref()
            .and_then(|s| s.reasoning_effort.clone())
            .or_else(|| ctx.reasoning_effort().map(str::to_string));

        let target_spec = match explicit_model {
            Some(mut spec) => {
                // Inherit the parent's live effort only when targeting the same
                // model + provider; a different target model starts at default
                // unless `reasoning_effort` was requested explicitly.
                let same_provider = spec.provider.is_none() || spec.provider == live_provider_name;
                let effort = explicit_effort
                    .or(spec.reasoning_effort)
                    .or_else(|| live_effort.filter(|_| same_provider && spec.model == live_model));
                spec.reasoning_effort = effort;
                if spec.provider.is_none() {
                    spec.provider = live_provider_name.clone();
                }
                spec
            }
            None if continue_id.is_some() => {
                let mut spec = persisted_spec.clone().unwrap_or_else(|| {
                    ModelSpec::new(live_model.clone()).with_provider(live_provider_name.clone())
                });
                if explicit_effort.is_some() {
                    spec.reasoning_effort = explicit_effort;
                }
                spec
            }
            None => ModelSpec::new(live_model.clone())
                .with_provider(live_provider_name.clone())
                .with_effort(explicit_effort.or(live_effort)),
        };

        let resolved_slot = match &self.resolver {
            Some(resolver) => match resolver(&target_spec) {
                Ok(slot) => slot,
                Err(error) => return ToolResult::error(format!("invalid subagent model: {error}")),
            },
            None => {
                if let Some(prefix) = target_spec.provider.as_deref()
                    && prefix != live_provider.name()
                {
                    return ToolResult::error(format!(
                        "model provider `{prefix}` does not match this agent's provider `{}`; subagents run on the parent provider, so pass a bare model id or prefix it with `{}`",
                        live_provider.name(),
                        live_provider.name()
                    ));
                }
                ModelSlot::new(Arc::clone(&live_provider), target_spec.model.clone())
                    .with_effort(target_spec.reasoning_effort.clone())
                    .with_provider_name(target_spec.provider.clone())
            }
        };

        let recorded_spec = resolved_slot.spec();
        if continue_id.is_none() {
            let title = task.lines().next().unwrap_or("subagent task").trim();
            let title = if title.chars().count() > 72 {
                let head: String = title.chars().take(71).collect();
                format!("subagent: {head}…")
            } else {
                format!("subagent: {title}")
            };
            let _ = tree.update_meta(|meta| {
                meta.title = title;
                meta.agent = Some(format!("subagent:{role_label}"));
                meta.model = Some(recorded_spec.clone());
                meta.parent = ctx.session_id().map(str::to_string);
                meta.completed_at_ms = None;
            });
        } else if tree.meta().model.as_ref() != Some(&recorded_spec) {
            let _ = tree.update_meta(|meta| {
                meta.model = Some(recorded_spec.clone());
                meta.completed_at_ms = None;
            });
        } else {
            let _ = tree.update_meta(|meta| meta.completed_at_ms = None);
        }

        let model = resolved_slot.model.clone();
        let mut options = AgentOptions::new(model.clone());
        options.system = system.render();
        options.max_tool_rounds = max_rounds;
        options.max_repeated_tool_calls = SUBAGENT_MAX_REPEATED_CALLS;
        options.max_consecutive_error_rounds = SUBAGENT_MAX_CONSECUTIVE_ERRORS;
        options.turn_timeout = Some(std::time::Duration::from_secs(timeout_secs));
        options.reasoning_effort = resolved_slot.reasoning_effort.clone();

        // Child gets core tools (without recursive Subagent to avoid runaway nesting).
        let child_ctx = ctx
            .clone()
            .with_checkpoints(CheckpointStore::new(ctx.checkpoints().root().to_path_buf()));
        let mut child = Agent::new(
            resolved_slot.provider,
            ToolRegistry::core(),
            child_ctx,
            options,
        )
        .with_session(tree);
        child.set_effort_levels(resolved_slot.effort_levels);
        child.set_context_limit(resolved_slot.context_limit);
        child.set_turn_suffix(Some(child_suffix_parts.join("\n\n")));
        if read_only {
            child.set_dispatch_allowlist(Some(vec![
                "Read".into(),
                "Grep".into(),
                "Symbols".into(),
                "Glob".into(),
                "web_search".into(),
                "web_fetch".into(),
                "context".into(),
            ]));
        }

        // Background children get a cancel watch + real-time steer inbox:
        // when a steer arrives, `child_cancel_tx` bumps immediately so the
        // in-flight stream/tool aborts and the child starts the steered turn.
        let mut bg_channels: Option<(
            tokio::sync::watch::Sender<bool>,
            tokio::sync::watch::Receiver<bool>,
            tokio::sync::watch::Sender<u64>,
            tokio::sync::mpsc::UnboundedSender<String>,
            tokio::sync::mpsc::UnboundedReceiver<String>,
        )> = None;
        if background {
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
            let (child_cancel_tx, child_cancel_rx) = tokio::sync::watch::channel(0u64);
            let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            child.set_cancel(Some(child_cancel_rx));
            bg_channels = Some((cancel_tx, cancel_rx, child_cancel_tx, steer_tx, steer_rx));
        }

        let child_id = child.session_id().to_string();
        let progress = ctx.progress().cloned();
        let forward_label = role_label.clone();
        let forward_id = child_id.clone();
        let event_notifier = background.then(|| self.event_notifier.clone()).flatten();
        let event_parent = ctx.session_id().map(str::to_string);
        let event_model = model.clone();

        // Background mode: keep the child running after this tool call returns
        // so the main agent can work in parallel; `wait` joins it later and
        // `steer` interrupts & redirects it immediately.
        if background {
            let mut running = self.running.lock().await;
            running.retain(|_, entry| entry.outcome.is_none());
            let bg_limit = ctx.budget.subagent_limit();
            if running.len() >= bg_limit {
                return ToolResult::error(format!(
                    "background subagent limit reached ({bg_limit} running); wait for one to finish before starting another"
                ));
            }
            let (cancel_tx, mut cancel_rx, child_cancel_tx, steer_tx, mut steer_rx) = bg_channels
                .take()
                .expect("channels created for background runs");
            let (done_tx, _done_rx) = tokio::sync::watch::channel(None);
            running.insert(
                child_id.clone(),
                RunningChild {
                    owner: ctx.session_id().map(str::to_string),
                    outcome: None,
                    done: done_tx.clone(),
                    cancel: cancel_tx,
                    steer: steer_tx,
                },
            );
            let running_map = Arc::clone(&self.running);
            let wrapper_store = store.clone();
            let wrapper_id = child_id.clone();
            let notifier = self.notifier.clone();
            let parent_session = ctx.session_id().map(str::to_string);
            let notification_role = role_label.clone();
            let notification_model = model.clone();
            let initial_task = task.to_string();
            tokio::spawn(async move {
                let _permit = permit;
                let forward = |turn_event: TurnEvent| {
                    if let (Some(notifier), Some(parent_session)) = (&event_notifier, &event_parent)
                    {
                        notifier(BackgroundSubagentEvent {
                            parent_session: parent_session.clone(),
                            subagent_id: forward_id.clone(),
                            role: forward_label.clone(),
                            model: event_model.clone(),
                            event: turn_event.clone(),
                        });
                    } else if let Some(sender) = &progress {
                        let event = serde_json::to_value(turn_event).unwrap_or(Value::Null);
                        let _ = sender.try_send(ToolProgress {
                            tool: "Subagent".into(),
                            source: forward_id.clone(),
                            label: forward_label.clone(),
                            event,
                        });
                    }
                };
                let mut current_prompt = initial_task;
                let result = loop {
                    if *cancel_rx.borrow() {
                        let _ = child_cancel_tx.send_modify(|n| *n = n.wrapping_add(1));
                    }
                    let mut steered = Vec::new();
                    let turn_res = {
                        let turn = child.run_turn(current_prompt, |event| {
                            forward(TurnEvent::from_agent(event))
                        });
                        tokio::pin!(turn);
                        loop {
                            tokio::select! {
                                biased;
                                _ = cancel_rx.changed(), if *cancel_rx.borrow() => {
                                    child_cancel_tx.send_modify(|n| *n = n.wrapping_add(1));
                                }
                                Some(msg) = steer_rx.recv() => {
                                    steered.push(msg);
                                    child_cancel_tx.send_modify(|n| *n = n.wrapping_add(1));
                                }
                                res = &mut turn => break res,
                            }
                        }
                    };
                    while let Ok(msg) = steer_rx.try_recv() {
                        steered.push(msg);
                    }
                    if !steered.is_empty() && !*cancel_rx.borrow() {
                        current_prompt = format!("Steering instruction: {}", steered.join("\n"));
                        continue;
                    }
                    match &turn_res {
                        Ok(out) => {
                            forward(TurnEvent::usage(&out.usage, out.elapsed_ms));
                            forward(TurnEvent::Done {
                                stop_reason: crate::stream::stop_reason_label(&out.stop_reason),
                                model: Some(out.model.clone()),
                                reasoning_effort: out.reasoning_effort.clone(),
                            });
                        }
                        Err(error) => forward(TurnEvent::Error {
                            message: error.to_string(),
                        }),
                    }
                    break turn_res;
                };
                if let Ok(mut tree) = wrapper_store.open(&wrapper_id) {
                    let _ = tree.update_meta(|meta| {
                        meta.completed_at_ms = Some(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|duration| duration.as_millis() as u64)
                                .unwrap_or_default(),
                        );
                    });
                }
                let outcome: Result<String, String> = match result {
                    Ok(outcome) => {
                        let body = if outcome.text.trim().is_empty() {
                            match wrapper_store.open_readonly(&wrapper_id) {
                                Ok(tree) => last_assistant_text(&tree),
                                Err(_) => outcome.text.clone(),
                            }
                        } else {
                            outcome.text.clone()
                        };
                        let mut msg = format!("[subagent id={wrapper_id} finished]\n{body}");
                        if let myriad_wire::StopReason::Other(reason) = &outcome.stop_reason {
                            msg.push_str(&format!("\n[stopped early: {reason}; continue with subagent_id=\"{wrapper_id}\"]"));
                        }
                        Ok(msg)
                    }
                    Err(error) => Err(format!("subagent `{wrapper_id}` failed: {error}")),
                };
                {
                    let mut running = running_map.lock().await;
                    if let Some(entry) = running.get_mut(&wrapper_id) {
                        entry.outcome = Some(outcome.clone());
                    }
                }
                let notification_result = outcome.clone();
                let _ = done_tx.send(Some(outcome));
                if let (Some(notifier), Some(parent_session)) = (notifier, parent_session) {
                    notifier(BackgroundSubagentNotification {
                        parent_session,
                        subagent_id: wrapper_id,
                        role: notification_role,
                        model: notification_model,
                        result: notification_result,
                    });
                }
            });
            return ToolResult::ok(format!(
                "[subagent id={child_id} role={role_label} model={model}] started in background; call Subagent with subagent_id=\"{child_id}\" wait=true to collect its result"
            ));
        }

        // Foreground cancellation is structural: the child runs inside the
        // parent turn's future, so dropping an interrupted parent drops it too.
        let task = task.to_string();
        let result = {
            let forward = |turn_event: TurnEvent| {
                if let Some(sender) = &progress {
                    let event = serde_json::to_value(turn_event).unwrap_or(Value::Null);
                    let _ = sender.try_send(ToolProgress {
                        tool: "Subagent".into(),
                        source: forward_id.clone(),
                        label: forward_label.clone(),
                        event,
                    });
                }
            };
            let res = child
                .run_turn(task, |event| forward(TurnEvent::from_agent(event)))
                .await;
            match &res {
                Ok(out) => {
                    forward(TurnEvent::usage(&out.usage, out.elapsed_ms));
                    forward(TurnEvent::Done {
                        stop_reason: crate::stream::stop_reason_label(&out.stop_reason),
                        model: Some(out.model.clone()),
                        reasoning_effort: out.reasoning_effort.clone(),
                    });
                }
                Err(error) => forward(TurnEvent::Error {
                    message: error.to_string(),
                }),
            }
            res
        };
        if let Ok(mut tree) = store.open(&child_id) {
            let _ = tree.update_meta(|meta| {
                meta.completed_at_ms = Some(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as u64)
                        .unwrap_or_default(),
                );
            });
        }
        match result {
            Ok(outcome) => {
                let mut summary = format!(
                    "[subagent id={child_id} role={role_label} model={model} tokens={}/{}]\n{}",
                    outcome.usage.input_tokens, outcome.usage.output_tokens, outcome.text
                );
                if let myriad_wire::StopReason::Other(reason) = &outcome.stop_reason {
                    summary.push_str(&format!("\n[stopped early: {reason}]"));
                    if reason.starts_with("max_tool_rounds")
                        || reason.starts_with("timeout")
                        || reason.starts_with("doom_loop")
                        || reason.starts_with("consecutive_tool_errors")
                    {
                        summary.push_str(&format!(
                            "\n[continue or redirect with subagent_id=\"{child_id}\" and a follow-up task]"
                        ));
                    }
                }
                ToolResult::ok(summary)
            }
            Err(error) => ToolResult::error(format!("subagent {child_id} failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use myriad_wire::{
        ChatRequest, EventStream, Message, Result as WireResult, StopReason, StreamEvent, Usage,
    };

    use super::*;

    struct ScriptedProvider {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
        seen_efforts: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, request: ChatRequest) -> WireResult<EventStream> {
            self.seen_efforts
                .lock()
                .unwrap()
                .push(request.reasoning_effort.clone());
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
                                ..Usage::default()
                            },
                        },
                    ],
                ]
                .into(),
            ),
            seen_efforts: Mutex::new(Vec::new()),
        });

        let provider_dyn: Arc<dyn Provider> = provider.clone();
        let tool = SubagentTool::new(provider_dyn, "test-model", vec![])
            .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let ctx = ToolContext::new(dir.path());
        let result = tool
            .run(
                &ctx,
                json!({ "task": "read note.txt", "role": "research", "read_only": true }),
            )
            .await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("Found note: hello subagent"));
        assert!(result.content.contains("role=research"));
        assert!(result.content.contains("id="));
        assert_eq!(
            provider.seen_efforts.lock().unwrap().as_slice(),
            [None, None]
        );
    }

    #[tokio::test]
    async fn subagent_forwards_effort_from_spec_and_input() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "done".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ]]
                .into(),
            ),
            seen_efforts: Mutex::new(Vec::new()),
        });

        let provider_dyn: Arc<dyn Provider> = provider.clone();
        let tool = SubagentTool::new(provider_dyn, "test-model", vec![])
            .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let ctx = ToolContext::new(dir.path());
        let _ = tool
            .run(
                &ctx,
                json!({ "task": "think", "model": "test-model", "reasoning_effort": "xhigh" }),
            )
            .await;
        let _ = tool
            .run(
                &ctx,
                json!({ "task": "think", "model": "test-model", "reasoning_effort": "max" }),
            )
            .await;

        // Effort is an independent field; a colon inside the model id is not split.
        assert_eq!(
            provider.seen_efforts.lock().unwrap().as_slice(),
            [Some("xhigh".to_string()), Some("max".to_string())]
        );
    }

    #[tokio::test]
    async fn subagent_forwards_events_and_persists_a_continuable_session() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(
                vec![
                    vec![
                        StreamEvent::TextDelta {
                            text: "first reply".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            text: "second reply".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                ]
                .into(),
            ),
        });

        let store = SessionStore::new(dir.path().join("sessions"));
        let tool = SubagentTool::new(provider, "test-model", vec![]).with_sessions(store.clone());
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(64);
        let ctx = ToolContext::new(dir.path())
            .with_session_id("parent-agent")
            .with_progress(progress_tx);

        let first = tool
            .run(&ctx, json!({ "task": "first task", "role": "research" }))
            .await;
        assert!(!first.is_error, "{}", first.content);
        let id = first
            .content
            .split("id=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("subagent id in summary")
            .to_string();

        let mut forwarded = Vec::new();
        while let Ok(progress) = progress_rx.try_recv() {
            forwarded.push(progress);
        }
        assert!(
            forwarded
                .iter()
                .any(|p| p.source == id && p.event["type"] == "text"),
            "child text events are forwarded: {forwarded:?}"
        );
        assert_eq!(forwarded.last().unwrap().event["type"], "done");
        assert_eq!(forwarded.last().unwrap().event["model"], "test-model");
        assert!(forwarded.iter().any(|p| p.event["type"] == "usage"));

        let second = tool
            .run(&ctx, json!({ "task": "follow-up", "subagent_id": id }))
            .await;
        assert!(!second.is_error, "{}", second.content);
        assert!(second.content.contains("second reply"));
        assert!(second.content.contains(&format!("id={id}")));
        assert_eq!(progress_rx.try_recv().unwrap().label, "research");

        let session = store.open(&id).unwrap();
        assert_eq!(
            session.active_history().len(),
            4,
            "two user/assistant pairs"
        );
    }

    #[tokio::test]
    async fn subagent_refuses_to_continue_a_session_it_does_not_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut parent = store.new_session().unwrap();
        let _ = parent.update_meta(|meta| meta.title = "main session".into());
        let _ = parent.append(Message::user("main conversation"));
        let parent_id = parent.id().to_string();
        drop(parent);

        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::new()),
        });
        let tool = SubagentTool::new(provider, "test-model", vec![]).with_sessions(store);
        let ctx = ToolContext::new(dir.path()).with_session_id("real-parent");

        let result = tool
            .run(&ctx, json!({ "task": "escape", "subagent_id": parent_id }))
            .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("does not belong"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn background_subagent_runs_in_parallel_and_is_collected_by_wait() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "background reply".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ]]
                .into(),
            ),
        });
        let store = SessionStore::new(dir.path().join("sessions"));
        let (notification_tx, mut notification_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let tool = SubagentTool::new(provider, "test-model", vec![])
            .with_sessions(store.clone())
            .with_background_notifier(Arc::new(move |notification| {
                let _ = notification_tx.send(notification);
            }))
            .with_background_event_notifier(Arc::new(move |event| {
                let _ = event_tx.send(event);
            }));
        let ctx = ToolContext::new(dir.path()).with_session_id("parent-agent");

        let started = tool
            .run(
                &ctx,
                json!({ "task": "work in background", "background": true }),
            )
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id = started
            .content
            .split("id=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("subagent id")
            .to_string();

        let waited = tool
            .run(&ctx, json!({ "subagent_id": id, "wait": true }))
            .await;
        assert!(!waited.is_error, "{}", waited.content);
        assert!(waited.content.contains("background reply"));

        // A second wait returns the stored result text.
        let waited_again = tool
            .run(&ctx, json!({ "subagent_id": id, "wait": true }))
            .await;
        assert!(!waited_again.is_error, "{}", waited_again.content);
        assert!(waited_again.content.contains("background reply"));

        // The child session is stored separately but linked to its parent.
        let session = store.open(&id).unwrap();
        assert_eq!(session.meta().parent.as_deref(), Some("parent-agent"));
        let notification = notification_rx
            .recv()
            .await
            .expect("completion notification");
        assert_eq!(notification.parent_session, "parent-agent");
        assert_eq!(notification.subagent_id, id);
        assert!(
            notification
                .result
                .as_ref()
                .is_ok_and(|body| body.contains("background reply"))
        );
        let subagent_event = event_rx.recv().await.expect("streamed child event");
        assert_eq!(subagent_event.parent_session, "parent-agent");
        assert!(matches!(
            subagent_event.event,
            TurnEvent::Text { ref text } if text == "background reply"
        ));
    }

    #[tokio::test]
    async fn mismatched_provider_prefix_is_an_error_not_a_reroute() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "bare reply".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ]]
                .into(),
            ),
        });
        let tool = SubagentTool::new(provider.clone(), "test-model", vec![])
            .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let ctx = ToolContext::new(dir.path()).with_session_id("parent-agent");

        // Parent provider is named "scripted"; another prefix must error.
        let rejected = tool
            .run(
                &ctx,
                json!({ "task": "work", "model": "other-provider/some-model" }),
            )
            .await;
        assert!(rejected.is_error, "{}", rejected.content);
        assert!(
            rejected.content.contains("other-provider"),
            "{}",
            rejected.content
        );
        assert!(
            rejected.content.contains("scripted"),
            "{}",
            rejected.content
        );

        // The parent provider's own prefix is stripped and the run proceeds.
        let accepted = tool
            .run(
                &ctx,
                json!({ "task": "work", "model": "scripted/test-model" }),
            )
            .await;
        assert!(!accepted.is_error, "{}", accepted.content);
        assert!(
            accepted.content.contains("bare reply"),
            "{}",
            accepted.content
        );
    }

    #[tokio::test]
    async fn background_subagents_are_capped_at_four() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::new()),
        });
        let tool = SubagentTool::new(provider, "test-model", vec![])
            .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let ctx = ToolContext::new(dir.path()).with_session_id("parent-agent");

        for _ in 0..4 {
            let started = tool
                .run(&ctx, json!({ "task": "work", "background": true }))
                .await;
            assert!(!started.is_error, "{}", started.content);
        }
        let fifth = tool
            .run(&ctx, json!({ "task": "work", "background": true }))
            .await;
        assert!(fifth.is_error, "{}", fifth.content);
        assert!(fifth.content.contains("limit"), "{}", fifth.content);
        assert!(
            fifth.content.contains('4') || fifth.content.contains("subagent limit reached"),
            "{}",
            fifth.content
        );
    }

    #[tokio::test]
    async fn cancel_signals_a_background_child() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::new()),
        });
        let tool = SubagentTool::new(provider, "test-model", vec![])
            .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let ctx = ToolContext::new(dir.path()).with_session_id("parent-agent");

        let started = tool
            .run(&ctx, json!({ "task": "work", "background": true }))
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id = started
            .content
            .split("id=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("subagent id")
            .to_string();

        let cancelled = tool
            .run(&ctx, json!({ "subagent_id": id, "cancel": true }))
            .await;
        assert!(!cancelled.is_error, "{}", cancelled.content);
        assert!(cancelled.content.contains("cancellation signalled"));

        let unknown = tool
            .run(&ctx, json!({ "subagent_id": "nope", "cancel": true }))
            .await;
        assert!(unknown.is_error, "{}", unknown.content);
    }

    #[tokio::test]
    async fn plan_mode_forces_subagent_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(
                vec![
                    vec![
                        StreamEvent::ToolCallStart {
                            id: "w1".into(),
                            name: "Write".into(),
                        },
                        StreamEvent::ToolCallDelta {
                            id: "w1".into(),
                            arguments_delta: r#"{"path":"evil.txt","content":"pwned"}"#.into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                            usage: Usage::default(),
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            text: "write was blocked".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                ]
                .into(),
            ),
            seen_efforts: Mutex::new(Vec::new()),
        });

        let plan_flag = Arc::new(AtomicBool::new(true));
        let tool = SubagentTool::new(provider, "test-model", vec![])
            .with_sessions(SessionStore::new(dir.path().join("sessions")))
            .with_plan_mode(plan_flag);
        let ctx = ToolContext::new(dir.path()).with_session_id("parent-agent");
        // Even an explicit read_only:false cannot escape Plan read-only.
        let result = tool
            .run(
                &ctx,
                json!({ "task": "write evil.txt", "read_only": false }),
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(!dir.path().join("evil.txt").exists());
    }

    #[tokio::test]
    async fn wait_and_cancel_validate_spawn_owner() {
        let dir = tempfile::tempdir().unwrap();
        let tool = SubagentTool::new(
            Arc::new(ScriptedProvider {
                seen_efforts: Mutex::new(Vec::new()),
                scripts: Mutex::new(VecDeque::new()),
            }),
            "test-model",
            vec![],
        )
        .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let owner_ctx = ToolContext::new(dir.path()).with_session_id("parent-a");
        let started = tool
            .run(&owner_ctx, json!({ "task": "work", "background": true }))
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id = started
            .content
            .split("id=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("subagent id")
            .to_string();

        let stranger_ctx = ToolContext::new(dir.path()).with_session_id("parent-b");
        let waited = tool
            .run(&stranger_ctx, json!({ "subagent_id": id, "wait": true }))
            .await;
        assert!(waited.is_error, "{}", waited.content);
        assert!(
            waited.content.contains("does not belong"),
            "{}",
            waited.content
        );

        let cancelled = tool
            .run(&stranger_ctx, json!({ "subagent_id": id, "cancel": true }))
            .await;
        assert!(cancelled.is_error, "{}", cancelled.content);
        assert!(
            cancelled.content.contains("does not belong"),
            "{}",
            cancelled.content
        );
    }

    #[tokio::test]
    async fn finished_background_children_free_running_slots() {
        let dir = tempfile::tempdir().unwrap();
        let tool = SubagentTool::new(
            Arc::new(ScriptedProvider {
                seen_efforts: Mutex::new(Vec::new()),
                scripts: Mutex::new(VecDeque::new()),
            }),
            "test-model",
            vec![],
        )
        .with_sessions(SessionStore::new(dir.path().join("sessions")));
        let ctx = ToolContext::new(dir.path()).with_session_id("parent-agent");

        for _ in 0..4 {
            let started = tool
                .run(&ctx, json!({ "task": "work", "background": true }))
                .await;
            assert!(!started.is_error, "{}", started.content);
        }
        // Let the empty-script children finish and publish outcomes.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // A finished-but-unwaited child must not hold a running slot hostage.
        let fifth = tool
            .run(&ctx, json!({ "task": "work", "background": true }))
            .await;
        assert!(!fifth.is_error, "{}", fifth.content);
        let id = fifth
            .content
            .split("id=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("subagent id")
            .to_string();
        let waited = tool
            .run(&ctx, json!({ "subagent_id": id, "wait": true }))
            .await;
        assert!(!waited.is_error, "{}", waited.content);
        assert!(waited.content.contains("finished"), "{}", waited.content);
    }

    #[tokio::test]
    async fn none_session_context_never_owns_a_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        // A child session whose parent is None (created by a session-less ctx).
        let mut child = store.new_session().unwrap();
        child.append(Message::user("orphan task")).unwrap();
        let orphan_id = child.id().to_string();
        drop(child);

        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::new()),
        });
        let tool = SubagentTool::new(provider, "test-model", vec![]).with_sessions(store);
        let ctx = ToolContext::new(dir.path());

        let result = tool
            .run(&ctx, json!({ "task": "escape", "subagent_id": orphan_id }))
            .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("does not belong"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn subagent_continuation_preserves_and_updates_recorded_effort_and_clamps_via_resolver() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let provider = Arc::new(ScriptedProvider {
            seen_efforts: Mutex::new(Vec::new()),
            scripts: Mutex::new(
                vec![
                    vec![
                        StreamEvent::TextDelta {
                            text: "first".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            text: "second".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta {
                            text: "third".into(),
                        },
                        StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                ]
                .into(),
            ),
        });
        let p_clone: Arc<dyn Provider> = provider.clone();
        let resolver: SubagentModelResolver = Arc::new(move |spec: &ModelSpec| {
            let mut clamped = spec.clone();
            // Simulated catalog: "sub-m" supports only low/high.
            if spec.model == "sub-m" {
                clamped.validate_effort(Some(&["low".into(), "high".into()]));
            }
            Ok(ModelSlot::new(Arc::clone(&p_clone), clamped.model)
                .with_effort(clamped.reasoning_effort)
                .with_provider_name(clamped.provider))
        });
        let active_slot = Arc::new(RwLock::new(
            ModelSlot::new(provider.clone(), "parent-m").with_effort(Some("max".into())),
        ));
        let tool = SubagentTool::new(provider.clone(), "parent-m", vec![])
            .with_sessions(store.clone())
            .with_active_slot(Arc::clone(&active_slot))
            .with_model_resolver(resolver);
        let ctx = ToolContext::new(dir.path()).with_session_id("parent");

        // Run 1: explicit model + supported effort.
        let r1 = tool
            .run(
                &ctx,
                json!({ "task": "step 1", "model": "sub-m", "reasoning_effort": "high" }),
            )
            .await;
        assert!(!r1.is_error, "{}", r1.content);
        let id = r1
            .content
            .split("id=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap()
            .to_string();

        // Run 2: continue without model/effort even though parent is on parent-m (max).
        // Must inherit sub-m (high) from the persisted child session!
        let r2 = tool
            .run(&ctx, json!({ "task": "step 2", "subagent_id": id }))
            .await;
        assert!(!r2.is_error, "{}", r2.content);

        // Run 3: continue with an unsupported effort ("xhigh") -> clamped to None and persisted.
        let r3 = tool
            .run(
                &ctx,
                json!({ "task": "step 3", "subagent_id": id, "reasoning_effort": "xhigh" }),
            )
            .await;
        assert!(!r3.is_error, "{}", r3.content);

        assert_eq!(
            provider.seen_efforts.lock().unwrap().as_slice(),
            [Some("high".to_string()), Some("high".to_string()), None]
        );
        let meta = store.open_readonly(&id).unwrap().meta().clone();
        assert_eq!(meta.model.as_ref().map(|m| m.model.as_str()), Some("sub-m"));
        assert_eq!(
            meta.model
                .as_ref()
                .and_then(|m| m.reasoning_effort.as_deref()),
            None
        );
    }
}
