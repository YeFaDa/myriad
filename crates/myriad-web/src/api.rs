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
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::optimizer::FrictionKind;
use myriad_core::orchestrator::{
    Guardrails, Mode, ModelSlot, ModelSpec, Orchestrator, OrchestratorError, SavedOrchConfig,
};
use myriad_core::prompt::{AgentDef, SystemPrompt, discover_project_rules};
use myriad_core::session::SessionTree;
use myriad_core::stream::{TurnEvent, history_to_transcript, stop_reason_label};
use myriad_core::subagent::SubagentTool;
use myriad_swarm::{
    SwarmMode, SwarmTool, WorkerModelResolver, build_swarm_directive,
};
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
        ("POST", ["api", "chat", "cancel"]) => chat_cancel(state).await,

        // ---- sessions -----------------------------------------------------
        ("GET", ["api", "sessions"]) => sessions(state).await,
        ("POST", ["api", "session", "fork"]) => session_fork(request, state).await,
        ("POST", ["api", "session", "fork-clone"]) => session_fork_clone(request, state).await,
        ("POST", ["api", "session", "revert"]) => session_revert(request, state).await,
        ("POST", ["api", "session", "unrevert"]) => session_unrevert(state).await,
        ("POST", ["api", "session", "clear"]) => session_clear(state).await,
        ("POST", ["api", "session", "new"]) => session_new(state).await,
        ("POST", ["api", "session", "resume"]) => session_resume(request, state).await,
        ("POST", ["api", "session", "rename"]) => session_rename(request, state).await,
        ("POST", ["api", "session", "delete"]) => session_delete(request, state).await,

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
    let (
        workspace,
        socket_path,
        busy,
        snapshot,
        context_limit,
        swarm_active,
        active_agent,
        agents,
        provider_url,
        total_tokens,
        vault_providers,
        active_playbook,
    ) = {
        let guard = state.lock().await;
        let orchestrator = Arc::clone(&guard.orchestrator);
        let (snapshot, busy) = match orchestrator.try_lock() {
            Ok(slot) => (OrchSnapshot::of(slot.as_ref()), false),
            Err(_) => (guard.cached_snapshot(), true),
        };
        let context_limit = guard
            .catalog
            .iter()
            .find(|m| m.id == snapshot.model)
            .and_then(|m| m.context_limit);
        let swarm_active = guard
            .swarm_monitor
            .lock()
            .ok()
            .and_then(|m| {
                m.as_ref().map(|mon| {
                    let s = mon.snapshot();
                    !s.workers.is_empty() || !s.board.is_empty()
                })
            })
            .unwrap_or(false);
        let agents: Vec<Value> = guard
            .agents
            .iter()
            .map(|a| json!({ "name": a.name, "description": a.description }))
            .collect();
        (
            guard.workspace.display().to_string(),
            guard.socket_path.clone(),
            busy,
            snapshot,
            context_limit,
            swarm_active,
            guard.active_agent_name(),
            agents,
            guard.provider_config.as_ref().map(|cfg| cfg.base_url.clone()),
            guard.metrics.total_tokens,
            guard.vault().list().unwrap_or_default(),
            guard.playbook.active().map(|entry| entry.version),
        )
    };

    let daemon_health = if socket_path.exists() {
        DaemonClient::new(&socket_path)
            .call("daemon.health", json!({}))
            .await
            .ok()
    } else {
        None
    };
    let daemon_info = match daemon_health {
        Some(health) => json!({
            "connected": true,
            "mode": health.get("mode").and_then(Value::as_str).unwrap_or("agent-daemon"),
            "socket": socket_path.display().to_string(),
            "version": health.get("version").cloned().unwrap_or(Value::Null),
        }),
        None => json!({
            "connected": false,
            "mode": "in-process",
            "socket": socket_path.display().to_string(),
            "version": Value::Null,
        }),
    };

    Response::json(
        "200 OK",
        json!({
            "workspace": workspace,
            "socket": socket_path.display().to_string(),
            "daemon": daemon_info,
            "version": env!("CARGO_PKG_VERSION"),
            "busy": busy,
            "configured": snapshot.configured,
            "orch_enabled": snapshot.orch_enabled,
            "mode": snapshot.mode,
            "planner": snapshot.planner,
            "executor": snapshot.executor,
            "last_plan": snapshot.last_plan,
            "steps": snapshot.steps,
            "max_steps": snapshot.max_steps,
            "max_consecutive_failures": snapshot.max_consecutive_failures,
            "model": snapshot.model,
            "context_limit": context_limit,
            "session_id": snapshot.session_id,
            "session_title": snapshot.session_title,
            "messages": snapshot.messages,
            "nodes": snapshot.nodes,
            "has_plan": snapshot.has_plan,
            "agent": active_agent,
            "agents": agents,
            "swarm_active": swarm_active,
            "provider": provider_url,
            "total_tokens": total_tokens,
            "vault_providers": vault_providers,
            "active_playbook": active_playbook,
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

fn resolve_web_slot(
    config: &Config,
    base_pcfg: Option<&ProviderConfig>,
    catalog: &[myriad_wire::ModelInfo],
    resilience: &myriad_wire::resilience::Resilience,
    raw: &str,
) -> anyhow::Result<ModelSlot> {
    let spec = ModelSpec::parse(raw)?;
    let pcfg = match spec.provider.as_deref() {
        Some(pname) => config
            .providers
            .get(pname)
            .cloned()
            .or_else(|| ProviderConfig::preset(pname))
            .ok_or_else(|| anyhow::anyhow!("unknown provider `{pname}`"))?,
        None => base_pcfg
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no base provider configured"))?,
    };
    let (prov, _, _) = pcfg.build_for_model(&spec.model, catalog, resilience.clone())?;
    Ok(ModelSlot::new(Arc::from(prov), spec.model).with_effort(spec.reasoning_effort))
}

fn render_agent_system_for_web(def: &AgentDef, workspace: &std::path::Path) -> String {
    let mut system = SystemPrompt::new().base(&def.prompt);
    if let Some(rules) = discover_project_rules(workspace) {
        system = system.project_rules(rules);
    }
    system
        .dynamic(format!("Workspace: {}", workspace.display()))
        .render()
}

fn rebind_session_swarm(guard: &WebState, orch: &mut Orchestrator) {
    let profile_dirs = vec![guard.workspace.join("profiles")];
    let provider = Arc::clone(orch.agent().provider());
    let model = orch.agent().model().to_string();
    let cfg = guard.config.clone();
    let pcfg = guard.provider_config.clone();
    let cat = guard.catalog.clone();
    let res = guard.resilience.clone();
    let resolver: WorkerModelResolver = Arc::new(move |raw: &str| {
        resolve_web_slot(&cfg, pcfg.as_ref(), &cat, &res, raw)
    });
    if let Ok(swarm_tool) = SwarmTool::new(
        &guard.workspace,
        provider,
        &model,
        profile_dirs,
        orch.plan_mode_flag(),
    ) {
        let swarm_tool = swarm_tool
            .with_model_resolver(resolver)
            .with_active_slot(orch.active_slot());
        let mon = swarm_tool.monitor();
        orch.agent_mut()
            .tools_mut()
            .insert_or_replace(Box::new(swarm_tool));
        *guard
            .swarm_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(mon);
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

    let persist_global = guard.vault_dir.is_none();
    let mut saved = if persist_global {
        SavedOrchConfig::load_default()
    } else {
        SavedOrchConfig::default()
    };
    let mut message = None;

    if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
        orch.set_enabled(enabled);
        if enabled {
            orch.set_mode(Mode::Plan);
            message = Some(format!(
                "Orchestrator enabled (Plan: {} | Exec: {})",
                orch.planner_slot().display_label(),
                orch.executor_slot().display_label()
            ));
        } else {
            message = Some("Orchestrator disabled — single-model mode".to_string());
        }
        saved.enabled = enabled;
        if persist_global {
            let _ = saved.save_default();
        }
    }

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

    if let Some(planner_raw) = payload.get("planner").and_then(Value::as_str) {
        match resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            planner_raw,
        ) {
            Ok(new_slot) => {
                let label = new_slot.display_label();
                orch.set_planner(new_slot);
                saved.planner = Some(planner_raw.to_string());
                if persist_global {
                    let _ = saved.save_default();
                }
                message = Some(format!("planner → {label}"));
            }
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    }

    if let Some(exec_raw) = payload.get("executor").and_then(Value::as_str) {
        match resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            exec_raw,
        ) {
            Ok(new_slot) => {
                let label = new_slot.display_label();
                orch.set_executor(new_slot);
                saved.executor = Some(exec_raw.to_string());
                if persist_global {
                    let _ = saved.save_default();
                }
                message = Some(format!("executor → {label}"));
            }
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    }

    if let Some(target) = payload.get("model").and_then(Value::as_str) {
        if guard.provider_config.is_none()
            && ModelSpec::parse(target).is_ok_and(|s| s.provider.is_none())
        {
            return Response::error("503 Service Unavailable", "no provider configured");
        }
        match resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            target,
        ) {
            Ok(new_slot) => {
                let label = new_slot.display_label();
                orch.set_active_slot(new_slot);
                if orch.is_enabled() {
                    match orch.mode() {
                        Mode::Plan => saved.planner = Some(target.to_string()),
                        Mode::Execute => saved.executor = Some(target.to_string()),
                    }
                    if persist_global {
                        let _ = saved.save_default();
                    }
                }
                message = Some(format!("switched model → {label}"));
            }
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    }

    if let Some(agent_req) = payload.get("agent").and_then(Value::as_str) {
        let Some(idx) = guard
            .agents
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(agent_req))
        else {
            return Response::error("400 Bad Request", format!("unknown agent `{agent_req}`"));
        };
        let def = guard.agents[idx].clone();
        let sys = render_agent_system_for_web(&def, &guard.workspace);
        orch.agent_mut().set_system(sys);
        let agent_changed_name = Some(def.name.clone());
        message = Some(format!("agent → {}", def.name));
        drop(slot);
        guard.active_agent = idx;
        let mut slot = orchestrator.lock().await;
        if let Some(orch) = slot.as_mut() {
            let _ = orch.sync_session_meta(agent_changed_name.as_deref(), None);
            let snapshot = OrchSnapshot::of(Some(orch));
            drop(slot);
            guard.store_snapshot(snapshot.clone());
            return Response::json(
                "200 OK",
                json!({
                    "ok": true,
                    "message": message,
                    "orch_enabled": snapshot.orch_enabled,
                    "mode": snapshot.mode,
                    "model": snapshot.model,
                    "planner": snapshot.planner,
                    "executor": snapshot.executor,
                    "agent": guard.active_agent_name(),
                }),
            );
        }
        return Response::error("503 Service Unavailable", "no provider configured");
    }

    let active_agent = guard.active_agent_name();
    let _ = orch.sync_session_meta(Some(&active_agent), None);
    let snapshot = OrchSnapshot::of(Some(orch));
    drop(slot);
    guard.store_snapshot(snapshot.clone());
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "message": message,
            "orch_enabled": snapshot.orch_enabled,
            "mode": snapshot.mode,
            "model": snapshot.model,
            "planner": snapshot.planner,
            "executor": snapshot.executor,
            "agent": active_agent,
        }),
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
    let session = guard
        .store
        .new_session()
        .unwrap_or_else(|_| SessionTree::in_memory());
    let agent = Agent::new(
        provider_arc,
        tools,
        ToolContext::new(&guard.workspace),
        options,
    )
    .with_session(session);
    let mut orchestrator = Orchestrator::new(agent, Guardrails::default());
    let snapshot = OrchSnapshot::of(Some(&orchestrator));
    guard.provider_config = Some(config.clone());
    guard.catalog.clear();
    rebind_session_swarm(&guard, &mut orchestrator);
    *slot = Some(orchestrator);
    drop(slot);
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

async fn chat_cancel(state: &Arc<Mutex<WebState>>) -> Response {
    let (daemon_attached, socket_path, session_id) = {
        let guard = state.lock().await;
        let next = guard.cancel_tx.borrow().wrapping_add(1);
        let _ = guard.cancel_tx.send(next);
        (
            guard.daemon_attached,
            guard.socket_path.clone(),
            guard.cached_snapshot().session_id,
        )
    };
    if daemon_attached && !session_id.is_empty() && socket_path.exists() {
        let _ = DaemonClient::new(&socket_path).turn_cancel(&session_id).await;
    }
    Response::json("200 OK", json!({ "ok": true }))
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
    let (orchestrator, workspace, active_agent, mut cancel_rx) = {
        let guard = state.lock().await;
        let _ = guard.cancel_tx.borrow();
        (
            Arc::clone(&guard.orchestrator),
            guard.workspace.clone(),
            guard.active_agent_name(),
            guard.cancel_tx.subscribe(),
        )
    };
    let _ = cancel_rx.borrow_and_update();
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

    let trimmed = message.trim();
    let mut swarm_flag: Option<bool> = None;
    let mut is_plan_prefix = false;
    let mut current_prompt = if let Some(rest) = trimmed.strip_prefix("/swarm-audit") {
        swarm_flag = Some(true);
        let is_git = workspace.join(".git").exists();
        let in_plan = orch.is_enabled() && orch.mode() == Mode::Plan;
        build_swarm_directive(SwarmMode::Audit, rest.trim(), is_git, in_plan)
    } else if trimmed == "/swarm" || trimmed.starts_with("/swarm ") {
        swarm_flag = Some(true);
        let raw = trimmed.strip_prefix("/swarm").unwrap_or("").trim();
        let (mode, goal) = if let Some(rest) = raw.strip_prefix("audit")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            (SwarmMode::Audit, rest.trim())
        } else {
            (SwarmMode::General, raw)
        };
        let is_git = workspace.join(".git").exists();
        let in_plan = orch.is_enabled() && orch.mode() == Mode::Plan;
        build_swarm_directive(mode, goal, is_git, in_plan)
    } else {
        let goal = trimmed
            .strip_prefix("/plan ")
            .map(str::trim)
            .filter(|goal| !goal.is_empty());
        is_plan_prefix = goal.is_some();
        goal.unwrap_or(trimmed).to_string()
    };

    let mut result = Err(OrchestratorError::Agent(anyhow::anyhow!("not run")));
    let mut interrupted = false;

    for handoff_round in 0..=2 {
        let round_res = {
            let mut forward = |event: AgentEvent| sink(TurnEvent::from_agent(event));
            tokio::select! {
                _ = cancel_rx.changed() => None,
                res = async {
                    if is_plan_prefix {
                        orch.plan(&current_prompt, &mut forward).await
                    } else {
                        orch.turn(&current_prompt, &mut forward).await
                    }
                } => Some(res),
            }
        };
        let Some(res) = round_res else {
            orch.on_user_interrupt();
            interrupted = true;
            break;
        };
        result = res;
        if let Err(err) = &result {
            let guardrail_tripped = matches!(
                err,
                OrchestratorError::StepLimit { .. } | OrchestratorError::FailureLimit { .. }
            );
            if guardrail_tripped && orch.is_enabled() && handoff_round < 2 {
                sink(TurnEvent::Mode {
                    mode: orch.mode().to_string(),
                });
                current_prompt = "Review the guardrail pause above, inspect what was completed, and either hand off a corrected continuation plan via `exit_plan_mode` or report the block to the user.".into();
                is_plan_prefix = false;
                continue;
            }
            break;
        }
        if orch.is_enabled()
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

    if !interrupted {
        orch.finish_user_turn();
    }
    let _ = orch.sync_session_meta(Some(&active_agent), swarm_flag);

    let mode = orch.mode().to_string();
    let model = orch.agent().model().to_string();
    let snapshot = OrchSnapshot::of(Some(orch));
    let outcome = if interrupted {
        sink(TurnEvent::Mode { mode: mode.clone() });
        sink(TurnEvent::Error {
            message: "Turn interrupted".into(),
        });
        Err(OrchestratorError::Agent(anyhow::anyhow!("Turn interrupted")))
    } else {
        match result {
            Ok(outcome) => {
                sink(TurnEvent::Usage {
                    input_tokens: outcome.usage.input_tokens,
                    output_tokens: outcome.usage.output_tokens,
                });
                sink(TurnEvent::Mode { mode: mode.clone() });
                sink(TurnEvent::Done {
                    stop_reason: stop_reason_label(&outcome.stop_reason),
                });
                Ok(outcome)
            }
            Err(error) => {
                sink(TurnEvent::Mode { mode: mode.clone() });
                sink(TurnEvent::Error {
                    message: error.to_string(),
                });
                Err(error)
            }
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
        let (daemon_attached, socket_path, workspace, session_id) = {
            let guard = state.lock().await;
            (
                guard.daemon_attached,
                guard.socket_path.clone(),
                guard.workspace.clone(),
                guard.cached_snapshot().session_id,
            )
        };
        if daemon_attached && !session_id.is_empty() && socket_path.exists() {
            let client = DaemonClient::new(&socket_path);
            if let Ok(started) = client.turn_start(&workspace, &session_id, &message).await {
                let since = started.get("since").and_then(Value::as_u64).unwrap_or(0) as usize;
                let _ = client.subscribe_session(&session_id, since, sender).await;
                let guard = state.lock().await;
                let orchestrator = Arc::clone(&guard.orchestrator);
                let store = guard.store.clone();
                drop(guard);
                if let Ok(mut slot) = orchestrator.try_lock()
                    && let Some(orch) = slot.as_mut()
                    && let Ok(tree) = store.open(&session_id)
                {
                    orch.replace_session(tree);
                    let snap = OrchSnapshot::of(Some(orch));
                    drop(slot);
                    state.lock().await.store_snapshot(snap);
                }
                return;
            }
        }
        // Fallback: in-process execution.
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
    let list = guard.store.list().unwrap_or_default();
    let Some(orch) = slot.as_ref() else {
        return Response::json(
            "200 OK",
            json!({
                "configured": false,
                "session_id": Value::Null,
                "title": "",
                "cursor": Value::Null,
                "nodes": [],
                "branches": [],
                "sessions": list,
                "transcript": [],
            }),
        );
    };
    Response::json("200 OK", session_payload(&guard, orch))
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
    let payload = session_payload(&guard, orch);
    drop(slot);
    guard.store_snapshot(snapshot);
    Response::json("200 OK", payload)
}

async fn session_clear(state: &Arc<Mutex<WebState>>) -> Response {
    let mut guard = state.lock().await;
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
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    drop(slot);
    guard.compaction = myriad_core::compaction::CompactionIndex::new();
    guard.store_snapshot(snapshot);
    Response::json("200 OK", json!({ "ok": true }))
}

async fn session_new(state: &Arc<Mutex<WebState>>) -> Response {
    let mut guard = state.lock().await;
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
    let mut tree = match guard.store.new_session() {
        Ok(tree) => tree,
        Err(error) => return Response::error("500 Internal Server Error", error.to_string()),
    };
    let active_agent = guard.active_agent_name();
    if guard.vault_dir.is_none() {
        let saved = SavedOrchConfig::load_default();
        let _ = tree.update_meta(|m| {
            m.orch_enabled = saved.enabled;
            m.planner = saved.planner.clone();
            m.executor = saved.executor.clone();
            m.agent = Some(active_agent);
        });
    } else {
        let _ = tree.update_meta(|m| m.agent = Some(active_agent));
    }
    orch.replace_session(tree);
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    let payload = session_payload(&guard, orch);
    drop(slot);
    guard.compaction = myriad_core::compaction::CompactionIndex::new();
    guard.store_snapshot(snapshot);
    Response::json("200 OK", payload)
}

async fn session_resume(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let session_id = string_field(&payload, "session_id");
    if session_id.is_empty() {
        return Response::error("400 Bad Request", "session_id is required");
    }

    let mut guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let tree = match guard.store.open(&session_id) {
        Ok(tree) => tree,
        Err(error) => return Response::error("404 Not Found", error.to_string()),
    };
    let meta = tree.meta().clone();

    if let Some(agent_name) = meta.agent.as_deref()
        && let Some(idx) = guard
            .agents
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(agent_name))
    {
        guard.active_agent = idx;
    }
    let rendered_system = guard
        .agents
        .get(guard.active_agent)
        .map(|def| render_agent_system_for_web(def, &guard.workspace));

    let Some(orch) = slot.as_mut() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    if let Some(sys) = rendered_system {
        orch.agent_mut().set_system(sys);
    }
    orch.replace_session(tree);
    if let Some(raw) = meta.planner.as_deref()
        && let Ok(s) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            raw,
        )
    {
        orch.set_planner(s);
    }
    if let Some(raw) = meta.executor.as_deref()
        && let Ok(s) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            raw,
        )
    {
        orch.set_executor(s);
    }
    if !orch.is_enabled()
        && let Some(raw) = meta.model.as_deref()
        && let Ok(s) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            raw,
        )
    {
        orch.set_active_slot(s);
    }
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    let mut response = session_payload(&guard, orch);
    drop(slot);
    guard.compaction = myriad_core::compaction::CompactionIndex::new();
    guard.store_snapshot(snapshot.clone());
    if let Some(obj) = response.as_object_mut() {
        obj.insert("orch_enabled".into(), json!(snapshot.orch_enabled));
        obj.insert("mode".into(), json!(snapshot.mode));
        obj.insert("model".into(), json!(snapshot.model));
        obj.insert("planner".into(), json!(snapshot.planner));
        obj.insert("executor".into(), json!(snapshot.executor));
        obj.insert("agent".into(), json!(guard.active_agent_name()));
    }
    Response::json("200 OK", response)
}

