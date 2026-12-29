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
use std::path::{Path, PathBuf};
use std::sync::Arc;

use myriad_core::agent::{Agent, AgentEvent, AgentOptions, TurnOutcome};
use myriad_core::compaction::CompactionIndex;
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::optimizer::FrictionKind;
use myriad_core::orchestrator::{
    Guardrails, Mode, ModelSlot, ModelSpec, Orchestrator, OrchestratorError, SavedOrchConfig,
};
use myriad_core::project::{ProjectEntry, project_id_for};
use myriad_core::prompt::{AgentDef, discover_primary_agents};
use myriad_core::session::{SessionSummary, SessionTree, TurnCheckpoint, ephemeral_workspace};
use myriad_core::stream::{
    TurnEvent, attach_subagent_transcripts, session_to_transcript, stop_reason_label, text_diff,
};
use myriad_core::subagent::{SubagentModelResolver, SubagentTool};
use myriad_swarm::{SwarmMode, SwarmTool, WorkerModelResolver, build_swarm_directive};
use myriad_tools::checkpoint::{FileDiffStat, TreeDiff};
use myriad_tools::{CheckpointStore, ToolContext, ToolRegistry};
use myriad_wire::{ContentBlock, Message, Role, StopReason};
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
        ("GET", ["favicon.svg"]) => Response::full("200 OK", "image/svg+xml", ui::FAVICON_SVG),

        // ---- status / models / orchestrator -------------------------------
        ("GET", ["api", "events"]) => live_events(request, state).await,
        ("GET", ["api", "status"]) => status(state).await,
        ("GET", ["api", "routes"]) => Response::json(
            "200 OK",
            json!({
                "choices":myriad_core::routing::CHOICES,
                "adaptive":state.lock().await.config.routing.adaptive_enabled()
            }),
        ),
        ("GET", ["api", "models"]) => models(state).await,
        ("POST", ["api", "orch"]) => orch(request, state).await,
        ("POST", ["api", "auth"]) => auth(request, state).await,
        ("POST", ["api", "vault", "remove"]) => vault_remove(request, state).await,

        // ---- chat ---------------------------------------------------------
        ("POST", ["api", "chat"]) => chat(request, state).await,
        ("POST", ["api", "chat", "stream"]) => chat_stream(request, state).await,
        ("POST", ["api", "chat", "cancel"]) => chat_cancel(state).await,
        ("POST", ["api", "subagent", "continue"]) => subagent_continue(request, state).await,

        // ---- sessions -----------------------------------------------------
        ("GET", ["api", "sessions"]) => sessions(state).await,
        ("POST", ["api", "session", "fork"]) => session_fork(request, state).await,
        ("POST", ["api", "session", "fork-clone"]) => session_fork_clone(request, state).await,
        ("POST", ["api", "session", "revert"]) => session_revert(request, state).await,
        ("POST", ["api", "session", "unrevert"]) => session_unrevert(state).await,
        ("POST", ["api", "session", "clear"]) => session_clear(state).await,
        ("POST", ["api", "session", "new"]) => session_new(request, state).await,
        ("POST", ["api", "session", "resume"]) => session_resume(request, state).await,
        ("POST", ["api", "session", "rename"]) => session_rename(request, state).await,
        ("POST", ["api", "session", "delete"]) => session_delete(request, state).await,
        ("GET", ["api", "session", "diff"]) => session_diff(state).await,

        // ---- projects & directory picker ----------------------------------
        ("GET", ["api", "projects"]) => projects_list(state).await,
        ("POST", ["api", "projects"]) => projects_add(request, state).await,
        ("POST", ["api", "projects", "rename"]) => projects_rename(request, state).await,
        ("POST", ["api", "projects", "delete"]) => projects_delete(request, state).await,
        ("GET", ["api", "fs", "dirs"]) => fs_dirs(request).await,

        // ---- subagents ----------------------------------------------------
        ("GET", ["api", "subagents"]) => subagents_list(state).await,
        ("GET", ["api", "subagents", id]) => subagent_detail(state, id).await,
        ("POST", ["api", "subagents", id, "steer"]) => subagent_steer(request, state, id).await,
        ("POST", ["api", "subagents", id, "cancel"]) => subagent_cancel(state, id).await,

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
        ("POST", ["api", "compaction", "pin"]) => compaction_pin(request, state).await,
        ("POST", ["api", "compaction", "fold"]) => compaction_fold(request, state).await,
        ("POST", ["api", "compaction", "unfold"]) => compaction_unfold(request, state).await,

        _ => Response::error("404 Not Found", "not found"),
    }
}

