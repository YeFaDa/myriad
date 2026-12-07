//! REST + SSE surface of the web hub.
//!
//! Every route is a plain async function over [`WebState`], so the whole API is
//! unit-testable without binding a port (`dispatch` buffers streaming
//! responses, `route` returns them live).
//!
//! Locking discipline: the outer `WebState` mutex is never held across an
//! `await` that can block (network, daemon socket, a running turn), and the
//! orchestrator mutex is always acquired *after* it. A running turn therefore
//! never wedges the status, swarm or optimize routes.

use std::collections::HashSet;
use std::sync::Arc;

use myriad_core::agent::{Agent, AgentEvent, AgentOptions, TurnOutcome};
use myriad_core::config::ProviderConfig;
use myriad_core::optimizer::FrictionKind;
use myriad_core::orchestrator::{Guardrails, Mode, Orchestrator, OrchestratorError};
use myriad_core::prompt::SystemPrompt;
use myriad_core::session::SessionTree;
use myriad_core::stream::{TurnEvent, stop_reason_label};
use myriad_core::subagent::SubagentTool;
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::{ContentBlock, Message, Role};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use crate::http::{Request, Response, segments, sse_frame};
use crate::swarm::{DaemonClient, DaemonError};
use crate::{OrchSnapshot, WebState, ui};

/// Router entry point: maps one request to one response.
pub async fn route(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let owned = segments(&request.path);
    let path: Vec<&str> = owned.iter().map(String::as_str).collect();
    let method = request.method.as_str();

    match (method, path.as_slice()) {
        // ---- static shell -------------------------------------------------
        ("GET", []) => Response::full("200 OK", "text/html; charset=utf-8", ui::INDEX_HTML),
        ("GET", ["app.css"]) | ("GET", ["assets", "app.css"]) => {
            Response::full("200 OK", "text/css; charset=utf-8", ui::APP_CSS)
        }
        ("GET", ["app.js"]) | ("GET", ["assets", "js", "app.js"]) => {
            Response::full("200 OK", "text/javascript; charset=utf-8", ui::APP_JS)
        }
        ("GET", ["assets", "js", name]) => match ui::script(name) {
            Some(source) => Response::full("200 OK", "text/javascript; charset=utf-8", source),
            None => Response::error("404 Not Found", "unknown asset"),
        },
        ("GET", ["favicon.svg"]) => {
            Response::full("200 OK", "image/svg+xml", ui::FAVICON_SVG)
        }

        // ---- status / models / orchestrator -------------------------------
        ("GET", ["api", "status"]) => status(state).await,
        ("GET", ["api", "models"]) => models(state).await,
        ("POST", ["api", "orch"]) => orch(request, state).await,
        ("POST", ["api", "auth"]) => auth(request, state).await,
        ("POST", ["api", "vault", "remove"]) => vault_remove(request, state).await,

        // ---- chat ---------------------------------------------------------
        ("POST", ["api", "chat"]) => chat(request, state).await,
        ("POST", ["api", "chat", "stream"]) => chat_stream(request, state).await,

        // ---- sessions -----------------------------------------------------
        ("GET", ["api", "sessions"]) => sessions(state).await,
        ("POST", ["api", "session", "fork"]) => session_fork(request, state).await,
        ("POST", ["api", "session", "clear"]) => session_clear(state).await,

        // ---- swarm --------------------------------------------------------
        ("GET", ["api", "swarm"]) => swarm_legacy(state).await,
        ("GET", ["api", "swarm", "snapshot"]) => swarm_snapshot(request, state).await,
        ("POST", ["api", "swarm", "task"]) => swarm_task_add(request, state).await,
        ("POST", ["api", "swarm", "task", id, "transition"]) => {
            swarm_task_transition(request, state, id).await
        }
        ("GET", ["api", "swarm", "worker", id, "log"]) => worker_log(request, state, id).await,
        ("GET", ["api", "swarm", "worker", id, "diff"]) => worker_diff(state, id).await,
        ("POST", ["api", "swarm", "worker", id, action]) => {
            worker_action(request, state, id, action).await
        }

        // ---- self-optimization -------------------------------------------
        ("GET", ["api", "optimize"]) => optimize(state).await,
        ("POST", ["api", "compaction", "fold"]) => compaction_fold(request, state).await,
        ("POST", ["api", "compaction", "unfold"]) => compaction_unfold(request, state).await,

        _ => Response::error("404 Not Found", "not found"),
    }
}

