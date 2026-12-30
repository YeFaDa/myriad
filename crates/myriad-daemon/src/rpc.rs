//! JSON-RPC 2.0 dispatch for the daemon.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use myriad_core::agent::{Agent, AgentOptions};
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::orchestrator::{Guardrails, Mode, ModelSpec, Orchestrator};
use myriad_core::prompt::{SystemPrompt, discover_project_rules, load_profile_from};
use myriad_core::session::SessionStore;
use myriad_core::stream::session_to_transcript;
use myriad_core::subagent::{BackgroundSubagentNotification, SubagentModelResolver, SubagentTool};
use myriad_swarm::{
    AgentWorker, SwarmRuntime, SwarmTool, TaskStatus, Verifier, WorkerModelResolver,
};
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::{Message, Provider, validate_reasoning_effort};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sessions::{
    SessionManager, apply_catalog_limits_for_active_slot, resolve_slot, validated_spec,
};

/// Map session-manager anyhow errors: workspace mismatches and invalid
/// model specs are invalid-request (-32602), everything else generic.
fn session_rpc_error(error: anyhow::Error) -> RpcError {
    let message = error.to_string();
    let code = if message.contains("workspace mismatch")
        || message.contains("different workspace")
        || message.contains("invalid model spec")
    {
        -32602
    } else if message.contains("not found") {
        -32004
    } else {
        -32000
    };
    RpcError { code, message }
}
use crate::store::Store;

#[derive(Debug, Deserialize)]
struct Request {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct Response {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

/// Shared daemon state: unified agent/session runtime + swarm runtime + durable store.
pub struct DaemonState {
    workspace: PathBuf,
    store: Mutex<Store>,
    store_sessions: SessionStore,
    sessions: SessionManager,
    shutdown: Arc<tokio::sync::Notify>,
    active_session: Mutex<Option<String>>,
    started_at: std::time::Instant,
    runtime: SwarmRuntime,
}

impl DaemonState {
    pub fn new(store: Store, repo: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let workspace = repo.into();
        let cfg = Config::load_default().unwrap_or_default();
        let verifier =
            Verifier::from_config(&workspace, &cfg.verify.checks, cfg.verify.timeout_secs);
        let runtime = SwarmRuntime::new(&workspace, verifier)?;
        {
            // Restore persisted tasks into the live graph.
            let persisted = store.load_graph()?;
            let mut graph = runtime.graph();
            for task in persisted.tasks() {
                graph.add(task.id.clone(), task.title.clone(), task.deps.clone());
                let suspended = task.worktree.is_some()
                    && matches!(task.status, TaskStatus::Running | TaskStatus::Verifying);
                graph.restore_status(
                    &task.id,
                    if suspended {
                        TaskStatus::Waiting
                    } else {
                        task.status
                    },
                );
                if let (Some(worker), Some(worktree)) = (&task.worker, &task.worktree) {
                    graph.assign(&task.id, worker.clone(), worktree.clone());
                }
            }
        }
        let store_sessions = SessionStore::global();
        Ok(Self {
            workspace,
            store: Mutex::new(store),
            sessions: SessionManager::new(store_sessions.clone()),
            store_sessions,
            shutdown: Arc::new(tokio::sync::Notify::new()),
            active_session: Mutex::new(None),
            started_at: std::time::Instant::now(),
            runtime,
        })
    }

    pub fn shutdown_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.shutdown)
    }

    pub fn session_manager(&self) -> &SessionManager {
        &self.sessions
    }

    fn resolve_workspace_and_store(&self, params: &Value) -> (PathBuf, SessionStore) {
        if let Some(ws) = params
            .get("workspace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            (PathBuf::from(ws), self.store_sessions.clone())
        } else {
            (self.workspace.clone(), self.store_sessions.clone())
        }
    }