async fn live_events(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let since = request.query_u64("since").unwrap_or(0);
    let (backlog, mut rx, bus) = {
        let guard = state.lock().await;
        let (backlog, rx) = guard.events.subscribe(since);
        (backlog, rx, Arc::clone(&guard.events))
    };
    let (sender, receiver) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut last_seq = since.saturating_sub(1);
        for event in backlog {
            last_seq = event
                .get("seq")
                .and_then(Value::as_u64)
                .unwrap_or(last_seq + 1);
            if sender.send(sse_frame(&event)).is_err() {
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let seq = event
                        .get("seq")
                        .and_then(Value::as_u64)
                        .unwrap_or(last_seq + 1);
                    if seq <= last_seq {
                        continue;
                    }
                    last_seq = seq;
                    if sender.send(sse_frame(&event)).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let (backlog, next) = bus.subscribe(last_seq.saturating_add(1));
                    rx = next;
                    for event in backlog {
                        last_seq = event
                            .get("seq")
                            .and_then(Value::as_u64)
                            .unwrap_or(last_seq + 1);
                        if sender.send(sse_frame(&event)).is_err() {
                            return;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    Response::stream("200 OK", "text/event-stream", receiver)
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
        session_workspace,
        active_project_name,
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
        event_cursor,
    ) = {
        let guard = state.lock().await;
        let orchestrator = Arc::clone(&guard.orchestrator);
        let (snapshot, busy) = match orchestrator.try_lock() {
            Ok(slot) => (OrchSnapshot::of(slot.as_ref()), false),
            Err(_) => (guard.cached_snapshot(), true),
        };
        let context_limit = snapshot
            .context_limit
            .or_else(|| {
                guard
                    .catalog
                    .iter()
                    .find(|m| m.id == snapshot.model)
                    .and_then(|m| m.context_limit)
            })
            .or_else(|| {
                guard.provider_config.as_ref().and_then(|p| {
                    p.cached_models()
                        .into_iter()
                        .find(|m| m.id == snapshot.model)
                        .and_then(|m| m.context_limit)
                })
            })
            .or_else(|| myriad_wire::ModelInfo::new(&snapshot.model).context_limit);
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
        let (session_ws, _proj_id, proj_name) = active_project_info(&guard);
        let total_tokens = guard.metrics.total_tokens.max(snapshot.context_tokens);
        (
            guard.workspace.display().to_string(),
            session_ws,
            proj_name,
            guard.socket_path.clone(),
            busy,
            snapshot,
            context_limit,
            swarm_active,
            guard.active_agent_name(),
            agents,
            guard
                .provider_config
                .as_ref()
                .map(|cfg| cfg.base_url.clone()),
            total_tokens,
            guard.vault().list().unwrap_or_default(),
            guard.playbook.active().map(|entry| entry.version),
            guard
                .events
                .next_seq
                .load(std::sync::atomic::Ordering::SeqCst),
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
            "session_workspace": session_workspace,
            "active_project_name": active_project_name,
            "event_cursor": event_cursor,
            "socket": socket_path.display().to_string(),
            "daemon": daemon_info,
            "version": env!("CARGO_PKG_VERSION"),
            "busy": busy,
            "configured": snapshot.configured,
            "orch_enabled": snapshot.orch_enabled,
            "mode": snapshot.mode,
            "planner": snapshot.planner,
            "planner_provider": snapshot.planner_provider,
            "executor": snapshot.executor,
            "executor_provider": snapshot.executor_provider,
            "last_plan": snapshot.last_plan,
            "steps": snapshot.steps,
            "max_steps": snapshot.max_steps,
            "max_consecutive_failures": snapshot.max_consecutive_failures,
            "model": snapshot.model,
            "model_provider": snapshot.model_provider,
            "model_effort": snapshot.model_effort,
            "planner_effort": snapshot.planner_effort,
            "executor_effort": snapshot.executor_effort,
            "context_limit": context_limit,
            "context_tokens": snapshot.context_tokens,
            "context_breakdown": snapshot.context_breakdown,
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
    let (config, resilience, current, refreshing) = {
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
            Arc::clone(&guard.catalog_refreshing),
        )
    };
    let Some(config) = config else {
        return Response::json(
            "200 OK",
            json!({ "models": [], "current": current, "error": "no provider configured" }),
        );
    };
    if state.lock().await.catalog.is_empty() {
        let cached = config.cached_models();
        if !cached.is_empty() {
            // Single-flight: only the first stale response spawns the
            // background refresh; concurrent callers reuse its result.
            if !refreshing.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let st = Arc::clone(state);
                let cfg = config.clone();
                let res = resilience.clone();
                let refreshing_bg = Arc::clone(&refreshing);
                tokio::spawn(async move {
                    if let Ok(models) = cfg.fetch_models(&res).await {
                        st.lock().await.catalog = models;
                    }
                    refreshing_bg.store(false, std::sync::atomic::Ordering::SeqCst);
                });
            }
            return Response::json(
                "200 OK",
                json!({ "models": cached.iter().filter(|m| m.supports_chat()).collect::<Vec<_>>(), "current": current, "stale": true }),
            );
        }
    }
    match config.fetch_models(&resilience).await {
        Ok(models) => {
            state.lock().await.catalog = models.clone();
            Response::json(
                "200 OK",
                json!({ "models": models.iter().filter(|m| m.supports_chat()).collect::<Vec<_>>(), "current": current }),
            )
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
    spec: &ModelSpec,
) -> anyhow::Result<ModelSlot> {
    config.resolve_slot(base_pcfg, catalog, resilience, spec)
}

fn apply_web_catalog_limits(
    orch: &mut Orchestrator,
    config: &Config,
    base_pcfg: Option<&ProviderConfig>,
    base_catalog: &[myriad_wire::ModelInfo],
) {
    config.apply_catalog(orch, base_pcfg, base_catalog);
}

fn render_agent_system_for_web(
    def: &AgentDef,
    config: &Config,
    workspace: &std::path::Path,
    session_workspace: Option<&std::path::Path>,
    scratch_dir: Option<&std::path::Path>,
) -> String {
    myriad_core::session_builder::render_system_prompt(
        Some(&def.prompt),
        config,
        workspace,
        session_workspace,
        scratch_dir,
    )
}

fn canonical_path_string(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

fn active_project_info(guard: &WebState) -> (Option<String>, Option<String>, Option<String>) {
    let Some(ws) = guard.session_workspace.as_deref() else {
        return (None, None, None);
    };
    let canonical = canonical_path_string(ws);
    if let Some(entry) = guard.projects.find_by_path(ws) {
        return (Some(entry.path), Some(entry.id), Some(entry.name));
    }
    let name = Path::new(&canonical)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace")
        .to_string();
    (
        Some(canonical.clone()),
        Some(project_id_for(&canonical)),
        Some(name),
    )
}

fn build_workspace_groups(guard: &WebState) -> (Vec<SessionSummary>, Vec<Value>) {
    let all = guard.store.list_top_level().unwrap_or_default();
    let mut standalone = Vec::new();
    let mut by_ws: Vec<(String, Vec<SessionSummary>)> = Vec::new();

    for summary in all {
        match summary
            .workspace
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            None => standalone.push(summary),
            Some(ws) => {
                let canon = canonical_path_string(Path::new(ws));
                if let Some((_, list)) = by_ws.iter_mut().find(|(path, _)| path == &canon) {
                    list.push(summary);
                } else {
                    by_ws.push((canon, vec![summary]));
                }
            }
        }
    }

    let registered = guard.projects.list().unwrap_or_default();
    let mut seen_paths = HashSet::new();
    let mut project_rows: Vec<(u64, Value)> = Vec::new();

    let make_row = |entry: ProjectEntry, is_registered: bool, sessions: Vec<SessionSummary>| {
        let newest = sessions.iter().map(|s| s.updated_at_ms).max().unwrap_or(0);
        let activity = entry.updated_at_ms.max(newest);
        let exists = Path::new(&entry.path).is_dir();
        (
            activity,
            json!({
                "id": entry.id,
                "name": entry.name,
                "path": entry.path,
                "registered": is_registered,
                "exists": exists,
                "updated_at_ms": activity,
                "sessions": sessions,
            }),
        )
    };

    for entry in registered {
        let canon = canonical_path_string(Path::new(&entry.path));
        seen_paths.insert(canon.clone());
        let sessions = by_ws
            .iter()
            .find(|(path, _)| path == &canon)
            .map(|(_, list)| list.clone())
            .unwrap_or_default();
        project_rows.push(make_row(entry, true, sessions));
    }

    for (canon, sessions) in by_ws {
        if seen_paths.contains(&canon) {
            continue;
        }
        let name = Path::new(&canon)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("workspace")
            .to_string();
        let entry = ProjectEntry {
            id: project_id_for(&canon),
            name,
            path: canon,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        project_rows.push(make_row(entry, false, sessions));
    }

    project_rows.sort_by(|a, b| b.0.cmp(&a.0));
    let projects = project_rows.into_iter().map(|(_, row)| row).collect();
    (standalone, projects)
}

fn rebind_web_workspace(
    guard: &mut WebState,
    orch: &mut Orchestrator,
    target: Option<PathBuf>,
) -> anyhow::Result<()> {
    let active_name = guard.active_agent_name();
    match target {
        Some(dir) => {
            anyhow::ensure!(
                dir.is_dir(),
                "workspace directory does not exist: {}",
                dir.display()
            );
            let canonical = dir.canonicalize().unwrap_or(dir);
            guard.session_workspace = Some(canonical.clone());
            guard.workspace = canonical.clone();
            guard.agents = discover_primary_agents(&canonical);
            guard.active_agent = guard
                .agents
                .iter()
                .position(|a| a.name.eq_ignore_ascii_case(&active_name))
                .unwrap_or(0);
            orch.agent_mut().set_workspace(&canonical);
            guard.daemon_attached = guard.daemon_enabled && guard.socket_path.exists();
        }
        None => {
            let scratch = ephemeral_workspace();
            guard.session_workspace = None;
            guard.workspace = scratch.clone();
            guard.agents = discover_primary_agents(&scratch);
            guard.active_agent = guard
                .agents
                .iter()
                .position(|a| a.name.eq_ignore_ascii_case(&active_name))
                .unwrap_or(0);
            orch.agent_mut().set_workspace(&scratch);
            guard.daemon_attached = false;
        }
    }
    if let Some(def) = guard.agents.get(guard.active_agent) {
        let scratch = orch
            .agent()
            .scratch_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| {
                if myriad_core::agent::is_ephemeral_workspace(&guard.workspace) {
                    guard.workspace.clone()
                } else {
                    myriad_core::agent::scratch_root_for(orch.agent().session_id())
                }
            });
        let sys = render_agent_system_for_web(
            def,
            &guard.config,
            &guard.workspace,
            guard.session_workspace.as_deref(),
            Some(&scratch),
        );
        orch.agent_mut().set_system(sys);
    }
    Ok(())
}

fn rebind_session_swarm(guard: &WebState, orch: &mut Orchestrator) {
    let profile_dirs = vec![guard.workspace.join("profiles")];
    let provider = Arc::clone(orch.agent().provider());
    let model = orch.agent().model().to_string();
    let cfg = guard.config.clone();
    let pcfg = guard.provider_config.clone();
    let cat = guard.catalog.clone();
    let res = guard.resilience.clone();
    let subagent_resolver: SubagentModelResolver =
        Arc::new(move |spec: &ModelSpec| resolve_web_slot(&cfg, pcfg.as_ref(), &cat, &res, spec));
    let subagent_tool = SubagentTool::new(Arc::clone(&provider), &model, profile_dirs.clone())
        .with_active_slot(orch.active_slot())
        .with_model_resolver(subagent_resolver)
        .with_plan_mode(orch.plan_mode_flag())
        .with_sessions(guard.store.clone())
        .with_background_notifier(guard.background_notifier.clone())
        .with_background_event_notifier(guard.background_event_notifier.clone());
    orch.agent_mut()
        .tools_mut()
        .insert_or_replace(Box::new(subagent_tool));

    let cfg = guard.config.clone();
    let pcfg = guard.provider_config.clone();
    let cat = guard.catalog.clone();
    let res = guard.resilience.clone();
    let resolver: WorkerModelResolver =
        Arc::new(move |spec: &ModelSpec| resolve_web_slot(&cfg, pcfg.as_ref(), &cat, &res, spec));
    let swarm_verifier = myriad_swarm::Verifier::from_config(
        &guard.workspace,
        &guard.config.verify.checks,
        guard.config.verify.timeout_secs,
    );
    if let Ok(swarm_tool) = SwarmTool::new_with_verifier(
        &guard.workspace,
        provider,
        &model,
        profile_dirs,
        orch.plan_mode_flag(),
        swarm_verifier,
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

    // The resident agent owns provider selection for daemon-backed turns.
    // Don't acknowledge a local-only change if it rejects the new slot.
    if guard.daemon_attached {
        let client = DaemonClient::new(&guard.socket_path);
        if let Err(error) = orch.agent_mut().session_mut().flush_meta() {
            return Response::error("500 Internal Server Error", error.to_string());
        }
        if let Err(error) = client
            .session_orch(&guard.workspace, orch.agent().session_id(), payload.clone())
            .await
        {
            return daemon_response(Err(error));
        }
    }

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
            if payload.get("model").is_none()
                && let Some(spec) = saved.model.as_ref()
                && let Ok(restored) = resolve_web_slot(
                    &guard.config,
                    guard.provider_config.as_ref(),
                    &guard.catalog,
                    &guard.resilience,
                    spec,
                )
            {
                orch.set_active_slot(restored);
            }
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

    if let Some(planner_spec) = payload.get("planner").and_then(ModelSpec::from_json) {
        match resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            &planner_spec,
        ) {
            Ok(new_slot) => {
                let label = new_slot.display_label();
                let recorded = new_slot.spec();
                orch.set_planner(new_slot);
                saved.planner = Some(recorded);
                if persist_global {
                    let _ = saved.save_default();
                }
                message = Some(format!("planner → {label}"));
            }
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    }

    if let Some(exec_spec) = payload.get("executor").and_then(ModelSpec::from_json) {
        match resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            &exec_spec,
        ) {
            Ok(new_slot) => {
                let label = new_slot.display_label();
                let recorded = new_slot.spec();
                orch.set_executor(new_slot);
                saved.executor = Some(recorded);
                if persist_global {
                    let _ = saved.save_default();
                }
                message = Some(format!("executor → {label}"));
            }
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    }

    if let Some(target) = payload.get("model").and_then(ModelSpec::from_json) {
        if guard.provider_config.is_none() && target.provider.is_none() {
            return Response::error("503 Service Unavailable", "no provider configured");
        }
        match resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            &target,
        ) {
            Ok(new_slot) => {
                let label = new_slot.display_label();
                let recorded = new_slot.spec();
                orch.set_active_slot(new_slot);
                if orch.is_enabled() && !orch.is_free_mode() {
                    match orch.mode() {
                        Mode::Plan => saved.planner = Some(recorded),
                        Mode::Execute => saved.executor = Some(recorded),
                    }
                } else {
                    saved.model = Some(recorded);
                }
                if persist_global {
                    let _ = saved.save_default();
                }
                message = Some(format!("switched model → {label}"));
            }
            Err(error) => return Response::error("400 Bad Request", error.to_string()),
        }
    }

    apply_web_catalog_limits(
        orch,
        &guard.config,
        guard.provider_config.as_ref(),
        &guard.catalog,
    );

    if let Some(agent_req) = payload.get("agent").and_then(Value::as_str) {
        let Some(idx) = guard
            .agents
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(agent_req))
        else {
            return Response::error("400 Bad Request", format!("unknown agent `{agent_req}`"));
        };
        let def = guard.agents[idx].clone();
        let sys = render_agent_system_for_web(
            &def,
            &guard.config,
            &guard.workspace,
            guard.session_workspace.as_deref(),
            orch.agent().scratch_dir(),
        );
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
                    "model_provider": snapshot.model_provider,
                    "model_effort": snapshot.model_effort,
                    "planner": snapshot.planner,
                    "planner_provider": snapshot.planner_provider,
                    "planner_effort": snapshot.planner_effort,
                    "executor": snapshot.executor,
                    "executor_provider": snapshot.executor_provider,
                    "executor_effort": snapshot.executor_effort,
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
            "model_provider": snapshot.model_provider,
            "model_effort": snapshot.model_effort,
            "planner": snapshot.planner,
            "planner_provider": snapshot.planner_provider,
            "planner_effort": snapshot.planner_effort,
            "executor": snapshot.executor,
            "executor_provider": snapshot.executor_provider,
            "executor_effort": snapshot.executor_effort,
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

    let built = match config.build_for_model(
        &config.model,
        &config.cached_models(),
        guard.resilience.clone(),
    ) {
        Ok((built, _, _)) => built,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let provider_arc: Arc<dyn myriad_wire::Provider> = Arc::from(built);
    let mut tools = ToolRegistry::core();
    for warn in myriad_core::session_builder::attach_configured_extensions(
        &mut tools,
        &guard.config,
        &guard.workspace,
    )
    .await
    {
        eprintln!("warn: {warn}");
    }
    let mut options = AgentOptions::new(&config.model);
    options.memory = guard.config.memory;
    options.max_tool_rounds = guard.config.agent.max_tool_rounds.filter(|&r| r > 0);
    options.cache_ttl = guard.config.agent.normalized_cache_ttl();
    let cached_models = config.cached_models();
    options.reasoning_effort = cached_models
        .iter()
        .find(|m| m.id == config.model)
        .and_then(myriad_wire::ModelInfo::default_reasoning_effort)
        .or_else(|| myriad_wire::ModelInfo::new(&config.model).default_reasoning_effort());
    let session = guard
        .store
        .new_session_in(guard.session_workspace.as_deref())
        .unwrap_or_else(|_| SessionTree::in_memory());
    let scratch_dir = if myriad_core::agent::is_ephemeral_workspace(&guard.workspace) {
        guard.workspace.clone()
    } else {
        myriad_core::agent::scratch_root_for(session.id())
    };
    options.system = myriad_core::session_builder::render_system_prompt(
        None,
        &guard.config,
        &guard.workspace,
        guard.session_workspace.as_deref(),
        Some(&scratch_dir),
    );
    let tool_ctx =
        myriad_core::session_builder::build_tool_context(&guard.config, &guard.workspace)
            .unwrap_or_else(|_| ToolContext::new(&guard.workspace));
    let agent = Agent::new(provider_arc, tools, tool_ctx, options).with_session(session);
    let mut orchestrator = Orchestrator::new(agent, Guardrails::default())
        .with_adaptive(guard.config.routing.adaptive_enabled())
        .with_budget_spec(guard.config.budget.to_spec())
        .with_provider_name(provider.clone());
    guard.provider_config = Some(config.clone());
    guard.catalog.clear();
    let saved = if guard.vault_dir.is_none() {
        SavedOrchConfig::load_default()
    } else {
        SavedOrchConfig::default()
    };
    orchestrator.set_enabled(saved.enabled);
    if let Some(spec) = saved.planner.as_ref()
        && let Ok(slot) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orchestrator.set_planner(slot);
    }
    if let Some(spec) = saved.executor.as_ref()
        && let Ok(slot) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orchestrator.set_executor(slot);
    }
    if !orchestrator.is_enabled()
        && let Some(spec) = saved.model.as_ref()
        && let Ok(slot) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orchestrator.set_active_slot(slot);
    }
    apply_web_catalog_limits(
        &mut orchestrator,
        &guard.config,
        guard.provider_config.as_ref(),
        &guard.catalog,
    );
    let _ = orchestrator.sync_session_meta(None, None);
    rebind_session_swarm(&guard, &mut orchestrator);
    let snapshot = OrchSnapshot::of(Some(&orchestrator));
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

async fn subagent_continue(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let id = string_field(&payload, "id");
    let task = string_field(&payload, "task");
    if id.is_empty() || task.is_empty() {
        return Response::error("400 Bad Request", "subagent id and follow-up are required");
    }

    let guard = state.lock().await;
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
    let parent_id = orch.agent().session_id().to_string();
    if guard.daemon_attached {
        drop(slot);
        let client = DaemonClient::new(&guard.socket_path);
        let workspace = guard.workspace.clone();
        drop(guard);
        return match client
            .subagent_continue(&workspace, &parent_id, &id, &task)
            .await
        {
            Ok(value) => Response::json("202 Accepted", value),
            Err(error) => daemon_response(Err(error)),
        };
    }
    drop(guard);
    let result = orch.agent().continue_subagent(&id, &task).await;
    if result.is_error {
        return Response::error("400 Bad Request", result.content);
    }
    Response::json("202 Accepted", json!({ "ok": true, "id": id }))
}

async fn chat_cancel(state: &Arc<Mutex<WebState>>) -> Response {
    let (daemon_attached, socket_path, session_id) = {
        let guard = state.lock().await;
        guard
            .cancel_tx
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        (
            guard.daemon_attached,
            guard.socket_path.clone(),
            guard.cached_snapshot().session_id,
        )
    };
    if daemon_attached && !session_id.is_empty() && socket_path.exists() {
        let _ = DaemonClient::new(&socket_path)
            .turn_cancel(&session_id)
            .await;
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
    initial_cancel: u64,
    sink: &mut (dyn FnMut(TurnEvent) + Send),
) -> TurnReport {
    run_turn_with_images(state, message, &[], initial_cancel, sink).await
}

fn parse_turn_images(payload: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(arr) = payload.get("images").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if arr.len() > 4 {
        return Err("at most 4 images allowed per message".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let media_type = item
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let data = item
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if !matches!(
            media_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) {
            return Err(format!("unsupported image media_type `{media_type}`"));
        }
        if data.is_empty() || data.len() > 6_800_000 {
            return Err("invalid image payload size (max ~5 MiB per image)".into());
        }
        out.push((media_type, data));
    }
    Ok(out)
}

pub async fn run_turn_with_images(
    state: &Arc<Mutex<WebState>>,
    message: &str,
    images: &[(String, String)],
    initial_cancel: u64,
    sink: &mut (dyn FnMut(TurnEvent) + Send),
) -> TurnReport {
    state.lock().await.emit_status(true);
    // Snapshot everything the handoff loop needs BEFORE taking the
    // orchestrator lock. The loop must never await the WebState lock while
    // holding the orchestrator lock: `orch()`'s agent-switch path takes
    // them in the opposite order and the two would deadlock the whole Hub.
    let (orchestrator, workspace, active_agent, mut cancel_rx, catalog_snap) = {
        let guard = state.lock().await;
        let _ = guard.cancel_tx.borrow();
        (
            Arc::clone(&guard.orchestrator),
            guard.workspace.clone(),
            guard.active_agent_name(),
            guard.cancel_tx.subscribe(),
            (
                guard.config.clone(),
                guard.provider_config.clone(),
                guard.catalog.clone(),
            ),
        )
    };
    // Compare against the generation captured when the request entered the
    // server. A cancel that arrives before the orchestrator lock is available
    // must still abort this turn instead of being marked as "seen".
    let mut slot = orchestrator.lock().await;
    if *cancel_rx.borrow_and_update() != initial_cancel {
        drop(slot);
        sink(TurnEvent::Error {
            message: "Turn interrupted".into(),
        });
        state.lock().await.emit_status(false);
        return TurnReport {
            result: Err("Turn interrupted".into()),
            mode: "interrupted".into(),
            model: "-".into(),
        };
    }
    let Some(orch) = slot.as_mut() else {
        drop(slot);
        let message = "no provider configured: add an API key in the Vault panel".to_string();
        sink(TurnEvent::Error {
            message: message.clone(),
        });
        state.lock().await.emit_status(false);
        return TurnReport {
            result: Err(message),
            mode: "offline".into(),
            model: "-".into(),
        };
    };

    orch.begin_goal(&message);
    orch.agent_mut().set_cancel(Some(cancel_rx.clone()));
    sink(TurnEvent::Mode {
        mode: orch.mode_label(),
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

    for handoff_round in 0..=myriad_core::Orchestrator::MAX_HANDOFFS {
        // Refresh catalog-derived limits per round (the active slot may have
        // swapped in a handoff): context limit gates auto-folding, effort
        // ladder gates effort selection (contract (c), mirroring the CLI driver).
        // Uses the pre-lock snapshot — never await WebState here (see above).
        {
            let (config, provider_config, catalog) = &catalog_snap;
            apply_web_catalog_limits(orch, config, provider_config.as_ref(), catalog);
        }
        let round_res = {
            let mut forward = |event: AgentEvent| sink(TurnEvent::from_agent(event));
            if is_plan_prefix {
                orch.plan(&current_prompt, &mut forward).await
            } else if handoff_round == 0 && !images.is_empty() {
                let mut blocks = Vec::with_capacity(images.len() + 1);
                if !current_prompt.is_empty() {
                    blocks.push(myriad_wire::ContentBlock::text(current_prompt.clone()));
                }
                for (media_type, data) in images {
                    blocks.push(myriad_wire::ContentBlock::image(media_type, data));
                }
                orch.turn_with_blocks(blocks, &mut forward).await
            } else {
                orch.turn(&current_prompt, &mut forward).await
            }
        };
        result = round_res;
        if let Ok(outcome) = &result
            && matches!(
                &outcome.stop_reason,
                StopReason::Other(reason) if reason == "interrupted"
            )
        {
            orch.agent_mut().set_cancel(None);
            orch.on_user_interrupt();
            interrupted = true;
            break;
        }
        if let Some((_, prompt)) = orch.continuation(handoff_round, result.as_ref().err()) {
            sink(TurnEvent::Mode {
                mode: orch.mode_label(),
            });
            current_prompt = prompt.into();
            is_plan_prefix = false;
            continue;
        }
        break;
    }

    orch.agent_mut().set_cancel(None);
    if !interrupted {
        orch.finish_user_turn();
    }
    let _ = orch.sync_session_meta(Some(&active_agent), swarm_flag);

    let mode = orch.mode_label();
    let model = orch.agent().model().to_string();
    let snapshot = OrchSnapshot::of(Some(orch));
    let outcome = if interrupted {
        sink(TurnEvent::Mode { mode: mode.clone() });
        match result {
            Ok(outcome) => {
                sink(TurnEvent::Usage {
                    input_tokens: outcome.usage.input_tokens,
                    output_tokens: outcome.usage.output_tokens,
                    cache_read_tokens: outcome.usage.cache_read_tokens,
                    cache_write_tokens: outcome.usage.cache_write_tokens,
                    reasoning_tokens: outcome.usage.reasoning_tokens,
                    elapsed_ms: outcome.elapsed_ms,
                });
                sink(TurnEvent::Done {
                    stop_reason: "interrupted".into(),
                    model: Some(outcome.model.clone()),
                    reasoning_effort: outcome.reasoning_effort.clone(),
                });
                Ok(outcome)
            }
            Err(error) => {
                sink(TurnEvent::Error {
                    message: error.to_string(),
                });
                Err(error)
            }
        }
    } else {
        match result {
            Ok(outcome) => {
                sink(TurnEvent::Usage {
                    input_tokens: outcome.usage.input_tokens,
                    output_tokens: outcome.usage.output_tokens,
                    cache_read_tokens: outcome.usage.cache_read_tokens,
                    cache_write_tokens: outcome.usage.cache_write_tokens,
                    reasoning_tokens: outcome.usage.reasoning_tokens,
                    elapsed_ms: outcome.elapsed_ms,
                });
                sink(TurnEvent::Mode { mode: mode.clone() });
                sink(TurnEvent::Done {
                    stop_reason: stop_reason_label(&outcome.stop_reason),
                    model: Some(outcome.model.clone()),
                    reasoning_effort: outcome.reasoning_effort.clone(),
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
    let images = match parse_turn_images(&payload) {
        Ok(imgs) => imgs,
        Err(err) => return Response::error("400 Bad Request", err),
    };
    if message.is_empty() && images.is_empty() {
        return Response::error("400 Bad Request", "empty message");
    }

    let mut thinking = String::new();
    let mut tools = Vec::new();
    let initial_cancel = {
        let guard = state.lock().await;
        *guard.cancel_tx.borrow()
    };
    let mut sink = |event: TurnEvent| collect_event(event, &mut thinking, &mut tools);
    let report = run_turn(state, &message, initial_cancel, &mut sink).await;

    match report.result {
        Ok(outcome) => Response::json(
            "200 OK",
            json!({
                "reply": outcome.text,
                "thinking": thinking,
                "tools": tools,
                "mode": report.mode,
                "model": outcome.model,
                "reasoning_effort": outcome.reasoning_effort,
                "stop_reason": stop_reason_label(&outcome.stop_reason),
                "usage": {
                    "input_tokens": outcome.usage.input_tokens,
                    "output_tokens": outcome.usage.output_tokens,
                    "cache_read_tokens": outcome.usage.cache_read_tokens,
                    "cache_write_tokens": outcome.usage.cache_write_tokens,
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
    let images = match parse_turn_images(&payload) {
        Ok(imgs) => imgs,
        Err(err) => return Response::error("400 Bad Request", err),
    };
    if message.is_empty() && images.is_empty() {
        return Response::error("400 Bad Request", "empty message");
    }
    let interrupt = payload
        .get("interrupt")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let initial_cancel = {
        let guard = state.lock().await;
        if interrupt {
            guard
                .cancel_tx
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        *guard.cancel_tx.borrow()
    };
    let (sender, receiver) = mpsc::unbounded_channel::<String>();
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let (daemon_attached, socket_path, workspace, session_workspace, session_id) = {
            let guard = state.lock().await;
            (
                guard.daemon_attached,
                guard.socket_path.clone(),
                guard.workspace.clone(),
                guard.session_workspace.clone(),
                guard.cached_snapshot().session_id,
            )
        };
        if daemon_attached && images.is_empty() && !session_id.is_empty() && socket_path.exists() {
            let client = DaemonClient::new(&socket_path);
            if interrupt {
                let _ = client.turn_cancel(&session_id).await;
            }
            let mut attempt = 0;
            let started = loop {
                match client.turn_start(&workspace, &session_id, &message).await {
                    Ok(started) => break Ok(started),
                    Err(error)
                        if interrupt
                            && attempt < 200
                            && error.to_string().contains("already in progress") =>
                    {
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(error) => break Err(error),
                }
            };
            match started {
                Ok(started) => {
                    let since = started.get("since").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let error_sender = sender.clone();
                    let event_bus = state.lock().await.events.clone();
                    if let Err(error) = client
                        .subscribe_session(&session_id, since, sender, Some(event_bus))
                        .await
                    {
                        let _ = error_sender.send(sse_frame(&TurnEvent::Error {
                            message: format!("daemon event stream failed: {error}"),
                        }));
                    }
                    let guard = state.lock().await;
                    let orchestrator = Arc::clone(&guard.orchestrator);
                    let store = guard.store.clone();
                    drop(guard);
                    if let Ok(mut slot) = orchestrator.try_lock()
                        && let Some(orch) = slot.as_mut()
                        && orch.agent().session_id() == session_id
                        && let Ok(tree) =
                            store.open_for_workspace(&session_id, session_workspace.as_deref())
                    {
                        orch.replace_session(tree);
                        let snap = OrchSnapshot::of(Some(orch));
                        drop(slot);
                        state.lock().await.store_snapshot(snap);
                    }
                    return;
                }
                Err(error) => {
                    let _ = sender.send(sse_frame(&TurnEvent::Error {
                        message: format!("daemon refused the turn: {error}"),
                    }));
                    return;
                }
            }
        }
        // Fallback: in-process execution. An unbounded frame queue keeps
        // provider deltas lossless even when the browser reader is briefly
        // slower than generation; the HTTP writer applies its own socket
        // timeout while draining.
        let (event_bus, event_session) = {
            let guard = state.lock().await;
            (
                Arc::clone(&guard.events),
                guard.cached_snapshot().session_id,
            )
        };
        let mut sink = |event: TurnEvent| {
            event_bus.emit(
                "foreground_turn",
                json!({
                    "session_id": event_session,
                    "event": event.clone(),
                }),
            );
            let _ = sender.send(sse_frame(&event));
        };
        let _ = run_turn_with_images(&state, &message, &images, initial_cancel, &mut sink).await;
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
    let list = guard
        .store
        .list_for_workspace(guard.session_workspace.as_deref())
        .unwrap_or_default();
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    let (active_workspace, active_project_id, active_project_name) = active_project_info(&guard);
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
                "standalone_sessions": standalone_sessions,
                "projects": projects,
                "active_workspace": active_workspace,
                "active_project_id": active_project_id,
                "active_project_name": active_project_name,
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
    if let Err(error) = orch.agent_mut().fork_to(&node_id) {
        return Response::error("400 Bad Request", error.to_string());
    }
    let snapshot = OrchSnapshot::of(Some(orch));
    let payload = session_payload(&guard, orch);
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
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    drop(slot);
    guard.store_snapshot(snapshot);
    Response::json("200 OK", json!({ "ok": true }))
}

async fn session_new(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let req_payload = request.json();
    let has_workspace_key = req_payload
        .as_object()
        .is_some_and(|obj| obj.contains_key("workspace"));
    let requested_workspace = req_payload
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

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
    let target_workspace = if has_workspace_key {
        match requested_workspace {
            Some(dir) => match guard.projects.add(&dir, None) {
                Ok(entry) => Some(PathBuf::from(entry.path)),
                Err(error) => return Response::error("400 Bad Request", error.to_string()),
            },
            None => None,
        }
    } else {
        guard.session_workspace.clone()
    };
    let same_scope = guard
        .session_workspace
        .as_deref()
        .map(canonical_path_string)
        == target_workspace.as_deref().map(canonical_path_string);
    if same_scope
        && orch.agent().session().is_empty()
        && orch.agent_mut().session_mut().flush_meta().is_ok()
        && guard.store.open(orch.agent().session_id()).is_ok()
    {
        let snapshot = OrchSnapshot::of(Some(orch));
        let payload = session_payload(&guard, orch);
        drop(slot);
        guard.store_snapshot(snapshot);
        return Response::json("200 OK", payload);
    }
    if has_workspace_key
        && !same_scope
        && let Err(error) = rebind_web_workspace(&mut guard, orch, target_workspace)
    {
        return Response::error("400 Bad Request", error.to_string());
    }
    let mut tree = match guard
        .store
        .new_session_in(guard.session_workspace.as_deref())
    {
        Ok(tree) => tree,
        Err(error) => return Response::error("500 Internal Server Error", error.to_string()),
    };
    let active_agent = guard.active_agent_name();
    let saved = if guard.vault_dir.is_none() {
        SavedOrchConfig::load_default()
    } else {
        SavedOrchConfig::default()
    };
    if let Err(error) = tree.update_meta(|m| {
        m.orch_enabled = saved.enabled;
        m.planner = saved.planner.clone();
        m.executor = saved.executor.clone();
        m.model = saved.model.clone();
        m.agent = Some(active_agent.clone());
    }) {
        return Response::error("500 Internal Server Error", error.to_string());
    }
    if let Err(error) = tree.flush_meta() {
        return Response::error("500 Internal Server Error", error.to_string());
    }
    orch.replace_session(tree);
    orch.set_enabled(saved.enabled);
    if let Some(spec) = saved.planner.as_ref()
        && let Ok(slot) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orch.set_planner(slot);
    }
    if let Some(spec) = saved.executor.as_ref()
        && let Ok(slot) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orch.set_executor(slot);
    }
    if !orch.is_enabled()
        && let Some(spec) = saved.model.as_ref()
        && let Ok(slot) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orch.set_active_slot(slot);
    }
    apply_web_catalog_limits(
        orch,
        &guard.config,
        guard.provider_config.as_ref(),
        &guard.catalog,
    );
    let _ = orch.sync_session_meta(Some(&active_agent), None);
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    let payload = session_payload(&guard, orch);
    drop(slot);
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

    let Some(orch) = slot.as_mut() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    let target_ws = meta
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir());
    if target_ws.is_some() || guard.session_workspace.is_some() {
        let _ = rebind_web_workspace(&mut guard, orch, target_ws);
    }

    if let Some(agent_name) = meta.agent.as_deref()
        && let Some(idx) = guard
            .agents
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(agent_name))
    {
        guard.active_agent = idx;
    }
    let scratch = if myriad_core::agent::is_ephemeral_workspace(&guard.workspace) {
        guard.workspace.clone()
    } else {
        myriad_core::agent::scratch_root_for(tree.id())
    };
    let rendered_system = guard.agents.get(guard.active_agent).map(|def| {
        render_agent_system_for_web(
            def,
            &guard.config,
            &guard.workspace,
            guard.session_workspace.as_deref(),
            Some(&scratch),
        )
    });
    if let Some(sys) = rendered_system {
        orch.agent_mut().set_system(sys);
    }
    orch.replace_session(tree);
    if let Some(spec) = meta.planner.as_ref()
        && let Ok(s) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orch.set_planner(s);
    }
    if let Some(spec) = meta.executor.as_ref()
        && let Ok(s) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orch.set_executor(s);
    }
    if !orch.is_enabled()
        && let Some(spec) = meta.model.as_ref()
        && let Ok(s) = resolve_web_slot(
            &guard.config,
            guard.provider_config.as_ref(),
            &guard.catalog,
            &guard.resilience,
            spec,
        )
    {
        orch.set_active_slot(s);
    }
    apply_web_catalog_limits(
        orch,
        &guard.config,
        guard.provider_config.as_ref(),
        &guard.catalog,
    );
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    let mut response = session_payload(&guard, orch);
    drop(slot);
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
    let list = guard
        .store
        .list_for_workspace(guard.session_workspace.as_deref())
        .unwrap_or_default();
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "summary": summary,
            "sessions": list,
            "standalone_sessions": standalone_sessions,
            "projects": projects,
        }),
    )
}

async fn session_delete(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let session_id = string_field(&payload, "session_id");
    if session_id.is_empty() {
        return Response::error("400 Bad Request", "session_id is required");
    }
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
    if session_id == active_id {
        let tree = match guard
            .store
            .new_session_in(guard.session_workspace.as_deref())
        {
            Ok(tree) => tree,
            Err(error) => return Response::error("500 Internal Server Error", error.to_string()),
        };
        if let Some(orch) = slot.as_mut() {
            orch.replace_session(tree);
            rebind_session_swarm(&guard, orch);
        }
    }
    let deleted = match guard.store.delete(&session_id) {
        Ok(deleted) => deleted,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let snapshot = OrchSnapshot::of(slot.as_ref());
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    let payload = slot
        .as_ref()
        .map(|orch| session_payload(&guard, orch))
        .unwrap_or_else(|| {
            json!({
                "sessions": guard
                    .store
                    .list_for_workspace(guard.session_workspace.as_deref())
                    .unwrap_or_default(),
                "standalone_sessions": standalone_sessions,
                "projects": projects,
            })
        });
    drop(slot);
    guard.store_snapshot(snapshot);
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "deleted": deleted,
            "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null),
            "sessions": payload.get("sessions").cloned().unwrap_or_else(|| json!([])),
            "standalone_sessions": payload.get("standalone_sessions").cloned().unwrap_or_else(|| json!([])),
            "projects": payload.get("projects").cloned().unwrap_or_else(|| json!([])),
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
    let source = orch.agent().session();
    let result = if let Some(before) = payload.get("before_node") {
        guard
            .store
            .fork_before_turn(source, before.as_str().unwrap_or_default())
            .map(|(tree, prompt)| (tree, Some(prompt)))
    } else {
        guard
            .store
            .fork_clone(source, node_id.as_deref(), title.as_deref())
            .map(|tree| (tree, None))
    };
    let (forked, prompt) = match result {
        Ok(value) => value,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    orch.replace_session(forked);
    rebind_session_swarm(&guard, orch);
    let snapshot = OrchSnapshot::of(Some(orch));
    let mut response = session_payload(&guard, orch);
    if let Some(prompt) = prompt {
        response["prefill_prompt"] = json!(prompt);
    }
    drop(slot);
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

    let sessions = guard
        .store
        .list_for_workspace(guard.session_workspace.as_deref())
        .unwrap_or_default();
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    let (active_workspace, active_project_id, active_project_name) = active_project_info(&guard);
    let mut transcript = session_to_transcript(orch.agent().session());
    attach_subagent_transcripts(&mut transcript, &guard.store, orch.agent().session_id());
    let turns = orch.agent().session().user_turns();
    let can_unrevert = orch.agent().can_unrevert();
    let last_usage = turns
        .iter()
        .rev()
        .find_map(|turn| session.checkpoint_for(&turn.node_id))
        .and_then(|checkpoint| checkpoint.usage.as_ref())
        .map(|usage| {
            json!({
                "input_tokens": usage.input_tokens,
                "output_tokens": usage.output_tokens,
                "cache_read_tokens": usage.cache_read_tokens,
                "cache_write_tokens": usage.cache_write_tokens,
                "reasoning_tokens": usage.reasoning_tokens,
            })
        });

    let model_provider = orch
        .active_slot()
        .read()
        .ok()
        .and_then(|s| s.provider_name.clone());
    json!({
        "configured": true,
        "session_id": orch.agent().session_id(),
        "title": session.summary().title,
        "model": orch.agent().model(),
        "model_provider": model_provider,
        "model_effort": orch.agent().reasoning_effort(),
        "planner_provider": orch.planner_slot().provider_name,
        "planner_effort": orch.planner_slot().reasoning_effort,
        "executor_provider": orch.executor_slot().provider_name,
        "executor_effort": orch.executor_slot().reasoning_effort,
        "cursor": session.cursor(),
        "nodes": nodes,
        "branches": branches,
        "sessions": sessions,
        "standalone_sessions": standalone_sessions,
        "projects": projects,
        "active_workspace": active_workspace,
        "active_project_id": active_project_id,
        "active_project_name": active_project_name,
        "transcript": transcript,
        "turns": turns,
        "can_unrevert": can_unrevert,
        "last_usage": last_usage,
    })
}

/// Aggregate session-wide diff for the Web review panel.
///
/// Uses the Git shadow-tree snapshots recorded on each turn when available
/// (baseline before the first turn vs. the current workspace) and falls back to
/// the per-turn file backups otherwise, so non-Git workspaces still get a diff.
async fn session_diff(state: &Arc<Mutex<WebState>>) -> Response {
    let (workspace, session_id, turns, checkpoints) = {
        let guard = state.lock().await;
        if guard.session_workspace.is_none() {
            return Response::json(
                "200 OK",
                json!({
                    "session_id": guard.cached_snapshot().session_id,
                    "source": "none",
                    "workspace_bound": false,
                    "files": [],
                    "total_additions": 0,
                    "total_deletions": 0,
                }),
            );
        }
        let orchestrator = Arc::clone(&guard.orchestrator);
        let workspace = guard.workspace.clone();
        drop(guard);

        let Ok(slot) = orchestrator.try_lock() else {
            return Response::json(
                "409 Conflict",
                json!({ "error": "a turn is in progress", "busy": true }),
            );
        };
        let Some(orch) = slot.as_ref() else {
            return Response::error("503 Service Unavailable", "no provider configured");
        };
        let session = orch.agent().session();
        let turns = session.user_turns();
        let checkpoints: Vec<TurnCheckpoint> = turns
            .iter()
            .filter_map(|turn| session.checkpoint_for(&turn.node_id).cloned())
            .collect();
        (
            workspace,
            orch.agent().session_id().to_string(),
            turns,
            checkpoints,
        )
    };

    let scratch = myriad_core::session::default_home().join("checkpoints");
    let base_tree = checkpoints.iter().find_map(|c| c.git_tree.clone());
    // Git capture/diff and backup reads are blocking filesystem work: keep
    // them off the async runtime and never hold a lock across them. All
    // state they need was cloned out of the locks above.
    let base_tree_blocking = base_tree.clone();
    let (head_tree, source, diff) = tokio::task::spawn_blocking(move || {
        let head_tree = CheckpointStore::capture_git_tree(&workspace, &scratch);
        let mut source = "checkpoint";
        let mut diff = TreeDiff::default();
        if let (Some(from), Some(to)) = (base_tree_blocking.as_deref(), head_tree.as_deref()) {
            if from == to {
                source = "git_tree";
            } else if let Ok(tree) = CheckpointStore::diff_git_trees(&workspace, from, to) {
                source = "git_tree";
                diff = tree;
            }
        }
        if source != "git_tree" {
            diff = backup_diff(&workspace, &checkpoints);
        }
        (head_tree, source, diff)
    })
    .await
    .unwrap_or((None, "checkpoint", TreeDiff::default()));

    let added: usize = diff.files.iter().map(|file| file.added).sum();
    let removed: usize = diff.files.iter().map(|file| file.removed).sum();
    let stat = if diff.files.is_empty() {
        "No session changes".to_string()
    } else {
        format!(
            "{} file{} changed, +{added} \u{2212}{removed}",
            diff.files.len(),
            if diff.files.len() == 1 { "" } else { "s" }
        )
    };

    Response::json(
        "200 OK",
        json!({
            "session_id": session_id,
            "source": source,
            "base_tree": base_tree,
            "head_tree": head_tree,
            "stat": stat,
            "files": diff.files,
            "diff": diff.patch,
            "turns": turns.len(),
        }),
    )
}

/// Largest backup/current file whose content is read into a session diff.
const MAX_DIFF_READ_BYTES: u64 = 2 * 1024 * 1024;

/// A recorded relative path is only usable when every component is a plain
/// name: no `..`, no `.`, no root/prefix, never absolute.
fn valid_rel_path(rel: &str) -> bool {
    use std::path::Component;
    if rel.is_empty() {
        return false;
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return false;
    }
    let mut any = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => any = true,
            _ => return false,
        }
    }
    any
}

/// Checkpoint backups are only trusted below a checkpoints root: the global
/// `~/.myriad/checkpoints` store root, or a workspace-local
/// `.myriad/checkpoints` root. The backup must canonicalize (symlinks
/// resolved) under one of them; anything else is rejected.
fn backup_under_checkpoints_root(workspace: &Path, backup: &Path) -> bool {
    if !backup.is_absolute() {
        return false;
    }
    let Ok(canonical) = backup.canonicalize() else {
        return false;
    };
    let roots = [
        myriad_core::session::default_home().join("checkpoints"),
        workspace.join(".myriad").join("checkpoints"),
    ];
    roots.iter().any(|root| {
        root.canonicalize()
            .map(|root| canonical.starts_with(root))
            .unwrap_or(false)
    })
}

enum CappedRead {
    Text(String),
    TooLarge,
    Unreadable,
}

fn read_capped(path: &Path) -> CappedRead {
    let Ok(metadata) = std::fs::metadata(path) else {
        return CappedRead::Unreadable;
    };
    if metadata.len() > MAX_DIFF_READ_BYTES {
        return CappedRead::TooLarge;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => CappedRead::Text(text),
        Err(_) => CappedRead::Unreadable,
    }
}

/// Added/removed line counts computed from the full texts. `text_diff`
/// returns a render-truncated patch, so counting its `+`/`-` lines would
/// undercount large diffs; count from the raw contents instead (LCS for
/// modest inputs, multiset difference as the large-input fallback).
fn count_line_changes(old: &str, new: &str) -> (usize, usize) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    if old_lines.len().saturating_mul(new_lines.len()) <= 400 * 400 {
        let cols = new_lines.len() + 1;
        let mut table = vec![0u32; (old_lines.len() + 1) * cols];
        for i in (0..old_lines.len()).rev() {
            for j in (0..new_lines.len()).rev() {
                table[i * cols + j] = if old_lines[i] == new_lines[j] {
                    table[(i + 1) * cols + j + 1] + 1
                } else {
                    table[(i + 1) * cols + j].max(table[i * cols + j + 1])
                };
            }
        }
        let common = table[0] as usize;
        return (new_lines.len() - common, old_lines.len() - common);
    }
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for line in &old_lines {
        *counts.entry(line).or_default() += 1;
    }
    let mut common = 0usize;
    for line in &new_lines {
        if let Some(remaining) = counts.get_mut(line)
            && *remaining > 0
        {
            *remaining -= 1;
            common += 1;
        }
    }
    (new_lines.len() - common, old_lines.len() - common)
}

/// Rebuild a session diff from per-turn file backups when no Git tree exists.
fn backup_diff(workspace: &Path, checkpoints: &[TurnCheckpoint]) -> TreeDiff {
    use std::collections::BTreeMap;

    let mut originals: BTreeMap<String, Option<std::path::PathBuf>> = BTreeMap::new();
    for checkpoint in checkpoints {
        for file in &checkpoint.files {
            originals
                .entry(file.rel_path.clone())
                .or_insert_with(|| file.backup.clone());
        }
    }

    let mut diff = TreeDiff::default();
    for (path, backup) in originals {
        if !valid_rel_path(&path) {
            continue;
        }
        if let Some(backup_path) = backup.as_ref()
            && !backup_under_checkpoints_root(workspace, backup_path)
        {
            continue;
        }
        let abs = workspace.join(&path);
        let old_exists = backup.as_ref().is_some_and(|path| path.is_file());
        let new_exists = abs.is_file();
        if !old_exists && !new_exists {
            continue;
        }
        let status = match (old_exists, new_exists) {
            (false, true) => "added",
            (true, false) => "deleted",
            _ => "modified",
        };
        let old = match backup.as_ref() {
            Some(backup_path) => read_capped(backup_path),
            None => CappedRead::Text(String::new()),
        };
        let new = if new_exists {
            read_capped(&abs)
        } else {
            CappedRead::Text(String::new())
        };
        if matches!(old, CappedRead::TooLarge) || matches!(new, CappedRead::TooLarge) {
            diff.patch.push_str(&format!(
                "\\ {path}: content exceeds the 2 MiB diff limit; diff skipped\n"
            ));
            diff.files.push(FileDiffStat {
                path,
                added: 0,
                removed: 0,
                status: status.into(),
            });
            continue;
        }
        match (old, new) {
            (CappedRead::Text(old), CappedRead::Text(new))
                if old_exists && new_exists && old == new =>
            {
                continue;
            }
            (CappedRead::Text(old), CappedRead::Text(new)) => {
                let patch = text_diff(&path, &old, &new);
                let (added, removed) = count_line_changes(&old, &new);
                diff.patch.push_str(&patch);
                diff.files.push(FileDiffStat {
                    path,
                    added,
                    removed,
                    status: status.into(),
                });
            }
            _ => {
                // Binary or unreadable content still belongs in the review list.
                diff.files.push(FileDiffStat {
                    path,
                    added: 0,
                    removed: 0,
                    status: status.into(),
                });
            }
        }
    }
    diff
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
            ContentBlock::Text(chunk)
            | ContentBlock::Thinking(chunk)
            | ContentBlock::ThinkingSigned { text: chunk, .. } => {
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
            ContentBlock::Image { media_type, .. } => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&format!("[image: {media_type}]"));
            }
            ContentBlock::ToolResult(_)
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::GeminiReplay { .. } => {}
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
    let mon = state.swarm_monitor.lock().ok().and_then(|g| g.clone())?;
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
            let prev = counts.get(status_str).and_then(Value::as_u64).unwrap_or(0);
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
    let (daemon_attached, socket_path, session_id, in_process, subagents) = {
        let guard = state.lock().await;
        let session_id = guard
            .orchestrator
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|o| o.agent().session_id().to_string()))
            .unwrap_or_else(|| guard.cached_snapshot().session_id);
        let in_process = in_process_snapshot(&guard, since);
        let subagents = list_session_subagents(&guard, &session_id);
        (
            guard.daemon_attached,
            guard.socket_path.clone(),
            session_id,
            in_process,
            subagents,
        )
    };
    if daemon_attached && !session_id.is_empty() && socket_path.exists() {
        let client = DaemonClient::new(&socket_path);
        if let Ok(raw) = client.session_swarm(&session_id).await {
            let workers = raw.get("workers").and_then(Value::as_array);
            let board = raw.get("board").and_then(Value::as_array);
            if workers.is_some_and(|w| !w.is_empty()) || board.is_some_and(|b| !b.is_empty()) {
                let mut counts: serde_json::Map<String, Value> = serde_json::Map::new();
                let tasks: Vec<Value> = workers
                    .into_iter()
                    .flatten()
                    .map(|w| {
                        let status_str =
                            w.get("status").and_then(Value::as_str).unwrap_or("running");
                        let prev = counts.get(status_str).and_then(Value::as_u64).unwrap_or(0);
                        counts.insert(status_str.into(), json!(prev + 1));
                        json!({
                            "id": w.get("id").cloned().unwrap_or_else(|| json!("")),
                            "title": w.get("title").cloned().unwrap_or_else(|| json!("")),
                            "status": status_str,
                            "deps": [],
                            "worker": w.get("id").cloned().unwrap_or_else(|| json!("")),
                            "worktree": w.get("worktree").cloned().unwrap_or(Value::Null),
                            "model": w.get("model").cloned().unwrap_or_else(|| json!("")),
                            "paused": w.get("paused").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect();
                let events: Vec<Value> = board
                    .into_iter()
                    .flatten()
                    .filter(|ev| ev.get("seq").and_then(Value::as_u64).unwrap_or(0) > since)
                    .cloned()
                    .collect();
                let cursor = board
                    .and_then(|b| b.last())
                    .and_then(|ev| ev.get("seq").and_then(Value::as_u64))
                    .unwrap_or(since);
                return Response::json(
                    "200 OK",
                    json!({
                        "connected": true,
                        "source": "daemon-session",
                        "socket": socket_path.display().to_string(),
                        "error": Value::Null,
                        "tasks": tasks,
                        "counts": Value::Object(counts),
                        "ready": [],
                        "events": events,
                        "cursor": cursor,
                        "subagents": subagents,
                    }),
                );
            }
        }
    }
    if let Some(mut session_snap) = in_process {
        if let Some(obj) = session_snap.as_object_mut() {
            obj.insert("subagents".into(), json!(subagents));
        }
        return Response::json("200 OK", session_snap);
    }
    let client = daemon(state).await;
    let mut daemon_snap = client.snapshot(since).await;
    let daemon_connected = daemon_snap
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(obj) = daemon_snap.as_object_mut() {
        if daemon_connected {
            obj.insert("source".into(), json!("daemon"));
        }
        obj.insert("subagents".into(), json!(subagents));
    }
    Response::json("200 OK", daemon_snap)
}

fn list_session_subagents(guard: &WebState, parent_id: &str) -> Vec<Value> {
    if parent_id.is_empty() {
        return Vec::new();
    }
    guard
        .store
        .list_children_with_meta(parent_id)
        .unwrap_or_default()
        .into_iter()
        .map(|(summary, meta)| {
            let role = meta
                .agent
                .as_deref()
                .and_then(|a| a.strip_prefix("subagent:"))
                .unwrap_or("general")
                .to_string();
            let model = meta.model.as_ref().map(|m| m.label());
            let effort = meta.model.as_ref().and_then(|m| m.reasoning_effort.clone());
            let status = if meta.completed_at_ms.is_some() {
                "done"
            } else {
                "running"
            };
            json!({
                "id": summary.id,
                "role": role,
                "title": summary.title,
                "model": model,
                "reasoning_effort": effort,
                "status": status,
                "message_count": summary.message_count,
                "updated_at_ms": summary.updated_at_ms,
                "preview": summary.preview,
            })
        })
        .collect()
}

async fn subagents_list(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let parent_id = guard.cached_snapshot().session_id;
    let subagents = list_session_subagents(&guard, &parent_id);
    Response::json(
        "200 OK",
        json!({
            "session_id": parent_id,
            "subagents": subagents,
        }),
    )
}

async fn subagent_detail(state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    let guard = state.lock().await;
    let parent_id = guard.cached_snapshot().session_id;
    let Ok(tree) = guard.store.open_readonly(id) else {
        return Response::error("404 Not Found", format!("unknown subagent `{id}`"));
    };
    if tree.meta().parent.as_deref() != Some(parent_id.as_str()) {
        return Response::error("403 Forbidden", "subagent does not belong to this session");
    }
    let meta = tree.meta().clone();
    let role = meta
        .agent
        .as_deref()
        .and_then(|a| a.strip_prefix("subagent:"))
        .unwrap_or("general")
        .to_string();
    let transcript = session_to_transcript(&tree);
    Response::json(
        "200 OK",
        json!({
            "id": meta.id,
            "role": role,
            "title": meta.title,
            "model": meta.model.as_ref().map(|m| m.label()),
            "reasoning_effort": meta.model.as_ref().and_then(|m| m.reasoning_effort.clone()),
            "status": if meta.completed_at_ms.is_some() { "done" } else { "running" },
            "updated_at_ms": meta.updated_at_ms,
            "transcript": transcript,
        }),
    )
}

async fn subagent_steer(request: &Request, state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    let payload = request.json();
    let instruction = string_field(&payload, "instruction");
    if instruction.is_empty() {
        return Response::error("400 Bad Request", "instruction is required");
    }
    let (orchestrator, store, parent_id) = {
        let guard = state.lock().await;
        (
            Arc::clone(&guard.orchestrator),
            guard.store.clone(),
            guard.cached_snapshot().session_id,
        )
    };
    let Ok(tree) = store.open_readonly(id) else {
        return Response::error("404 Not Found", format!("unknown subagent `{id}`"));
    };
    if tree.meta().parent.as_deref() != Some(parent_id.as_str()) {
        return Response::error("403 Forbidden", "subagent does not belong to this session");
    }
    let Ok(slot) = orchestrator.try_lock() else {
        return Response::error(
            "409 Conflict",
            "lead agent turn is active; interrupt or wait to steer child",
        );
    };
    let Some(orch) = slot.as_ref() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    let res = if tree.meta().completed_at_ms.is_none() {
        let steered = orch.agent().steer_subagent(id, &instruction).await;
        if steered.is_error {
            orch.agent().continue_subagent(id, &instruction).await
        } else {
            steered
        }
    } else {
        orch.agent().continue_subagent(id, &instruction).await
    };
    if res.is_error {
        return Response::error("400 Bad Request", res.content);
    }
    Response::json("200 OK", json!({ "ok": true, "message": res.content }))
}

async fn subagent_cancel(state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    let (orchestrator, store, parent_id) = {
        let guard = state.lock().await;
        (
            Arc::clone(&guard.orchestrator),
            guard.store.clone(),
            guard.cached_snapshot().session_id,
        )
    };
    let Ok(tree) = store.open_readonly(id) else {
        return Response::error("404 Not Found", format!("unknown subagent `{id}`"));
    };
    if tree.meta().parent.as_deref() != Some(parent_id.as_str()) {
        return Response::error("403 Forbidden", "subagent does not belong to this session");
    }
    let Ok(slot) = orchestrator.try_lock() else {
        return Response::error("409 Conflict", "lead agent turn is active");
    };
    let Some(orch) = slot.as_ref() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    let res = orch.agent().cancel_subagent(id).await;
    if res.is_error {
        return Response::error("400 Bad Request", res.content);
    }
    Response::json("200 OK", json!({ "ok": true, "message": res.content }))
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
            .call(
                "task.add",
                json!({ "id": id, "title": title, "deps": deps }),
            )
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
    let since = request.query_u64("since").unwrap_or(0);
    let (daemon_attached, socket_path, session_id) = {
        let guard = state.lock().await;
        if let Some(mon) = guard.swarm_monitor.lock().ok().and_then(|g| g.clone()) {
            let snap = mon.snapshot();
            if let Some(worker) = snap.workers.into_iter().find(|w| w.id == id) {
                // `since` is a seq cursor; the snapshot's retained lines are
                // the consecutive seqs ending at `log_cursor`.
                let retained = worker.log.len() as u64;
                let first_seq = worker.log_cursor + 1 - retained.min(worker.log_cursor + 1);
                let skip = (since + 1).saturating_sub(first_seq) as usize;
                let slice: Vec<String> = worker.log.into_iter().skip(skip).collect();
                return Response::json(
                    "200 OK",
                    json!({
                        "lines": slice,
                        "next": worker.log_cursor,
                        "model": worker.model,
                        "paused": worker.paused,
                    }),
                );
            }
        }
        let sid = guard
            .orchestrator
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|o| o.agent().session_id().to_string()))
            .unwrap_or_else(|| guard.cached_snapshot().session_id);
        (guard.daemon_attached, guard.socket_path.clone(), sid)
    };
    if daemon_attached && !session_id.is_empty() && socket_path.exists() {
        let client = DaemonClient::new(&socket_path);
        if let Ok(raw) = client.session_swarm(&session_id).await
            && let Some(worker) = raw
                .get("workers")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|w| w.get("id").and_then(Value::as_str) == Some(id))
                })
        {
            let lines: Vec<String> = worker
                .get("log")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let log_cursor = worker
                .get("log_cursor")
                .and_then(Value::as_u64)
                .unwrap_or(lines.len() as u64);
            let retained = lines.len() as u64;
            let first_seq = log_cursor + 1 - retained.min(log_cursor + 1);
            let skip = (since + 1).saturating_sub(first_seq) as usize;
            let slice: Vec<String> = lines.into_iter().skip(skip).collect();
            return Response::json(
                "200 OK",
                json!({
                    "lines": slice,
                    "next": log_cursor,
                    "model": worker.get("model").and_then(Value::as_str).unwrap_or(""),
                    "paused": worker.get("paused").and_then(Value::as_bool).unwrap_or(false),
                }),
            );
        }
    }
    let client = daemon(state).await;
    daemon_response(client.worker_log(id, since).await)
}

async fn worker_diff(state: &Arc<Mutex<WebState>>, id: &str) -> Response {
    let (daemon_attached, socket_path, session_id) = {
        let guard = state.lock().await;
        if let Some(mon) = guard.swarm_monitor.lock().ok().and_then(|g| g.clone()) {
            let snap = mon.snapshot();
            if let Some(worker) = snap.workers.into_iter().find(|w| w.id == id) {
                return Response::json("200 OK", json!({ "diff": worker.diff }));
            }
        }
        let sid = guard
            .orchestrator
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|o| o.agent().session_id().to_string()))
            .unwrap_or_else(|| guard.cached_snapshot().session_id);
        (guard.daemon_attached, guard.socket_path.clone(), sid)
    };
    if daemon_attached && !session_id.is_empty() && socket_path.exists() {
        let client = DaemonClient::new(&socket_path);
        if let Ok(raw) = client.session_swarm(&session_id).await
            && let Some(worker) = raw
                .get("workers")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|w| w.get("id").and_then(Value::as_str) == Some(id))
                })
        {
            return Response::json(
                "200 OK",
                json!({ "diff": worker.get("diff").and_then(Value::as_str).unwrap_or("") }),
            );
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

    let (local_mon, daemon_attached, socket_path, session_id) = {
        let guard = state.lock().await;
        let mon = guard.swarm_monitor.lock().ok().and_then(|g| g.clone());
        let sid = guard
            .orchestrator
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|o| o.agent().session_id().to_string()))
            .unwrap_or_else(|| guard.cached_snapshot().session_id);
        (mon, guard.daemon_attached, guard.socket_path.clone(), sid)
    };
    if let Some(mon) = local_mon
        && mon.contains_worker(id)
    {
        let result = match action {
            "steer" => {
                json!({ "delivered": mon.steer(id, extra["instruction"].as_str().unwrap_or_default()) })
            }
            "pause" => json!({ "paused": mon.pause(id) }),
            "resume" => json!({ "resumed": mon.resume(id) }),
            "model" | "set_model" => {
                json!({ "updated": mon.set_model(id, extra["model"].as_str().unwrap_or_default()) })
            }
            "kill" => json!({ "killed": mon.kill(id) }),
            "verify" => match mon
                .verify(id, extra["target"].as_str().unwrap_or("main"))
                .await
            {
                Ok(passed) => json!({ "passed": passed }),
                Err(err) => return Response::error("500 Internal Server Error", err.to_string()),
            },
            _ => return Response::error("400 Bad Request", "unsupported session action"),
        };
        return Response::json("200 OK", json!({ "ok": true, "result": result }));
    }
    if daemon_attached && !session_id.is_empty() && socket_path.exists() {
        let client = DaemonClient::new(&socket_path);
        match client
            .session_swarm_action(&session_id, id, action, Value::Object(extra.clone()))
            .await
        {
            Ok(result) => return Response::json("200 OK", json!({ "ok": true, "result": result })),
            Err(err) if !err.message().contains("unknown worker") => {
                return daemon_response(Err(err));
            }
            Err(_) => {}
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

    let (guardrails, compaction, folds, cache) = match orch {
        Some(orch) => (
            json!({
                "max_steps": orch.guardrails().max_steps,
                "max_consecutive_failures": orch.guardrails().max_consecutive_failures,
                "read_only_tools": orch.guardrails().read_only_tools,
            }),
            orch.agent().compaction().status(&orch.agent().history()),
            orch.agent().compaction().folds().to_vec(),
            orch.agent().cache_diagnostics().clone(),
        ),
        None => (
            json!({
                "max_steps": Guardrails::default().max_steps,
                "max_consecutive_failures": Guardrails::default().max_consecutive_failures,
                "read_only_tools": Guardrails::default().read_only_tools,
            }),
            CompactionIndex::new().status(&[]),
            Vec::new(),
            myriad_core::agent::CacheDiagnostics::default(),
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
            "compaction": compaction,
            "folds": folds,
            "cache": cache,
            "playbook": {
                "active": guard.playbook.active(),
                "versions": guard.playbook.entries().len(),
                "entries": guard.playbook.entries(),
            },
        }),
    )
}

async fn compaction_pin(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let (Some(index), Some(enabled)) = (payload["index"].as_u64(), payload["enabled"].as_bool())
    else {
        return Response::error("400 Bad Request", "index and enabled required");
    };
    let guard = state.lock().await;
    let Ok(mut slot) = guard.orchestrator.try_lock() else {
        return Response::error("409 Conflict", "a turn is in progress");
    };
    let Some(orch) = slot.as_mut() else {
        return Response::error("503 Service Unavailable", "no provider configured");
    };
    let agent = orch.agent_mut();
    let history = agent.history();
    let previous = agent.compaction().clone();
    if let Err(e) = agent
        .compaction_mut()
        .pin(history.len(), index as usize, enabled)
    {
        return Response::error("400 Bad Request", e.to_string());
    }
    if let Err(e) = agent.persist_compaction() {
        *agent.compaction_mut() = previous;
        return Response::error("500 Internal Server Error", e.to_string());
    }
    Response::json(
        "200 OK",
        json!({"compaction":agent.compaction().status(&history)}),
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
    let history = orch.agent().history();
    let Some((raw_start, raw_end)) =
        orch.agent()
            .compaction()
            .projected_range_to_raw(history.len(), start, end)
    else {
        return Response::error(
            "400 Bad Request",
            format!(
                "fold range {start}..={end} is outside the {} visible messages",
                orch.agent().compaction().project(&history).len()
            ),
        );
    };
    match orch
        .agent_mut()
        .compaction_mut()
        .fold(&history, raw_start, raw_end, summary)
    {
        Ok(fold_id) => {
            if let Err(error) = orch.agent_mut().persist_compaction() {
                return Response::error("500 Internal Server Error", error.to_string());
            }
            Response::json(
                "200 OK",
                json!({
                    "fold_id": fold_id,
                    "compaction": orch.agent().compaction().status(&history),
                    "folds": orch.agent().compaction().folds(),
                }),
            )
        }
        Err(error) => Response::error("400 Bad Request", error.to_string()),
    }
}

async fn compaction_unfold(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let fold_id = string_field(&payload, "fold_id");
    if fold_id.is_empty() {
        return Response::error("400 Bad Request", "fold_id is required");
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
    let history = orch.agent().history();
    match orch.agent_mut().compaction_mut().unfold(&fold_id) {
        Ok(()) => {
            if let Err(error) = orch.agent_mut().persist_compaction() {
                return Response::error("500 Internal Server Error", error.to_string());
            }
            Response::json(
                "200 OK",
                json!({
                    "compaction": orch.agent().compaction().status(&history),
                    "folds": orch.agent().compaction().folds(),
                }),
            )
        }
        Err(error) => Response::error("400 Bad Request", error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// projects & directory picker
// ---------------------------------------------------------------------------

async fn projects_list(state: &Arc<Mutex<WebState>>) -> Response {
    let guard = state.lock().await;
    let (_standalone, projects) = build_workspace_groups(&guard);
    let (active_workspace, active_project_id, active_project_name) = active_project_info(&guard);
    Response::json(
        "200 OK",
        json!({
            "projects": projects,
            "active_workspace": active_workspace,
            "active_project_id": active_project_id,
            "active_project_name": active_project_name,
        }),
    )
}

async fn projects_add(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let raw_path = string_field(&payload, "path");
    if raw_path.is_empty() {
        return Response::error("400 Bad Request", "path is required");
    }
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let guard = state.lock().await;
    let project = match guard.projects.add(Path::new(&raw_path), name) {
        Ok(entry) => entry,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "project": project,
            "projects": projects,
            "standalone_sessions": standalone_sessions,
        }),
    )
}

async fn projects_rename(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let id = string_field(&payload, "id");
    let name = string_field(&payload, "name");
    if id.is_empty() || name.is_empty() {
        return Response::error("400 Bad Request", "id and name are required");
    }
    let guard = state.lock().await;
    let project = match guard.projects.rename(&id, &name) {
        Ok(entry) => entry,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "project": project,
            "projects": projects,
            "standalone_sessions": standalone_sessions,
        }),
    )
}

async fn projects_delete(request: &Request, state: &Arc<Mutex<WebState>>) -> Response {
    let payload = request.json();
    let id = string_field(&payload, "id");
    if id.is_empty() {
        return Response::error("400 Bad Request", "id is required");
    }
    let guard = state.lock().await;
    let removed = match guard.projects.remove(&id) {
        Ok(removed) => removed,
        Err(error) => return Response::error("400 Bad Request", error.to_string()),
    };
    let (standalone_sessions, projects) = build_workspace_groups(&guard);
    Response::json(
        "200 OK",
        json!({
            "ok": true,
            "removed": removed,
            "projects": projects,
            "standalone_sessions": standalone_sessions,
        }),
    )
}

async fn fs_dirs(request: &Request) -> Response {
    let raw = request.query_str("path").unwrap_or("").trim();
    let q = request.query_str("q").unwrap_or("").trim().to_lowercase();
    let home = std::env::var_os("HOME").map(|h| PathBuf::from(h).display().to_string());
    let base = if raw.is_empty() {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    } else if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| (raw == "~").then_some(""))
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|h| h.join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    let canonical = base.canonicalize().unwrap_or(base);
    if !canonical.is_dir() {
        return Response::error(
            "400 Bad Request",
            format!("not a directory: {}", canonical.display()),
        );
    }
    let parent = canonical.parent().map(|p| p.display().to_string());
    let mut entries = Vec::new();
    if let Ok(read) = std::fs::read_dir(&canonical) {
        for entry in read.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let name_lower = name.to_lowercase();
            let rank = if q.is_empty() {
                0u8
            } else if name_lower == q {
                0
            } else if name_lower.starts_with(&q) {
                1
            } else if name_lower.contains(&q) {
                2
            } else {
                continue;
            };
            entries.push((
                rank,
                name.starts_with('.'),
                name_lower,
                name.to_string(),
                path.display().to_string(),
            ));
        }
    }
    entries.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let total = entries.len();
    let dirs: Vec<Value> = entries
        .into_iter()
        .take(200)
        .map(|(_, _, _, name, path)| json!({ "name": name, "path": path }))
        .collect();
    let truncated = total > dirs.len();
    Response::json(
        "200 OK",
        json!({
            "path": canonical.display().to_string(),
            "parent": parent,
            "home": home,
            "total": total,
            "truncated": truncated,
            "entries": dirs,
        }),
    )
}