/// Buffered router used by tests and scripts (drains SSE into a byte body).
pub async fn dispatch(
    method: &str,
    target: &str,
    body: &[u8],
    state: &Arc<Mutex<WebState>>,
) -> (&'static str, &'static str, Vec<u8>) {
    let request = Request::new(method, target, body.to_vec());
    match route(&request, state).await {
        Response::Full {
            status,
            content_type,
            body,
        } => (status, content_type, body),
        Response::Stream {
            status,
            content_type,
            mut chunks,
        } => {
            let mut buffer = Vec::new();
            while let Some(chunk) = chunks.recv().await {
                buffer.extend_from_slice(chunk.as_bytes());
            }
            (status, content_type, buffer)
        }
    }
}

// ---------------------------------------------------------------------------
// status / models / orchestrator
// ---------------------------------------------------------------------------

async fn status(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let (snapshot, busy) = match orchestrator.try_lock() {
        Ok(slot) => (OrchSnapshot::of(slot.as_ref()), false),
        Err(_) => (guard.cached_snapshot(), true),
    };
    Response::json(
        "200 OK",
        json!({
            "workspace": guard.workspace.display().to_string(),
            "socket": guard.socket_path.display().to_string(),
            "version": env!("CARGO_PKG_VERSION"),
            "busy": busy,
            "configured": snapshot.configured,
            "mode": snapshot.mode,
            "steps": snapshot.steps,
            "max_steps": snapshot.max_steps,
            "max_consecutive_failures": snapshot.max_consecutive_failures,
            "model": snapshot.model,
            "session_id": snapshot.session_id,
            "messages": snapshot.messages,
            "nodes": snapshot.nodes,
            "has_plan": snapshot.has_plan,
            "provider": guard.provider_config.as_ref().map(|cfg| cfg.base_url.clone()),
            "total_tokens": guard.metrics.total_tokens,
            "vault_providers": guard.vault().list().unwrap_or_default(),
            "active_playbook": guard.playbook.active().map(|entry| entry.version),
        }),
    )
}

async fn models(state: &Arc<Mutex<WebState>>) -> Response {
    let (config, resilience, current) = {
        let guard = state.lock().await;
        let orchestrator = Arc::clone(&guard.orchestrator);
        let current = orchestrator
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|orch| orch.agent().model().to_string()));
        (
            guard.provider_config.clone(),
            guard.resilience.clone(),
            current,
        )
    };
    let Some(config) = config else {
        return Response::json(
            "200 OK",
            json!({ "models": [], "current": current, "error": "no provider configured" }),
        );
    };
    match config.fetch_models(&resilience).await {
        Ok(models) => {
            state.lock().await.catalog = models.clone();
            Response::json("200 OK", json!({ "models": models, "current": current }))
        }
        Err(error) => Response::json(
            "502 Bad Gateway",
            json!({ "error": error.to_string(), "models": [], "current": current }),
        ),
    }
}

async fn orch(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let mut guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator.try_lock() else {
        return Response::error("409 Conflict", "a turn is in progress; retry shortly");
    };
    let Some(orch) = slot.as_mut() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };

    let mut message = None;
    if let Some(mode) = payload.get("mode").and_then(Value::as_str) {
        match mode {
            "plan" => {
                orch.set_mode(Mode::Plan);
                guard.metrics.mode_switches += 1;
                message = Some("switched to plan mode (read-only tools)".to_string());
            }
            "execute" => {
                orch.approve_plan();
                guard.metrics.mode_switches += 1;
                message = Some("plan approved: execute mode".to_string());
            }
            other => return Response::error("400 Bad Request", format!("unknown mode `{other}`")),
        }
    }

    if let Some(target) = payload.get("model").and_then(Value::as_str) {
        let config = guard.provider_config.clone();
        let resilience = guard.resilience.clone();
        let catalog = guard.catalog.clone();
        if let Some(config) = config {
            match config.build_for_model(target, &catalog, resilience) {
                Ok((provider, kind, endpoint)) => {
                    orch.agent_mut().set_provider(Arc::from(provider));
                    orch.agent_mut().set_model(target);
                    message = Some(format!(
                        "switched model -> {target} ({kind:?} @ {endpoint})"
                    ));
                }
                Err(error) => return Response::error("400 Bad Request", error.to_string()),
            }
        } else {
            return Response::error("503 Service Unavailable", "no provider configured");
        }
    }

    let snapshot = OrchSnapshot::of(Some(orch));
    drop(slot);
    guard.store_snapshot(snapshot.clone());
    Response::json(
        "200 OK",
        json!({ "ok": true, "message": message, "mode": snapshot.mode, "model": snapshot.model }),
    )
}