    /// Async entry point supporting `agent.turn` and live `session.*` methods alongside synchronous RPCs.
    pub async fn handle_line_async(&self, line: &str) -> Option<String> {
        let Ok(request) = serde_json::from_str::<Request>(line) else {
            return self.handle_line(line);
        };
        let id = request.id.clone().unwrap_or(Value::Null);
        let params = request.params.unwrap_or(Value::Null);
        if matches!(
            request.method.as_str(),
            "session.events" | "session.turn.cancel" | "session.swarm" | "session.swarm.action"
        ) && let Some(workspace) = params.get("workspace").and_then(Value::as_str)
            && let Ok(sid) = field(&params, "session_id")
            && let Some(live) = self.sessions.get(&sid).await
            && !crate::sessions::paths_same(&live.workspace, std::path::Path::new(workspace.trim()))
        {
            return self.wrap_async_err(
                request.id,
                RpcError {
                    code: -32602,
                    message: "workspace mismatch".into(),
                },
            );
        }
        // Serialize all writers to the same JSONL, including notifications
        // (requests without a response id) and the non-resident config path.
        let _guard = if matches!(
            request.method.as_str(),
            "session.delete"
                | "session.rename"
                | "session.config"
                | "session.orch"
                | "session.subagent.continue"
        ) {
            let sid = match field(&params, "session_id") {
                Ok(s) => s,
                Err(e) => return self.wrap_async_err(request.id, e),
            };
            let Some(guard) = self.sessions.try_turn_guard(&sid).await else {
                return self.wrap_async_err(
                    request.id,
                    RpcError {
                        code: -32000,
                        message: format!("session `{sid}` turn already in progress"),
                    },
                );
            };
            Some(guard)
        } else {
            None
        };
        let result = match request.method.as_str() {
            "agent.turn" => self.run_agent_turn(params).await,
            "session.subagent.continue" => self.continue_subagent(&params).await,
            "session.turn.start" => {
                let message = match field(&params, "message") {
                    Ok(m) => m,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let (ws, store) = self.resolve_workspace_and_store(&params);
                let sid = match params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(id) => id.to_string(),
                    None => match store.new_session_in(Some(&ws)) {
                        Ok(mut tree) => match tree.flush_meta() {
                            Ok(()) => tree.id().to_string(),
                            Err(e) => {
                                return self.wrap_async_err(
                                    request.id,
                                    RpcError {
                                        code: -32000,
                                        message: e.to_string(),
                                    },
                                );
                            }
                        },
                        Err(e) => {
                            return self.wrap_async_err(
                                request.id,
                                RpcError {
                                    code: -32000,
                                    message: e.to_string(),
                                },
                            );
                        }
                    },
                };
                self.sessions
                    .start_turn(&ws, &sid, message)
                    .await
                    .map(|since| {
                        *self.active_session.lock().unwrap() = Some(sid.clone());
                        json!({
                            "session_id": sid,
                            "since": since,
                            "started": true,
                        })
                    })
                    .map_err(session_rpc_error)
            }
            "session.turn.cancel" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                Ok(json!({ "cancelled": self.sessions.cancel_turn(&sid).await }))
            }
            "session.events" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let since = params.get("since").and_then(Value::as_u64).unwrap_or(0) as usize;
                match self.sessions.poll_events(&sid, since).await {
                    Some(val) => Ok(val),
                    None => Ok(json!({
                        "session_id": sid,
                        "events": [],
                        "next": since,
                        "busy": false,
                    })),
                }
            }
            "session.orch" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let (ws, _) = self.resolve_workspace_and_store(&params);
                self.sessions
                    .configure_orch(&ws, &sid, &params)
                    .await
                    .map_err(session_rpc_error)
            }
            "session.swarm" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                match self.sessions.swarm_snapshot(&sid).await {
                    Some(snap) => Ok(json!({
                        "workers": snap.workers.into_iter().map(|w| json!({
                            "id": w.id,
                            "title": w.title,
                            "model": w.model,
                            "status": w.status.as_str(),
                            "worktree": w.worktree,
                            "paused": w.paused,
                            "log": w.log,
                            "log_cursor": w.log_cursor,
                            "diff": w.diff,
                        })).collect::<Vec<_>>(),
                        "board": snap.board,
                    })),
                    None => Ok(json!({ "workers": [], "board": [] })),
                }
            }
            "session.swarm.action" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let task_id = match field(&params, "task_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let action = match field(&params, "action") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                self.sessions
                    .swarm_action(&sid, &task_id, &action, &params)
                    .await
                    .map_err(session_rpc_error)
            }
            "session.config" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let (ws, _) = self.resolve_workspace_and_store(&params);
                match self
                    .sessions
                    .apply_config_if_loaded(&ws, &sid, &params)
                    .await
                {
                    Ok(Some(summary)) => {
                        let summary_ws = summary
                            .workspace
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| self.workspace.display().to_string());
                        let _ = self
                            .store
                            .lock()
                            .unwrap()
                            .upsert_session(&summary_ws, &summary);
                        Ok(json!({ "summary": summary }))
                    }
                    Ok(None) => return self.handle_line(line),
                    Err(e) => Err(session_rpc_error(e)),
                }
            }
            "session.delete" => {
                let sid = match field(&params, "session_id") {
                    Ok(s) => s,
                    Err(e) => return self.wrap_async_err(request.id, e),
                };
                let result = self.dispatch("session.delete", params);
                if result.is_ok() {
                    self.sessions.evict(&sid).await;
                }
                result
            }
            _ => return self.handle_line(line),
        };
        request.id.as_ref()?;
        let response = match result {
            Ok(result) => Response {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            },
            Err(error) => Response {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(error),
            },
        };
        Some(serde_json::to_string(&response).unwrap())
    }

    fn wrap_async_err(&self, id: Option<Value>, error: RpcError) -> Option<String> {
        id.map(|id| {
            serde_json::to_string(&Response {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(error),
            })
            .unwrap()
        })
    }

    async fn continue_subagent(&self, params: &Value) -> Result<Value, RpcError> {
        let sid = field(params, "session_id")?;
        let child = field(params, "subagent_id")?;
        let task = field(params, "task")?;
        if child.trim().is_empty() || task.trim().is_empty() {
            return Err(RpcError {
                code: -32602,
                message: "subagent_id and task must not be blank".into(),
            });
        }
        let (workspace, _) = self.resolve_workspace_and_store(params);
        self.sessions
            .continue_subagent(&workspace, &sid, child.trim(), task.trim())
            .await
            .map_err(session_rpc_error)?;
        Ok(json!({ "ok": true }))
    }

    async fn run_agent_turn(&self, params: Value) -> Result<Value, RpcError> {
        let message = field(&params, "message")?;
        let (workspace, sessions) = self.resolve_workspace_and_store(&params);
        let requested_session = params
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let selected_id = requested_session.or_else(|| {
            self.active_session
                .lock()
                .unwrap()
                .clone()
                .filter(|id| sessions.open_for_workspace(id, Some(&workspace)).is_ok())
        });
        let session_id = selected_id.or_else(|| {
            sessions
                .new_session_in(Some(&workspace))
                .ok()
                .and_then(|mut tree| {
                    tree.flush_meta().ok()?;
                    Some(tree.id().to_string())
                })
        });
        let Some(session_id) = session_id else {
            return Err(RpcError {
                code: -32000,
                message: "cannot create session".into(),
            });
        };
        // One-shot turns must not run concurrently with a live turn (or a
        // second one-shot turn) on the same session file.
        let Some(_turn_guard) = self.sessions.try_turn_guard(&session_id).await else {
            return Err(RpcError {
                code: -32000,
                message: format!("session `{session_id}` turn already in progress"),
            });
        };
        let tree = sessions
            .open_for_workspace(&session_id, Some(&workspace))
            .map_err(session_rpc_error)?;
        self.sessions.evict(&session_id).await;
        *self.active_session.lock().unwrap() = Some(session_id.clone());

        let config = Config::load_default().map_err(|e| RpcError {
            code: -32000,
            message: e.to_string(),
        })?;
        let (pname, pcfg) = config.selected_provider_or_preset().map_err(|e| RpcError {
            code: -32000,
            message: e.to_string(),
        })?;
        let resilience = config.limits.resilience();
        let model = config
            .agent
            .model
            .clone()
            .unwrap_or_else(|| pcfg.model.clone());
        let (backend, _, _) = pcfg
            .build_for_model(&model, &pcfg.cached_models(), resilience.clone())
            .map_err(|e| RpcError {
                code: -32000,
                message: e.to_string(),
            })?;
        let provider: Arc<dyn Provider> = Arc::from(backend);
        let profile_dirs = vec![workspace.join("profiles")];
        let tools = ToolRegistry::core();
        let mut system = SystemPrompt::new();
        if let Some(rules) = discover_project_rules(&workspace) {
            system = system.project_rules(rules);
        }
        system = system.dynamic(format!("Workspace: {}", workspace.display()));
        let mut options = AgentOptions::new(&model);
        options.memory = config.memory;
        options.memory.extraction = false;
        options.max_tool_rounds = config.agent.max_tool_rounds.filter(|&r| r > 0);
        options.cache_ttl = config.agent.normalized_cache_ttl();
        options.system = system.render();
        let mut context = ToolContext::new(&workspace);
        context.watchdog = config.reasoning.watchdog;
        let agent = Agent::new(
            Arc::clone(&provider),
            tools,
            context,
            options,
        )
        .with_session(tree);
        let meta = agent.session().meta().clone();
        let mut orch = Orchestrator::new(agent, Guardrails::default())
            .with_enabled(meta.orch_enabled)
            .with_adaptive(config.routing.adaptive_enabled())
            .with_budget_spec(config.budget.to_spec())
            .with_provider_name(pname);
        if !meta.orch_enabled && meta.mode.as_deref() == Some("plan") {
            orch.set_mode(Mode::Plan);
        }
        if let Some(spec) = meta.planner.as_ref()
            && let Ok(slot) = resolve_slot(&config, &pcfg, &resilience, spec)
        {
            orch.set_planner(slot);
        }
        if let Some(spec) = meta.executor.as_ref()
            && let Ok(slot) = resolve_slot(&config, &pcfg, &resilience, spec)
        {
            orch.set_executor(slot);
        }
        if let Some(spec) = meta.model.as_ref()
            && let Ok(slot) = resolve_slot(&config, &pcfg, &resilience, spec)
        {
            orch.set_single_slot(slot);
        }
        apply_catalog_limits_for_active_slot(&mut orch, &config, &pcfg);

        let r_cfg = config.clone();
        let r_pcfg = pcfg.clone();
        let r_res = resilience.clone();
        let subagent_resolver: SubagentModelResolver =
            Arc::new(move |spec: &ModelSpec| resolve_slot(&r_cfg, &r_pcfg, &r_res, spec));
        let subagent_active = orch.active_slot();
        let subagent_plan_flag = orch.plan_mode_flag();
        let notification_store = sessions.clone();
        let notification_parent = session_id.clone();
        let background_notifier = Arc::new(move |notification: BackgroundSubagentNotification| {
            if notification.parent_session != notification_parent {
                return;
            }
            if let Ok(mut tree) = notification_store.open(&notification.parent_session) {
                let _ = tree.append(Message::user(notification.parent_prompt()));
            }
        });
        orch.agent_mut().tools_mut().insert_or_replace(Box::new(
            SubagentTool::new(Arc::clone(&provider), &model, profile_dirs.clone())
                .with_sessions(sessions.clone())
                .with_active_slot(subagent_active)
                .with_model_resolver(subagent_resolver)
                .with_plan_mode(subagent_plan_flag)
                .with_background_notifier(background_notifier),
        ));

        let swarm_verifier =
            Verifier::from_config(&workspace, &config.verify.checks, config.verify.timeout_secs);
        if let Ok(swarm_tool) = SwarmTool::new_with_verifier(
            &workspace,
            provider,
            &model,
            profile_dirs,
            orch.plan_mode_flag(),
            swarm_verifier,
        ) {
            // Identical to the live-session path in sessions.rs.
            let r_cfg = config.clone();
            let r_pcfg = pcfg.clone();
            let r_res = resilience.clone();
            let resolver: WorkerModelResolver =
                Arc::new(move |spec: &ModelSpec| resolve_slot(&r_cfg, &r_pcfg, &r_res, spec));
            let active_slot = orch.active_slot();
            orch.agent_mut().tools_mut().insert_or_replace(Box::new(
                swarm_tool
                    .with_model_resolver(resolver)
                    .with_active_slot(active_slot),
            ));
        }

        let outcome = orch
            .run_goal(&message, |_| {})
            .await
            .map_err(|e| RpcError {
                code: -32000,
                message: e.to_string(),
            })?;
        let _ = orch.sync_session_meta(meta.agent.as_deref(), None);
        let summary = orch.agent().session().summary();
        let _ = self
            .store
            .lock()
            .unwrap()
            .upsert_session(&workspace.display().to_string(), &summary);
        Ok(json!({
            "session_id": session_id,
            "reply": outcome.text,
            "mode": orch.mode().to_string(),
            "model": orch.agent().model(),
            "usage": {
                "input_tokens": outcome.usage.input_tokens,
                "output_tokens": outcome.usage.output_tokens,
            }
        }))
    }

    #[allow(dead_code)]
    pub fn runtime(&self) -> &SwarmRuntime {
        &self.runtime
    }

    /// Handle one newline-delimited JSON-RPC line. Notifications (`id: null`)
    /// produce no response.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(error) => {
                let response = Response {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(RpcError {
                        code: -32700,
                        message: error.to_string(),
                    }),
                };
                return Some(serde_json::to_string(&response).unwrap());
            }
        };
        let id = request.id.clone().unwrap_or(Value::Null);
        let result = self.dispatch(&request.method, request.params.unwrap_or(Value::Null));
        request.id.as_ref()?;
        let response = match result {
            Ok(result) => Response {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            },
            Err(error) => Response {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(error),
            },
        };
        Some(serde_json::to_string(&response).unwrap())
    }

    fn dispatch(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "daemon.shutdown" => {
                self.shutdown.notify_waiters();
                Ok(json!({ "ok": true, "stopping": true }))
            }
            "daemon.health" | "daemon.status" => {
                let graph = self.runtime.graph();
                let sessions = self.store_sessions.list().map(|l| l.len()).unwrap_or(0);
                let active_session_id = self.active_session.lock().unwrap().clone();
                let db_sessions = self.store.lock().unwrap().session_count().unwrap_or(0);
                Ok(json!({
                    "ok": true,
                    "mode": "agent-daemon",
                    "version": env!("CARGO_PKG_VERSION"),
                    "workspace": self.workspace.display().to_string(),
                    "pid": std::process::id(),
                    "uptime_ms": self.started_at.elapsed().as_millis() as u64,
                    "active_session_id": active_session_id,
                    "sessions": sessions.max(db_sessions),
                    "swarm_tasks": graph.len(),
                }))
            }
            "session.list" => {
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let list = store
                    .list_for_workspace(Some(&ws_path))
                    .map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })?;
                let ws = ws_path.display().to_string();
                {
                    let store = self.store.lock().unwrap();
                    for summary in &list {
                        // Each summary's own workspace wins; the request
                        // workspace is only a fallback when it has none.
                        let summary_ws = summary
                            .workspace
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(&ws);
                        let _ = store.upsert_session(summary_ws, summary);
                    }
                }
                let active_session_id = self
                    .active_session
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|id| list.iter().any(|summary| summary.id == *id));
                Ok(json!({
                    "workspace": ws,
                    "active_session_id": active_session_id,
                    "sessions": list,
                }))
            }
            "session.create" => {
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let mut tree = store.new_session_in(Some(&ws_path)).map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                if let Some(title) = params.get("title").and_then(Value::as_str)
                    && !title.trim().is_empty()
                {
                    let _ = tree.update_meta(|m| m.title = title.trim().to_string());
                }
                // The tree is discarded after this handler: flush the lazy
                // meta to disk or the just-created session does not exist
                // for get/list (only the summary row would survive).
                tree.flush_meta().map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                let summary = tree.summary();
                *self.active_session.lock().unwrap() = Some(summary.id.clone());
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .upsert_session(&ws_path.display().to_string(), &summary);
                Ok(json!({
                    "session_id": summary.id,
                    "summary": summary,
                }))
            }
            "session.get" => {
                let id = field(&params, "session_id")?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let tree = store
                    .open_for_workspace(&id, Some(&ws_path))
                    .map_err(|error| {
                        let message = error.to_string();
                        RpcError {
                            code: if message.contains("not found") {
                                -32004
                            } else {
                                -32000
                            },
                            message,
                        }
                    })?;
                Ok(json!({
                    "summary": tree.summary(),
                    "transcript": session_to_transcript(&tree),
                }))
            }
            "session.resume" => {
                let id = field(&params, "session_id")?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let tree = store
                    .open_for_workspace(&id, Some(&ws_path))
                    .map_err(|e| RpcError {
                        code: -32004,
                        message: e.to_string(),
                    })?;
                let summary = tree.summary();
                *self.active_session.lock().unwrap() = Some(id);
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .upsert_session(&ws_path.display().to_string(), &summary);
                Ok(json!({
                    "summary": summary,
                    "transcript": session_to_transcript(&tree),
                }))
            }
            "session.rename" => {
                let id = field(&params, "session_id")?;
                let title = field(&params, "title")?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let mut tree = store
                    .open_for_workspace(&id, Some(&ws_path))
                    .map_err(session_rpc_error)?;
                tree.update_meta(|meta| meta.title = title.trim().to_owned())
                    .map_err(session_rpc_error)?;
                let summary = tree.summary();
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .upsert_session(&ws_path.display().to_string(), &summary);
                Ok(json!({ "summary": summary }))
            }
            "session.delete" => {
                let id = field(&params, "session_id")?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                store
                    .open_for_workspace(&id, Some(&ws_path))
                    .map_err(session_rpc_error)?;
                let deleted = store.delete(&id).map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                let _ = self.store.lock().unwrap().delete_session(&id);
                let mut active = self.active_session.lock().unwrap();
                if active.as_deref() == Some(id.as_str()) {
                    *active = None;
                }
                Ok(json!({ "deleted": deleted }))
            }
            "session.config" => {
                let id = field(&params, "session_id")?;
                // Validate model specs first: present-but-unparseable (or a
                // blank model) is -32602, never a silent skip / success.
                let planner = validated_spec(&params, "planner").map_err(|e| RpcError {
                    code: -32602,
                    message: e.to_string(),
                })?;
                let executor = validated_spec(&params, "executor").map_err(|e| RpcError {
                    code: -32602,
                    message: e.to_string(),
                })?;
                let model = validated_spec(&params, "model").map_err(|e| RpcError {
                    code: -32602,
                    message: e.to_string(),
                })?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let mut tree = store
                    .open_for_workspace(&id, Some(&ws_path))
                    .map_err(session_rpc_error)?;
                // Validate the non-spec fields before mutating meta, with
                // the same rules as the live path: an unknown mode used to
                // persist as "execute", and unknown agents were stored
                // unchecked. `enabled` is accepted as an alias of
                // `orch_enabled` like the live path.
                let mode_param = params.get("mode").and_then(Value::as_str);
                if let Some(mode) = mode_param
                    && !matches!(mode, "plan" | "execute")
                {
                    return Err(RpcError {
                        code: -32602,
                        message: format!("unknown mode `{mode}`"),
                    });
                }
                let enabled_param = params
                    .get("enabled")
                    .or_else(|| params.get("orch_enabled"))
                    .and_then(Value::as_bool);
                let agent_param = params.get("agent").and_then(Value::as_str);
                let agent_canonical = match agent_param {
                    Some(req_agent) => {
                        let ws = tree
                            .meta()
                            .workspace
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .map(std::path::PathBuf::from)
                            .unwrap_or_else(|| self.workspace.clone());
                        let def = myriad_core::prompt::discover_primary_agents(&ws)
                            .into_iter()
                            .find(|a| a.name.eq_ignore_ascii_case(req_agent))
                            .ok_or_else(|| RpcError {
                                code: -32602,
                                message: format!("unknown agent `{req_agent}`"),
                            })?;
                        Some(def.name)
                    }
                    None => None,
                };
                tree.update_meta(|meta| {
                    // meta.workspace is preserved as-is: never overwritten
                    // with the daemon/request workspace when already set
                    // (and not set from the request at all here).
                    if let Some(v) = enabled_param {
                        meta.orch_enabled = v;
                    }
                    if let Some(v) = planner.clone() {
                        meta.planner = Some(v);
                    }
                    if let Some(v) = executor.clone() {
                        meta.executor = Some(v);
                    }
                    if let Some(v) = agent_canonical.clone() {
                        meta.agent = Some(v);
                    }
                    if let Some(v) = model.clone() {
                        meta.model = Some(v);
                    }
                    if let Some(v) = mode_param {
                        meta.mode = Some(v.to_string());
                    }
                    if let Some(v) = params.get("swarm_active").and_then(Value::as_bool) {
                        meta.swarm_active = v;
                    }
                })
                .map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                let summary = tree.summary();
                let summary_ws = summary
                    .workspace
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| self.workspace.display().to_string());
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .upsert_session(&summary_ws, &summary);
                Ok(json!({ "summary": summary }))
            }
            "swarm.status" => {
                let graph = self.runtime.graph();
                Ok(json!({
                    "tasks": graph.len(),
                    "counts": graph.counts(),
                    "ready": graph.ready().iter().map(|task| task.id.clone()).collect::<Vec<_>>(),
                }))
            }
            "task.list" => {
                let graph = self.runtime.graph();
                Ok(json!(graph.tasks().collect::<Vec<_>>()))
            }
            "task.add" => {
                let id = field(&params, "id")?;
                let title = field(&params, "title")?;
                let deps: Vec<String> = params
                    .get("deps")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                    .unwrap_or_default();
                self.runtime.add_task(&id, &title, deps);
                self.persist()?;
                Ok(json!({ "id": id }))
            }
            "task.transition" => {
                let id = field(&params, "id")?;
                let status_name = field(&params, "status")?;
                let status = TaskStatus::parse(&status_name).ok_or_else(|| RpcError {
                    code: -32602,
                    message: format!("unknown status `{status_name}`"),
                })?;
                {
                    let mut graph = self.runtime.graph();
                    graph.transition(&id, status).map_err(|error| RpcError {
                        code: -32000,
                        message: error.to_string(),
                    })?;
                }
                self.persist()?;
                Ok(json!({ "id": id, "status": status.as_str() }))
            }
            "swarm.spawn" => {
                let task_id = field(&params, "task_id")?;
                let branch = params
                    .get("branch")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("worker/{task_id}"));
                let parent = params
                    .get("parent")
                    .and_then(Value::as_str)
                    .unwrap_or("lead")
                    .to_string();

                if let Some(command) = params
                    .get("command")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                {
                    self.runtime
                        .spawn_worker(&task_id, &branch, Some(&parent), move |ctx| async move {
                            let output = tokio::process::Command::new("bash")
                                .arg("-c")
                                .arg(&command)
                                .current_dir(&ctx.worktree.path)
                                .output()
                                .await?;
                            if !output.status.success() {
                                anyhow::bail!(
                                    "worker command failed: {}",
                                    String::from_utf8_lossy(&output.stderr)
                                );
                            }
                            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
                        })
                        .map_err(|error| RpcError {
                            code: -32000,
                            message: error.to_string(),
                        })?;
                } else {
                    let prompt = field(&params, "prompt")?;
                    let role = params
                        .get("role")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let effort = params
                        .get("reasoning_effort")
                        .and_then(Value::as_str)
                        .and_then(myriad_wire::normalize_reasoning_effort);
                    // `model` accepts a plain model id (`provider/model` where `:` is
                    // part of the id) or a structured object (`ModelSpec::from_json`);
                    // effort travels in `reasoning_effort` (never parsed from `:`).
                    let model_spec = validated_spec(&params, "model").map_err(|e| RpcError {
                        code: -32602,
                        message: e.to_string(),
                    })?;
                    let read_only = params
                        .get("read_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let config = Config::load_default().map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })?;
                    let (_pname, pcfg) =
                        config.selected_provider_or_preset().map_err(|e| RpcError {
                            code: -32000,
                            message: e.to_string(),
                        })?;
                    let resilience = config.limits.resilience();
                    let (provider, resolved_model, resolved_effort, levels) = match model_spec {
                        Some(spec) => {
                            let target_pcfg = match spec.provider.as_deref() {
                                Some(pname) => config
                                    .providers
                                    .get(pname)
                                    .cloned()
                                    .or_else(|| ProviderConfig::preset(pname))
                                    .ok_or_else(|| RpcError {
                                        code: -32602,
                                        message: format!("unknown provider `{pname}`"),
                                    })?,
                                None => pcfg.clone(),
                            };
                            let catalog = target_pcfg.cached_models();
                            // Top-level `reasoning_effort` wins over the
                            // object form's own effort (string form carries
                            // none). Pre-agreed clamp against the catalog.
                            let wanted = effort.or(spec.reasoning_effort.clone());
                            let validated =
                                validate_reasoning_effort(wanted.as_deref(), &catalog, &spec.model);
                            let (prov, _, _) = target_pcfg
                                .build_for_model(&spec.model, &catalog, resilience)
                                .map_err(|e| RpcError {
                                    code: -32000,
                                    message: e.to_string(),
                                })?;
                            let levels = catalog
                                .iter()
                                .find(|m| m.id == spec.model)
                                .map(|m| m.normalized_reasoning_efforts());
                            (Arc::from(prov), spec.model, validated, levels)
                        }
                        None => {
                            let prov: Arc<dyn Provider> =
                                Arc::from(pcfg.build_with(resilience).map_err(|e| RpcError {
                                    code: -32000,
                                    message: e.to_string(),
                                })?);
                            let fallback_model = config
                                .agent
                                .model
                                .clone()
                                .unwrap_or_else(|| pcfg.model.clone());
                            // Same clamp rule against the default/active
                            // model's catalog entry when resolvable.
                            let catalog = pcfg.cached_models();
                            let validated = validate_reasoning_effort(
                                effort.as_deref(),
                                &catalog,
                                &fallback_model,
                            );
                            let levels = catalog
                                .iter()
                                .find(|m| m.id == fallback_model)
                                .map(|m| m.normalized_reasoning_efforts());
                            (prov, fallback_model, validated, levels)
                        }
                    };
                    let profile_dir = Config::default_path()
                        .parent()
                        .map(|d| d.join("profiles"))
                        .unwrap_or_default();

                    self.runtime
                        .spawn_worker(&task_id, &branch, Some(&parent), move |ctx| async move {
                            let mut system = SystemPrompt::new();
                            let dirs = vec![ctx.worktree.path.join("profiles"), profile_dir];
                            if let Some(role_name) = role.as_deref()
                                && let Ok(instructions) = load_profile_from(&dirs, role_name)
                            {
                                system = system.role(role_name, instructions);
                            }
                            if let Some(rules) = discover_project_rules(&ctx.worktree.path) {
                                system = system.project_rules(rules);
                            }
                            system = system
                                .dynamic(format!("Worktree: {}", ctx.worktree.path.display()));
                            let mut options = AgentOptions::new(&resolved_model);
                            options.system = system.render();
                            options.reasoning_effort = resolved_effort;
                            let mut context = ToolContext::new(&ctx.worktree.path);
                            context.watchdog = config.reasoning.watchdog;
                            let mut agent =
                                Agent::new(provider, ToolRegistry::core(), context, options);
                            agent.set_effort_levels(levels);
                            if read_only {
                                agent.set_allowlist(Some(vec![
                                    "Read".into(),
                                    "Grep".into(),
                                    "Symbols".into(),
                                    "Glob".into(),
                                    "web_search".into(),
                                    "web_fetch".into(),
                                ]));
                            }
                            AgentWorker::new(agent).run(ctx, prompt).await
                        })
                        .map_err(|error| RpcError {
                            code: -32000,
                            message: error.to_string(),
                        })?;
                }
                self.persist()?;
                Ok(json!({ "task_id": task_id, "branch": branch }))
            }
            "swarm.message" => {
                let task_id = field(&params, "task_id")?;
                let content = field(&params, "content")?;
                Ok(json!({ "delivered": self.runtime.message(&task_id, &content) }))
            }
            "swarm.steer" => {
                let task_id = field(&params, "task_id")?;
                let instruction = field(&params, "instruction")?;
                Ok(json!({ "delivered": self.runtime.steer(&task_id, &instruction) }))
            }
            "swarm.pause" => {
                let task_id = field(&params, "task_id")?;
                Ok(json!({ "paused": self.runtime.pause(&task_id) }))
            }
            "swarm.resume" => {
                let task_id = field(&params, "task_id")?;
                Ok(json!({ "resumed": self.runtime.resume(&task_id) }))
            }
            "swarm.set_model" => {
                let task_id = field(&params, "task_id")?;
                let model = field(&params, "model")?;
                Ok(json!({ "updated": self.runtime.set_model(&task_id, &model) }))
            }
            "swarm.log" => {
                let task_id = field(&params, "task_id")?;
                let since = params.get("since").and_then(Value::as_u64).unwrap_or(0);
                match self.runtime.worker_log(&task_id, since) {
                    Some((lines, cursor, model, paused)) => Ok(
                        json!({ "lines": lines, "cursor": cursor, "model": model, "paused": paused }),
                    ),
                    None => Err(RpcError {
                        code: -32000,
                        message: format!("no worker for task `{task_id}`"),
                    }),
                }
            }
            "swarm.diff" => {
                let task_id = field(&params, "task_id")?;
                let diff = self
                    .runtime
                    .worker_diff(&task_id)
                    .map_err(|error| RpcError {
                        code: -32000,
                        message: error.to_string(),
                    })?;
                Ok(json!({ "diff": diff }))
            }
            "swarm.kill" => {
                let task_id = field(&params, "task_id")?;
                self.runtime.kill(&task_id);
                Ok(json!({ "killed": task_id }))
            }
            "swarm.recover" => {
                let id = field(&params, "task_id")?;
                self.runtime.recover_candidate(&id).map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                self.persist()?;
                Ok(json!({"recovered":id,"replayed":false}))
            }
            "swarm.verify" => {
                let task_id = field(&params, "task_id")?;
                if !self.runtime.worker_finished(&task_id) {
                    return Err(RpcError {
                        code: -32000,
                        message: format!(
                            "worker `{task_id}` is still running; wait for it to finish before verify"
                        ),
                    });
                }
                let _ = self.runtime.pause(&task_id);
                let target = params
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                let report = self
                    .runtime
                    .verify_and_merge(&task_id, target)
                    .map_err(|error| RpcError {
                        code: -32000,
                        message: error.to_string(),
                    })?;
                self.persist()?;
                Ok(json!({
                    "passed": report.passed(),
                    "diff_non_empty": report.diff_non_empty,
                    "diff_stat": report.diff_stat,
                    "checks": report.checks,
                }))
            }
            "board.delta" => {
                let since = params.get("since").and_then(Value::as_u64).unwrap_or(0);
                Ok(json!(self.runtime.board_delta(since)))
            }
            other => Err(RpcError {
                code: -32601,
                message: format!("method not found: {other}"),
            }),
        }
    }

    fn persist(&self) -> Result<(), RpcError> {
        let graph = self.runtime.graph();
        let mut store = self.store.lock().unwrap();
        store.save_graph(&graph).map_err(|error| RpcError {
            code: -32001,
            message: error.to_string(),
        })
    }
}