async fn session_rename(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let title = string_field(&payload, "title");
    if title.is_empty() {
        return Response::error("400 Bad Request", "title is required");
    }
    let requested_id = string_field(&payload, "session_id");

    let guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let active_id = slot
        .as_ref()
        .map(|o| o.agent().session_id().to_string())
        .unwrap_or_default();
    let target_id = if requested_id.is_empty() {
        active_id.clone()
    } else {
        requested_id
    };

    let summary = if target_id == active_id
        && let Some(orch) = slot.as_mut()
    {
        if let Err(error) = orch
            .agent_mut()
            .session_mut()
            .update_meta(|m| m.title = title.clone())
        {
            return Response::error("500 Internal Server Error", error.to_string());
        }
        orch.agent().session().summary()
    } else {
        match guard.store.rename(&target_id, &title) {
            Ok(summary) => summary,
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    };
    let snapshot = OrchSnapshot::of(slot.as_ref());
    drop(slot);
    guard.store_snapshot(snapshot);
    let list = guard.store.list().unwrap_or_default();
    Response::json(
        "200 OK",
        json!({ "ok": true, "summary": summary, "sessions": list }),
    )
}

async fn session_delete(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let session_id = string_field(&payload, "session_id");
    if session_id.is_empty() {
        return Response::error("400 Bad Request", "session_id is required");
    }
    let mut guard = state.lock().await;
    let orchestrator = Arc::clone(&guard.orchestrator);
    let Ok(mut slot) = orchestrator.try_lock() else {
        return Response::json(
            "409 Conflict",
            json!({ "error": "a turn is in progress", "busy": true }),
        );
    };
    let active_id = slot
        .as_ref()
        .map(|o| o.agent().session_id().to_string())
        .unwrap_or_default();
    if session_id == active_id
        && let Some(orch) = slot.as_mut()
        && let Ok(tree) = guard.store.new_session()
    {
        orch.replace_session(tree);
        rebind_session_swarm(&guard, orch);
        guard.compaction = myriad_core::compaction::CompactionIndex::new();
    }
    let deleted = match guard.store.delete(&session_id) {
        Ok(deleted) => deleted,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let snapshot = OrchSnapshot::of(slot.as_ref());
    let payload = slot
        .as_ref()
        .map(|orch| session_payload(&guard, orch))
        .unwrap_or_else(|| json!({ "sessions": guard.store.list().unwrap_or_default() }));
    drop(slot);
    guard.store_snapshot(snapshot);
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "deleted": deleted,
            "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null),
            "sessions": payload.get("sessions").cloned().unwrap_or_else(|| json!([])),
            "transcript": payload.get("transcript").cloned().unwrap_or_else(|| json!([])),
        }),
    )
}