async fn auth(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let api_key = payload
        .get("api_key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if provider.is_empty() || api_key.is_empty() {
        return Response::error("400 Bad Request", "provider and api_key are required");
    }

    let mut guard = state.lock().await;
    let orchestrator_slot = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator_slot.try_lock() else {
        return Response::error("409 Conflict", "a turn is in progress; retry shortly");
    };
    if let Err(error) = guard.vault().set(&provider, &api_key) {
        return Response::error("500 Internal Server Error", error.to_string());
    }

    let Some(config) = ProviderConfig::preset(&provider) else {
        return Response::json(
            "200 OK",
            json!({
                "message": format!("Saved encrypted key for `{provider}` in the local vault."),
                "activated": false,
            }),
        );
    };

    let built = match config.build_with(guard.resilience.clone()) {
        Ok(built) => built,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let provider_arc: Arc<dyn myriad_wire::Provider> = Arc::from(built);
    let mut tools = ToolRegistry::core();
    tools.push(Box::new(SubagentTool::new(
        Arc::clone(&provider_arc),
        &config.model,
        vec![guard.workspace.join("profiles")],
    )));
    let mut options = AgentOptions::new(&config.model);
    options.system = SystemPrompt::new()
        .dynamic(format!("Workspace: {}", guard.workspace.display()))
        .render();
    let agent = Agent::new(
        provider_arc,
        tools,
        ToolContext::new(&guard.workspace),
        options,
    );
    let orchestrator = Orchestrator::new(agent, Guardrails::default());
    let snapshot = OrchSnapshot::of(Some(&orchestrator));
    *slot = Some(orchestrator);
    drop(slot);

    guard.provider_config = Some(config.clone());
    guard.catalog.clear();
    guard.store_snapshot(snapshot.clone());
    Response::json(
        "200 OK",
        json!({
            "message": format!(
                "Saved encrypted key for `{provider}` and activated model `{}`.",
                config.model
            ),
            "activated": true,
            "model": snapshot.model,
            "mode": snapshot.mode,
        }),
    )
}

async fn vault_remove(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if provider.is_empty() {
        return Response::error("400 Bad Request", "provider is required");
    }
    let guard = state.lock().await;
    match guard.vault().remove(&provider) {
        Ok(removed) => Response::json(
            "200 OK",
            json!({
                "removed": removed,
                "message": if removed {
                    format!("Removed `{provider}` from the local vault.")
                } else {
                    format!("No stored key for `{provider}`.")
                },
            }),
        ),
        Err(error) => Response::error("500 Internal Server Error", error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// chat
// ---------------------------------------------------------------------------

/// Outcome of one orchestrator turn plus the post-turn orchestrator state.
pub struct TurnReport {
    pub result: Result<TurnOutcome, String>,
    pub mode: String,
    pub model: String,
}

/// Drive one turn, forwarding every kernel event as a [`TurnEvent`].
///
/// `sink` receives `Mode` before and after the turn, every `AgentEvent`
/// conversion as it happens, then `Usage` + `Done` (or `Error`). The
/// orchestrator lock is held for the turn and released before any bookkeeping
/// that needs the outer state lock.
pub async fn run_turn(
    state: &Arc<Mutex<WebState>>,
    message: &str,
    sink: &mut (dyn FnMut(TurnEvent) + Send),
) -> TurnReport {
    let orchestrator = Arc::clone(&state.lock().await.orchestrator);
    let mut slot = orchestrator.lock().await;
    let Some(orch) = slot.as_mut() else {
        let message = "no provider configured: add an API key in the Vault panel".to_string();
        sink(TurnEvent::Error {
            message: message.clone(),
        });
        return TurnReport {
            result: Err(message),
            mode: "offline".into(),
            model: "-".into(),
        };
    };

    orch.begin_user_turn();
    sink(TurnEvent::Mode {
        mode: orch.mode().to_string(),
    });
    let goal = message
        .strip_prefix("/plan ")
        .map(str::trim)
        .filter(|goal| !goal.is_empty());
    let mut is_plan_prefix = goal.is_some();
    let mut current_prompt = goal.unwrap_or(message).to_string();
    let mut result = Err(OrchestratorError::Agent(anyhow::anyhow!("not run")));

    for handoff_round in 0..=2 {
        result = {
            let mut forward = |event: AgentEvent| sink(TurnEvent::from_agent(event));
            if is_plan_prefix {
                orch.plan(&current_prompt, &mut forward).await
            } else {
                orch.turn(&current_prompt, &mut forward).await
            }
        };
        if result.is_ok()
            && orch.is_enabled()
            && handoff_round < 2
            && let Some(next_mode) = orch.take_last_handoff()
        {
            sink(TurnEvent::Mode {
                mode: next_mode.to_string(),
            });
            current_prompt = match next_mode {
                myriad_core::Mode::Execute => {
                    "Plan approved. Execute the plan in order and verify each check.".into()
                }
                myriad_core::Mode::Plan => {
                    "Review the execution report above and provide an updated continuation plan or final answer.".into()
                }
            };
            is_plan_prefix = false;
            continue;
        }
        break;
    }
    orch.finish_user_turn();

    let mode = orch.mode().to_string();
    let model = orch.agent().model().to_string();
    let snapshot = OrchSnapshot::of(Some(orch));
    let outcome = match result {
        Ok(outcome) => {
            sink(TurnEvent::Usage {
                input_tokens: outcome.usage.input_tokens,
                output_tokens: outcome.usage.output_tokens,
            });
            sink(TurnEvent::Mode {
                mode: mode.clone(),
            });
            sink(TurnEvent::Done {
                stop_reason: stop_reason_label(&outcome.stop_reason),
            });
            Ok(outcome)
        }
        Err(error) => {
            sink(TurnEvent::Mode {
                mode: mode.clone(),
            });
            sink(TurnEvent::Error {
                message: error.to_string(),
            });
            Err(error)
        }
    };
    drop(slot);

    {
        let mut guard = state.lock().await;
        guard.metrics.turns += 1;
        match &outcome {
            Ok(outcome) => {
                guard.metrics.total_tokens = guard
                    .metrics
                    .total_tokens
                    .saturating_add(outcome.usage.total());
            }
            Err(OrchestratorError::StepLimit { .. }) => guard.metrics.step_rollbacks += 1,
            Err(OrchestratorError::FailureLimit { .. }) => {
                guard.metrics.failure_rollbacks += 1;
                guard.friction.record(FrictionKind::InvalidToolArgs);
            }
            Err(OrchestratorError::Agent(_)) => {}
        }
        guard.store_snapshot(snapshot);
    }

    TurnReport {
        result: outcome.map_err(|error| error.to_string()),
        mode,
        model,
    }
}

async fn chat(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if message.is_empty() {
        return Response::error("400 Bad Request", "empty message");
    }

    let mut thinking = String::new();
    let mut tools = Vec::new();
    let mut sink = |event: TurnEvent| collect_event(event, &mut thinking, &mut tools);
    let report = run_turn(state, &message, &mut sink).await;

    match report.result {
        Ok(outcome) => Response::json(
            "200 OK",
            json!({
                "reply": outcome.text,
                "thinking": thinking,
                "tools": tools,
                "mode": report.mode,
                "model": report.model,
                "stop_reason": stop_reason_label(&outcome.stop_reason),
                "usage": {
                    "input_tokens": outcome.usage.input_tokens,
                    "output_tokens": outcome.usage.output_tokens,
                },
            }),
        ),
        Err(error) => Response::json("200 OK", json!({ "error": error })),
    }
}

/// Blocking-shaped collector kept for `POST /api/chat` (scripts and tests).
fn collect_event(event: TurnEvent, thinking: &mut String, tools: &mut Vec<String>) {
    match event {
        TurnEvent::Thinking { text } => thinking.push_str(&text),
        TurnEvent::ToolFinished {
            name,
            is_error,
            bytes,
            ..
        } => tools.push(format!(
            "{name} -> {} ({bytes} bytes)",
            if is_error { "error" } else { "ok" }
        )),
        _ => {}
    }
}

/// Streaming chat: one `data: {TurnEvent}` frame per event, then close.
async fn chat_stream(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if message.is_empty() {
        return Response::error("400 Bad Request", "empty message");
    }

    let (sender, receiver) = mpsc::unbounded_channel::<String>();
    let state = Arc::clone(state);
    tokio::spawn(async move {
        // A dropped receiver (client gone) makes `send` fail; the turn still
        // finishes so metrics and the session tree stay consistent.
        let mut sink = |event: TurnEvent| {
            let _ = sender.send(sse_frame(&event));
        };
        let _ = run_turn(&state, &message, &mut sink).await;
    });
    Response::stream("200 OK", "text/event-stream", receiver)
}

// ---------------------------------------------------------------------------
// sessions
// ---------------------------------------------------------------------------

async fn sessions(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let Some(orch) = slot.as_ref() else {
        return Response::json(
            "200 OK",
            json!({ "configured": false, "session_id": Value::Null, "cursor": Value::Null, "nodes": [], "branches": [] }),
        );
    };
    Response::json("200 OK", session_payload(orch))
}

async fn session_fork(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let node_id = payload
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if node_id.is_empty() {
        return Response::error("400 Bad Request", "node_id is required");
    }

    let guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let Some(orch) = slot.as_mut() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    if let Err(error) = orch.agent_mut().session_mut().fork_to(&node_id) {
        return Response::error("400 Bad Request", error.to_string());
    }
    let snapshot = OrchSnapshot::of(Some(orch));
    let payload = session_payload(orch);
    drop(slot);
    guard.store_snapshot(snapshot);
    Response::json("200 OK", payload)
}

async fn session_clear(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let Some(orch) = slot.as_mut() else {
        return Response::json("200 OK", json!({ "ok": true, "configured": false }));
    };
    if let Err(error) = orch.agent_mut().clear_history() {
        return Response::error("500 Internal Server Error", error.to_string());
    }
    let snapshot = OrchSnapshot::of(Some(orch));
    drop(slot);
    guard.store_snapshot(snapshot);
    Response::json("200 OK", json!({ "ok": true }))
}

/// Flatten the branching session tree into nodes + branches for the rail.
fn session_payload(orch: &Orchestrator) -> Value {
    let session = orch.agent().session();
    let mut active = HashSet::new();
    let mut cursor = session.cursor().map(str::to_string);
    while let Some(id) = cursor {
        let Some(node) = session.node(&id) else {
            break;
        };
        active.insert(id);
        cursor = node.parent.clone();
    }

    let mut nodes = Vec::new();
    collect_nodes(session, None, 0, &active, &mut nodes);

    let parents: HashSet<&str> = nodes
        .iter()
        .filter_map(|node| node.parent.as_deref())
        .collect();
    let branches: Vec<Value> = nodes
        .iter()
        .filter(|node| !parents.contains(node.id.as_str()))
        .map(|leaf| branch_payload(session, leaf, &active))
        .collect();

    json!({
        "configured": true,
        "session_id": orch.agent().session_id(),
        "cursor": session.cursor(),
        "nodes": nodes,
        "branches": branches,
    })
}

struct NodeView {
    id: String,
    parent: Option<String>,
    role: &'static str,
    preview: String,
    timestamp_ms: u64,
    depth: usize,
    active: bool,
}

impl serde::Serialize for NodeView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = serializer.serialize_struct("NodeView", 7)?;
        out.serialize_field("id", &self.id)?;
        out.serialize_field("parent", &self.parent)?;
        out.serialize_field("role", self.role)?;
        out.serialize_field("preview", &self.preview)?;
        out.serialize_field("timestamp_ms", &self.timestamp_ms)?;
        out.serialize_field("depth", &self.depth)?;
        out.serialize_field("active", &self.active)?;
        out.end()
    }
}

fn collect_nodes(
    session: &SessionTree,
    parent: Option<&str>,
    depth: usize,
    active: &HashSet<String>,
    out: &mut Vec<NodeView>,
) {
    for node in session.children_of(parent) {
        out.push(NodeView {
            id: node.id.clone(),
            parent: node.parent.clone(),
            role: role_name(node.message.role),
            preview: message_preview(&node.message),
            timestamp_ms: node.timestamp_ms,
            depth,
            active: active.contains(&node.id),
        });
        collect_nodes(session, Some(&node.id), depth + 1, active, out);
    }
}

fn branch_payload(session: &SessionTree, leaf: &NodeView, active: &HashSet<String>) -> Value {
    let mut length = 0usize;
    let mut label: Option<String> = None;
    let mut cursor = Some(leaf.id.clone());
    let mut on_active_path = false;
    while let Some(id) = cursor {
        let Some(node) = session.node(&id) else {
            break;
        };
        length += 1;
        on_active_path |= active.contains(&id);
        if label.is_none() && node.message.role == Role::User {
            label = Some(message_preview(&node.message));
        }
        cursor = node.parent.clone();
    }
    json!({
        "leaf": leaf.id,
        "length": length,
        "label": label.unwrap_or_else(|| leaf.preview.clone()),
        "active": on_active_path,
        "timestamp_ms": leaf.timestamp_ms,
    })
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn message_preview(message: &Message) -> String {
    let mut text = String::new();
    for block in &message.content {
        match block {
            ContentBlock::Text(chunk) | ContentBlock::Thinking(chunk) => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(chunk);
            }
            ContentBlock::ToolCall(call) => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&call.name);
            }
            ContentBlock::ToolResult(_) => {}
        }
    }
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= 140 {
        return clean;
    }
    let head: String = clean.chars().take(139).collect();
    format!("{head}…")
}