fn field(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(|s| if name == "session_id" { s.trim() } else { s })
        .map(str::to_string)
        .ok_or_else(|| RpcError {
            code: -32602,
            message: format!("missing `{name}`"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use myriad_core::session::SessionTree;

    fn state() -> (tempfile::TempDir, DaemonState) {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DaemonState::new(Store::in_memory().unwrap(), dir.path()).unwrap();
        // Keep tests off the real ~/.myriad store.
        state.store_sessions = SessionStore::new(dir.path().join("sessions"));
        state.sessions = SessionManager::new(state.store_sessions.clone());
        (dir, state)
    }

    fn call(state: &DaemonState, line: &str) -> Value {
        serde_json::from_str(&state.handle_line(line).expect("response")).unwrap()
    }

    #[test]
    fn task_lifecycle_over_json_rpc() {
        let (_dir, state) = state();
        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"task.add","params":{"id":"a","title":"first"}}"#,
        );
        assert_eq!(response["result"]["id"], "a");

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":2,"method":"task.transition","params":{"id":"a","status":"running"}}"#,
        );
        assert_eq!(response["result"]["status"], "running");

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":3,"method":"swarm.status"}"#,
        );
        assert_eq!(response["result"]["tasks"], 1);
        assert_eq!(response["result"]["counts"]["running"], 1);

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":4,"method":"task.transition","params":{"id":"a","status":"merged"}}"#,
        );
        assert_eq!(response["error"]["code"], -32000);

        let response = call(&state, r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#);
        assert_eq!(response["error"]["code"], -32601);
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn swarm_spawn_verify_and_board_over_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-m", "base"]);

        let state = DaemonState::new(Store::in_memory().unwrap(), &repo).unwrap();
        call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"task.add","params":{"id":"a","title":"first"}}"#,
        );
        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":2,"method":"swarm.spawn","params":{"task_id":"a","command":"sleep 0.3; echo hi > hi.txt"}}"#,
        );
        assert_eq!(response["result"]["task_id"], "a", "{response}");

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":20,"method":"swarm.set_model","params":{"task_id":"a","model":"model-2"}}"#,
        );
        assert_eq!(response["result"]["updated"], true, "{response}");
        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":21,"method":"swarm.pause","params":{"task_id":"a"}}"#,
        );
        assert_eq!(response["result"]["paused"], true, "{response}");
        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":22,"method":"swarm.log","params":{"task_id":"a"}}"#,
        );
        assert_eq!(response["result"]["model"], "model-2", "{response}");
        assert_eq!(response["result"]["paused"], true, "{response}");
        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":23,"method":"swarm.resume","params":{"task_id":"a"}}"#,
        );
        assert_eq!(response["result"]["resumed"], true, "{response}");

        let worktree_root = myriad_swarm::worktree::WorktreePool::root_for(&repo);
        let hi_in_worktrees = || -> bool {
            std::fs::read_dir(&worktree_root)
                .map(|entries| {
                    entries
                        .flatten()
                        .any(|entry| entry.path().join("hi.txt").exists())
                })
                .unwrap_or(false)
        };
        for _ in 0..100 {
            if hi_in_worktrees() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(hi_in_worktrees(), "worker did not finish");

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":3,"method":"swarm.verify","params":{"task_id":"a","target":"main"}}"#,
        );
        assert_eq!(response["result"]["passed"], true, "{response}");
        assert!(repo.join("hi.txt").exists());

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":4,"method":"board.delta","params":{}}"#,
        );
        let events = response["result"].as_array().unwrap();
        assert!(
            events.iter().any(|event| event["kind"] == "verify.merged"),
            "{response}"
        );
    }

    #[test]
    fn notifications_get_no_response() {
        let (_dir, state) = state();
        assert!(
            state
                .handle_line(r#"{"jsonrpc":"2.0","method":"swarm.status"}"#)
                .is_none()
        );
    }

    #[tokio::test]
    async fn session_writes_respect_workspace_and_shared_turn_guard() {
        let (dir, state) = state();
        let other = tempfile::tempdir().unwrap();
        let created = state
            .dispatch("session.create", json!({"title":"keep"}))
            .unwrap();
        let sid = created["session_id"].as_str().unwrap();
        let listed = state
            .dispatch("session.list", json!({"workspace": other.path()}))
            .unwrap();
        assert_eq!(listed["sessions"], json!([]));
        assert!(listed["active_session_id"].is_null());
        for method in [
            "session.rename",
            "session.config",
            "session.orch",
            "session.subagent.continue",
            "session.delete",
        ] {
            let request = |workspace: &std::path::Path| {
                json!({
                    "id": 1, "method": method,
                    "params": {"session_id": format!(" {sid} "), "workspace":workspace,
                        "title":"wrong", "mode":"plan", "subagent_id":"child", "task":"continue"}
                })
                .to_string()
            };
            let response = state
                .handle_line_async(&request(other.path()))
                .await
                .unwrap();
            let rejected: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(rejected["error"]["code"], -32602, "{method}: {response}");
            let _guard = state.sessions.try_turn_guard(sid).await.unwrap();
            let response = state.handle_line_async(&request(dir.path())).await.unwrap();
            assert!(
                response.contains("turn already in progress"),
                "{method}: {response}"
            );
        }
        let tree = state.store_sessions.open(sid).unwrap();
        assert_eq!(tree.meta().title, "keep");
        assert_eq!(tree.meta().mode, None);
        let invalid = state
            .handle_line_async(
                &json!({
                    "id":2, "method":"session.subagent.continue",
                    "params":{"session_id":sid,"subagent_id":"child","task":" "}
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(invalid.contains("must not be blank"));
    }

    #[test]
    fn daemon_health_and_session_crud_over_rpc() {
        let (_dir, state) = state();
        let health = call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"daemon.health","params":{}}"#,
        );
        assert_eq!(health["result"]["ok"], true);
        assert_eq!(health["result"]["mode"], "agent-daemon");

        let created = call(
            &state,
            r#"{"jsonrpc":"2.0","id":2,"method":"session.create","params":{"title":"Daemon Task"}}"#,
        );
        let sid = created["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(created["result"]["summary"]["title"], "Daemon Task");

        let mut tree = SessionTree::open(state.store_sessions.path_for(&sid).unwrap()).unwrap();
        tree.update_meta(|m| m.title = "Daemon Task".into())
            .unwrap();
        tree.append(myriad_wire::Message::user("hello daemon"))
            .unwrap();
        drop(tree);

        let listed = call(
            &state,
            r#"{"jsonrpc":"2.0","id":3,"method":"session.list","params":{}}"#,
        );
        assert_eq!(listed["result"]["sessions"].as_array().unwrap().len(), 1);

        let renamed = call(
            &state,
            &format!(
                r#"{{"jsonrpc":"2.0","id":4,"method":"session.rename","params":{{"session_id":"{sid}","title":"Updated Title"}}}}"#
            ),
        );
        assert_eq!(renamed["result"]["summary"]["title"], "Updated Title");

        let got = call(
            &state,
            &format!(
                r#"{{"jsonrpc":"2.0","id":5,"method":"session.get","params":{{"session_id":"{sid}"}}}}"#
            ),
        );
        assert_eq!(got["result"]["transcript"].as_array().unwrap().len(), 1);

        let deleted = call(
            &state,
            &format!(
                r#"{{"jsonrpc":"2.0","id":6,"method":"session.delete","params":{{"session_id":"{sid}"}}}}"#
            ),
        );
        assert_eq!(deleted["result"]["deleted"], true);
    }

    #[test]
    fn session_get_missing_is_not_found_without_paths() {
        let (_dir, state) = state();
        let got = call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"session.get","params":{"session_id":"nope-123"}}"#,
        );
        assert_eq!(got["error"]["code"], -32004, "{got}");
        let message = got["error"]["message"].as_str().unwrap();
        assert!(!message.contains('/'), "{message}");
    }

    #[test]
    fn session_config_rejects_invalid_model_spec() {
        let (_dir, state) = state();
        let created = call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"session.create","params":{"title":"cfg"}}"#,
        );
        let sid = created["result"]["session_id"].as_str().unwrap();
        assert_eq!(state.store_sessions.open(sid).unwrap().meta().title, "cfg");

        let bad = call(
            &state,
            &format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"session.config","params":{{"session_id":"{sid}","planner":{{"model":"  "}}}}}}"#
            ),
        );
        assert_eq!(bad["error"]["code"], -32602, "{bad}");

        let bad2 = call(
            &state,
            &format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"session.config","params":{{"session_id":"{sid}","executor":123}}}}"#
            ),
        );
        assert_eq!(bad2["error"]["code"], -32602, "{bad2}");

        let ok = call(
            &state,
            &format!(
                r#"{{"jsonrpc":"2.0","id":4,"method":"session.config","params":{{"session_id":"{sid}","model":{{"model":" m ","reasoning_effort":" HIGH "}}}}}}"#
            ),
        );
        assert_eq!(ok["result"]["summary"]["model"]["model"], "m", "{ok}");
        assert_eq!(
            ok["result"]["summary"]["model"]["reasoning_effort"], "high",
            "{ok}"
        );
    }

    #[test]
    fn swarm_spawn_validates_blank_model_and_allows_colon_in_model_id() {
        let (_dir, state) = state();
        call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"task.add","params":{"id":"a","title":"first"}}"#,
        );
        let blank = call(
            &state,
            r#"{"jsonrpc":"2.0","id":2,"method":"swarm.spawn","params":{"task_id":"a","prompt":"x","model":"  "}}"#,
        );
        assert_eq!(blank["error"]["code"], -32602, "{blank}");

        // Colons in a model id (e.g. `grok-4.7:xhigh`, `llama-3:free`) are
        // part of the model id, never a validation error.
        let colon = call(
            &state,
            r#"{"jsonrpc":"2.0","id":3,"method":"swarm.spawn","params":{"task_id":"a","prompt":"x","model":"grok-4.7:xhigh","reasoning_effort":"high"}}"#,
        );
        assert_ne!(colon["error"]["code"], -32602, "{colon}");
    }
}