async fn session_fork_clone(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let node_id = payload
        .get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut guard = state.lock().await;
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
    let forked = match guard.store.fork_clone(
        orch.agent().session(),
        node_id.as_deref(),
        title.as_deref(),
    ) {
        Ok(tree) => tree,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    orch.replace_session(forked);
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    let response = session_payload(&guard, orch);
    drop(slot);
    guard.compaction = myriad_core::compaction::CompactionIndex::new();
    guard.store_snapshot(snapshot);
    Response::json("200 OK", response)
}

async fn session_revert(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let requested_node = string_field(&payload, "node_id");
    let steps = payload.get("steps").and_then(Value::as_u64).unwrap_or(1) as usize;

    let guard = state.lock().await;
    let active_agent = guard.active_agent_name();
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
    let target_id = if !requested_node.is_empty() {
        requested_node
    } else {
        let turns = orch.agent().session().user_turns();
        if steps == 0 || steps > turns.len() {
            return Response::error("400 Bad Request", "no turn available to revert");
        }
        turns[turns.len() - steps].node_id.clone()
    };

    let outcome = match orch.agent_mut().revert_to_user_node(&target_id) {
        Ok(out) => out,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let _ = orch.sync_session_meta(Some(&active_agent), None);
    let snapshot = OrchSnapshot::of(Some(orch));
    let mut response = session_payload(&guard, orch);
    drop(slot);
    guard.store_snapshot(snapshot);
    if let Some(obj) = response.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("restored_files".into(), json!(outcome.restored_files));
        obj.insert("deleted_files".into(), json!(outcome.deleted_files));
        obj.insert("used_git_tree".into(), json!(outcome.used_git_tree));
        obj.insert("prefill_prompt".into(), json!(outcome.prefill_prompt));
    }
    Response::json("200 OK", response)
}

async fn session_unrevert(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let active_agent = guard.active_agent_name();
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
    let outcome = match orch.agent_mut().unrevert() {
        Ok(out) => out,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let _ = orch.sync_session_meta(Some(&active_agent), None);
    let snapshot = OrchSnapshot::of(Some(orch));
    let mut response = session_payload(&guard, orch);
    drop(slot);
    guard.store_snapshot(snapshot);
    if let Some(obj) = response.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("restored_files".into(), json!(outcome.restored_files));
        obj.insert("deleted_files".into(), json!(outcome.deleted_files));
        obj.insert("used_git_tree".into(), json!(outcome.used_git_tree));
    }
    Response::json("200 OK", response)
}

/// Flatten the branching session tree into nodes + branches + saved sessions + transcript.
fn session_payload(guard: &WebState, orch: &Orchestrator) -> Value {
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

    let sessions = guard.store.list().unwrap_or_default();
    let transcript = history_to_transcript(&orch.agent().history());
    let turns = orch.agent().session().user_turns();
    let can_unrevert = orch.agent().can_unrevert();

    json!({
        "configured": true,
        "session_id": orch.agent().session_id(),
        "title": session.summary().title,
        "cursor": session.cursor(),
        "nodes": nodes,
        "branches": branches,
        "sessions": sessions,
        "transcript": transcript,
        "turns": turns,
        "can_unrevert": can_unrevert,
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

fn in_process_snapshot(state: &WebState, since: u64) -> Option<Value> {
    let mon = state
        .swarm_monitor
        .lock()
        .ok()
        .and_then(|g| g.clone())?;
    let snap = mon.snapshot();
    if snap.workers.is_empty() && snap.board.is_empty() {
        return None;
    }
    let mut counts: serde_json::Map<String, Value> = serde_json::Map::new();
    let tasks: Vec<Value> = snap
        .workers
        .iter()
        .map(|w| {
            let status_str = w.status.as_str();
            let prev = counts
                .get(status_str)
                .and_then(Value::as_u64)
                .unwrap_or(0);
            counts.insert(status_str.into(), json!(prev + 1));
            json!({
                "id": w.id,
                "title": w.title,
                "status": status_str,
                "deps": [],
                "worker": w.id,
                "worktree": w.worktree,
                "model": w.model,
                "paused": w.paused,
            })
        })
        .collect();
    let events: Vec<Value> = snap
        .board
        .iter()
        .filter(|ev| ev.seq > since)
        .map(|ev| json!(ev))
        .collect();
    let cursor = snap.board.last().map(|ev| ev.seq).unwrap_or(since);
    Some(json!({
        "connected": true,
        "source": "session",
        "socket": "in-process",
        "error": Value::Null,
        "tasks": tasks,
        "counts": Value::Object(counts),
        "ready": [],
        "events": events,
        "cursor": cursor,
    }))
}

async fn swarm_snapshot(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let since = request.query_u64("since").unwrap_or(0);
    let client = daemon(state).await;
    let mut daemon_snap = client.snapshot(since).await;
    if daemon_snap
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if let Some(obj) = daemon_snap.as_object_mut() {
            obj.insert("source".into(), json!("daemon"));
        }
        return Response::json("200 OK", daemon_snap);
    }
    let guard = state.lock().await;
    if let Some(session_snap) = in_process_snapshot(&guard, since) {
        return Response::json("200 OK", session_snap);
    }
    Response::json("200 OK", daemon_snap)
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
    {
        let guard = state.lock().await;
        if let Some(mon) = guard.swarm_monitor.lock().ok().and_then(|g| g.clone()) {
            let snap = mon.snapshot();
            if let Some(worker) = snap.workers.into_iter().find(|w| w.id == id) {
                let total = worker.log.len();
                let slice: Vec<String> = worker.log.into_iter().skip(since).collect();
                return Response::json(
                    "200 OK",
                    json!({
                        "lines": slice,
                        "next": total,
                        "model": worker.model,
                        "paused": worker.paused,
                    }),
                );
            }
        }
    }
    let client = daemon(state).await;
    daemon_response(client.worker_log(id, since).await)
}

async fn worker_diff(state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    {
        let guard = state.lock().await;
        if let Some(mon) = guard.swarm_monitor.lock().ok().and_then(|g| g.clone()) {
            let snap = mon.snapshot();
            if let Some(worker) = snap.workers.into_iter().find(|w| w.id == id) {
                return Response::json("200 OK", json!({ "diff": worker.diff }));
            }
        }
    }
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