// ---------------------------------------------------------------------------
// swarm
// ---------------------------------------------------------------------------

async fn daemon(state: &Arc<Mutex<WebState>>) -> DaemonClient {
    state.lock().await.daemon()
}

/// Raw daemon dump kept for scripts that already consume `GET /api/swarm`.
async fn swarm_legacy(state: &Arc<Mutex<WebState>>) -> Response {
    let client = daemon(state).await;
    let status = client.call("swarm.status", json!({})).await;
    let board = client.call("board.delta", json!({ "since": 0 })).await;
    Response::json(
        "200 OK",
        json!({
            "socket": client.socket().display().to_string(),
            "connected": status.is_ok(),
            "status": status.ok(),
            "board": board.ok(),
        }),
    )
}

async fn swarm_snapshot(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let since = request.query_u64("since").unwrap_or(0);
    let client = daemon(state).await;
    Response::json("200 OK", client.snapshot(since).await)
}

async fn swarm_task_add(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let id = string_field(&payload, "id");
    let title = string_field(&payload, "title");
    if id.is_empty() || title.is_empty() {
        return Response::error("400 Bad Request", "id and title are required");
    }
    let deps: Vec<String> = payload
        .get("deps")
        .and_then(Value::as_array)
        .map(|deps| {
            deps.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let client = daemon(state).await;
    daemon_response(
        client
            .call("task.add", json!({ "id": id, "title": title, "deps": deps }))
            .await,
    )
}

async fn swarm_task_transition(
    request: &Request,
    state: &Arc<Mutex<WebState>>,
    id: &str,
) -> Response {
    let payload = request.json();
    let status = string_field(&payload, "status");
    if status.is_empty() {
        return Response::error("400 Bad Request", "status is required");
    }
    let client = daemon(state).await;
    daemon_response(
        client
            .call("task.transition", json!({ "id": id, "status": status }))
            .await,
    )
}

async fn worker_log(request: &Request, state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    let since = request.query_u64("since").unwrap_or(0) as usize;
    let client = daemon(state).await;
    daemon_response(client.worker_log(id, since).await)
}

async fn worker_diff(state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    let client = daemon(state).await;
    daemon_response(client.worker_diff(id).await)
}

async fn worker_action(
    request: &Request,
    state: &Arc<Mutex<WebState>>,
    id: &str,
    action: &str,
) -> Response {
    let payload = request.json();
    let mut extra = serde_json::Map::new();
    let required = |name: &str| -> Result<String, Response> {
        let value = string_field(&payload, name);
        if value.is_empty() {
            Err(Response::error(
                "400 Bad Request",
                format!("`{name}` is required"),
            ))
        } else {
            Ok(value)
        }
    };
    match action {
        "steer" => match required("instruction") {
            Ok(instruction) => {
                extra.insert("instruction".into(), json!(instruction));
            }
            Err(response) => return response,
        },
        "model" | "set_model" => match required("model") {
            Ok(model) => {
                extra.insert("model".into(), json!(model));
            }
            Err(response) => return response,
        },
        "verify" => {
            let target = string_field(&payload, "target");
            extra.insert(
                "target".into(),
                json!(if target.is_empty() { "main" } else { &target }),
            );
        }
        "spawn" => match required("command") {
            Ok(command) => {
                extra.insert("command".into(), json!(command));
                let branch = string_field(&payload, "branch");
                if !branch.is_empty() {
                    extra.insert("branch".into(), json!(branch));
                }
                let parent = string_field(&payload, "parent");
                if !parent.is_empty() {
                    extra.insert("parent".into(), json!(parent));
                }
            }
            Err(response) => return response,
        },
        "pause" | "resume" | "kill" => {}
        other => {
            return Response::error("404 Not Found", format!("unknown worker action `{other}`"));
        }
    }

    let client = daemon(state).await;
    daemon_response(client.worker_action(id, action, Value::Object(extra)).await)
}

fn daemon_response(result: Result<Value, DaemonError>) -> Response {
    match result {
        Ok(value) => Response::json("200 OK", value),
        Err(error) if error.is_offline() => Response::json(
            "503 Service Unavailable",
            json!({ "error": error.message(), "connected": false }),
        ),
        Err(error) => Response::json("502 Bad Gateway", json!({ "error": error.message() })),
    }
}

fn string_field(payload: &Value, name: &str) -> String {
    payload
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

// ---------------------------------------------------------------------------
// self-optimization
// ---------------------------------------------------------------------------

async fn optimize(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let slot = orchestrator.try_lock().ok();
    let orch = slot.as_ref().and_then(|slot| slot.as_ref());

    let (guardrails, history) = match orch {
        Some(orch) => (
            json!({
                "max_steps": orch.guardrails().max_steps,
                "max_consecutive_failures": orch.guardrails().max_consecutive_failures,
                "read_only_tools": orch.guardrails().read_only_tools,
            }),
            orch.agent().history(),
        ),
        None => (
            json!({
                "max_steps": Guardrails::default().max_steps,
                "max_consecutive_failures": Guardrails::default().max_consecutive_failures,
                "read_only_tools": Guardrails::default().read_only_tools,
            }),
            Vec::new(),
        ),
    };
    let max_steps = guardrails["max_steps"].as_u64().unwrap_or(32) as usize;
    let max_failures = guardrails["max_consecutive_failures"].as_u64().unwrap_or(2) as usize;

    let friction: Vec<Value> = [
        FrictionKind::PlanWriteViolation,
        FrictionKind::InvalidToolArgs,
        FrictionKind::VerboseOpening,
        FrictionKind::ToolOvertrigger,
    ]
    .iter()
    .map(|kind| json!({ "kind": kind, "count": guard.friction.count(*kind) }))
    .collect();

    Response::json(
        "200 OK",
        json!({
            "metrics": guard.metrics,
            "guardrails": guardrails,
            "tuning": guard.metrics.suggest_tuning(max_steps, max_failures),
            "friction": friction,
            "refine_prompt_patch": guard.friction.propose_profile_patch("", 1),
            "compaction": guard.compaction.status(&history),
            "folds": guard.compaction.folds(),
            "playbook": {
                "active": guard.playbook.active(),
                "versions": guard.playbook.entries().len(),
                "entries": guard.playbook.entries(),
            },
        }),
    )
}

async fn compaction_fold(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let start = payload.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
    let end = payload.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
    let summary = payload
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("earlier context folded from the web hub")
        .to_string();

    let mut guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let Some(orch) = slot.as_ref() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    let history = orch.agent().history();
    match guard.compaction.fold(&history, start, end, summary) {
        Ok(fold_id) => Response::json(
            "200 OK",
            json!({
                "fold_id": fold_id,
                "compaction": guard.compaction.status(&history),
                "folds": guard.compaction.folds(),
            }),
        ),
        Err(error) => Response::error("400 Bad Request", error.to_string()),
    }
}

async fn compaction_unfold(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let fold_id = string_field(&payload, "fold_id");
    if fold_id.is_empty() {
        return Response::error("400 Bad Request", "fold_id is required");
    }
    let mut guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let history = slot
        .as_ref()
        .map(|orch| orch.agent().history())
        .unwrap_or_default();
    match guard.compaction.unfold(&fold_id) {
        Ok(()) => Response::json(
            "200 OK",
            json!({
                "compaction": guard.compaction.status(&history),
                "folds": guard.compaction.folds(),
            }),
        ),
        Err(error) => Response::error("400 Bad Request", error.to_string()),
    }
}
