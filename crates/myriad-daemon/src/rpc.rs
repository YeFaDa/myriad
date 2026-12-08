//! JSON-RPC 2.0 dispatch for the daemon.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use myriad_core::agent::{Agent, AgentOptions};
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::orchestrator::{Guardrails, Mode, ModelSpec, Orchestrator};
use myriad_core::prompt::{SystemPrompt, discover_project_rules, load_profile_from};
use myriad_core::session::{SessionStore, SessionTree};
use myriad_core::stream::history_to_transcript;
use myriad_core::subagent::SubagentTool;
use myriad_swarm::{AgentWorker, CheckSpec, SwarmRuntime, SwarmTool, TaskStatus, Verifier};
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::Provider;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sessions::SessionManager;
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
        let checks = std::env::var("MYRIAD_VERIFY_CHECKS")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|check| !check.is_empty())
                    .map(|check| CheckSpec::new(check, check))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|_| vec![CheckSpec::new("diff-check", "git diff --check")]);
        let runtime = SwarmRuntime::new(&workspace, Verifier::new(checks))?;
        {
            // Restore persisted tasks into the live graph.
            let persisted = store.load_graph()?;
            let mut graph = runtime.graph();
            for task in persisted.tasks() {
                graph.add(task.id.clone(), task.title.clone(), task.deps.clone());
                graph.restore_status(&task.id, task.status);
                if let (Some(worker), Some(worktree)) = (&task.worker, &task.worktree) {
                    graph.assign(&task.id, worker.clone(), worktree.clone());
                }
            }
        }
        let store_sessions = SessionStore::for_workspace(&workspace);
        Ok(Self {
            workspace,
            store: Mutex::new(store),
            store_sessions,
            sessions: SessionManager::new(),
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
            let path = PathBuf::from(ws);
            let store = SessionStore::for_workspace(&path);
            (path, store)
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
        let result = match request.method.as_str() {
            "agent.turn" => self.run_agent_turn(params).await,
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
                    None => match store.new_session() {
                        Ok(tree) => tree.id().to_string(),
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
                *self.active_session.lock().unwrap() = Some(sid.clone());
                self.sessions
                    .start_turn(&ws, &sid, message)
                    .await
                    .map(|since| {
                        json!({
                            "session_id": sid,
                            "since": since,
                            "started": true,
                        })
                    })
                    .map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })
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
                    .map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })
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
                            "diff": w.diff,
                        })).collect::<Vec<_>>(),
                        "board": snap.board,
                    })),
                    None => Ok(json!({ "workers": [], "board": [] })),
                }
            }
            "session.delete" => {
                let sid = params.get("session_id").and_then(Value::as_str).map(str::to_string);
                let out = self.handle_line(line);
                if let Some(sid) = sid {
                    self.sessions.evict(&sid).await;
                }
                return out;
            }
            _ => return self.handle_line(line),
        };
        if request.id.is_none() {
            return None;
        }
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

    async fn run_agent_turn(&self, params: Value) -> Result<Value, RpcError> {
        let message = field(&params, "message")?;
        let requested_session = params
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let tree = match requested_session {
            Some(id) => self.store_sessions.open(&id).map_err(|e| RpcError {
                code: -32000,
                message: e.to_string(),
            })?,
            None => {
                let active = self.active_session.lock().unwrap().clone();
                match active.and_then(|id| self.store_sessions.open(&id).ok()) {
                    Some(tree) => tree,
                    None => self.store_sessions.new_session().map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })?,
                }
            }
        };
        let session_id = tree.id().to_string();
        *self.active_session.lock().unwrap() = Some(session_id.clone());

        let config = Config::load_default().map_err(|e| RpcError {
            code: -32000,
            message: e.to_string(),
        })?;
        let (_pname, pcfg) = config.selected_provider_or_preset().map_err(|e| RpcError {
            code: -32000,
            message: e.to_string(),
        })?;
        let resilience = config.limits.resilience();
        let provider: Arc<dyn Provider> =
            Arc::from(pcfg.build_with(resilience).map_err(|e| RpcError {
                code: -32000,
                message: e.to_string(),
            })?);
        let model = config
            .agent
            .model
            .clone()
            .unwrap_or_else(|| pcfg.model.clone());
        let profile_dirs = vec![self.workspace.join("profiles")];
        let mut tools = ToolRegistry::core();
        tools.push(Box::new(SubagentTool::new(
            Arc::clone(&provider),
            &model,
            profile_dirs.clone(),
        )));
        let mut system = SystemPrompt::new();
        if let Some(rules) = discover_project_rules(&self.workspace) {
            system = system.project_rules(rules);
        }
        system = system.dynamic(format!("Workspace: {}", self.workspace.display()));
        let mut options = AgentOptions::new(&model);
        options.system = system.render();
        let agent = Agent::new(
            Arc::clone(&provider),
            tools,
            ToolContext::new(&self.workspace),
            options,
        )
        .with_session(tree);
        let meta = agent.session().meta().clone();
        let mut orch = Orchestrator::new(agent, Guardrails::default()).with_enabled(meta.orch_enabled);
        if let Ok(swarm_tool) = SwarmTool::new(
            &self.workspace,
            provider,
            &model,
            profile_dirs,
            orch.plan_mode_flag(),
        ) {
            let active_slot = orch.active_slot();
            orch.agent_mut()
                .tools_mut()
                .insert_or_replace(Box::new(swarm_tool.with_active_slot(active_slot)));
        }

        orch.begin_user_turn();
        let outcome = orch.turn(&message, &mut |_| {}).await.map_err(|e| RpcError {
            code: -32000,
            message: e.to_string(),
        })?;
        orch.finish_user_turn();
        let _ = orch.sync_session_meta(meta.agent.as_deref(), None);
        let summary = orch.agent().session().summary();
        let _ = self
            .store
            .lock()
            .unwrap()
            .upsert_session(&self.workspace.display().to_string(), &summary);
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
        if request.id.is_none() {
            return None;
        }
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
                let list = store.list().map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                let ws = ws_path.display().to_string();
                {
                    let store = self.store.lock().unwrap();
                    for summary in &list {
                        let _ = store.upsert_session(&ws, summary);
                    }
                }
                let active_session_id = self.active_session.lock().unwrap().clone();
                Ok(json!({
                    "workspace": ws,
                    "active_session_id": active_session_id,
                    "sessions": list,
                }))
            }
            "session.create" => {
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let mut tree = store.new_session().map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                if let Some(title) = params.get("title").and_then(Value::as_str)
                    && !title.trim().is_empty()
                {
                    let _ = tree.update_meta(|m| m.title = title.trim().to_string());
                }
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
                let (_, store) = self.resolve_workspace_and_store(&params);
                let path = store.path_for(&id).map_err(|e| RpcError {
                    code: -32602,
                    message: e.to_string(),
                })?;
                if !path.exists() {
                    return Err(RpcError {
                        code: -32004,
                        message: format!("session `{id}` not found"),
                    });
                }
                let tree = SessionTree::open_readonly(path).map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                Ok(json!({
                    "summary": tree.summary(),
                    "transcript": history_to_transcript(&tree.active_history()),
                }))
            }
            "session.resume" => {
                let id = field(&params, "session_id")?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let tree = store.open(&id).map_err(|e| RpcError {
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
                    "transcript": history_to_transcript(&tree.active_history()),
                }))
            }
            "session.rename" => {
                let id = field(&params, "session_id")?;
                let title = field(&params, "title")?;
                let (ws_path, store) = self.resolve_workspace_and_store(&params);
                let summary = store.rename(&id, &title).map_err(|e| RpcError {
                    code: -32000,
                    message: e.to_string(),
                })?;
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .upsert_session(&ws_path.display().to_string(), &summary);
                Ok(json!({ "summary": summary }))
            }
            "session.delete" => {
                let id = field(&params, "session_id")?;
                let (_, store) = self.resolve_workspace_and_store(&params);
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
                let mut tree = self.store_sessions.open(&id).map_err(|e| RpcError {
                    code: -32004,
                    message: e.to_string(),
                })?;
                tree.update_meta(|meta| {
                    if let Some(v) = params.get("orch_enabled").and_then(Value::as_bool) {
                        meta.orch_enabled = v;
                    }
                    if let Some(v) = params.get("planner").and_then(Value::as_str) {
                        meta.planner = Some(v.to_string());
                    }
                    if let Some(v) = params.get("executor").and_then(Value::as_str) {
                        meta.executor = Some(v.to_string());
                    }
                    if let Some(v) = params.get("agent").and_then(Value::as_str) {
                        meta.agent = Some(v.to_string());
                    }
                    if let Some(v) = params.get("model").and_then(Value::as_str) {
                        meta.model = Some(v.to_string());
                    }
                    if let Some(v) = params.get("mode").and_then(Value::as_str) {
                        meta.mode = Some(if v == "plan" { Mode::Plan.to_string() } else { Mode::Execute.to_string() });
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
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .upsert_session(&self.workspace.display().to_string(), &summary);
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
                    let role = params.get("role").and_then(Value::as_str).map(str::to_string);
                    let model_override = params.get("model").and_then(Value::as_str).map(str::to_string);
                    let effort = params
                        .get("reasoning_effort")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let read_only = params
                        .get("read_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let config = Config::load_default().map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })?;
                    let (_pname, pcfg) = config.selected_provider_or_preset().map_err(|e| RpcError {
                        code: -32000,
                        message: e.to_string(),
                    })?;
                    let resilience = config.limits.resilience();
                    let (provider, resolved_model, resolved_effort) = match model_override.as_deref() {
                        Some(raw) => {
                            let spec = ModelSpec::parse(raw).map_err(|e| RpcError {
                                code: -32602,
                                message: e.to_string(),
                            })?;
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
                            let (prov, _, _) = target_pcfg
                                .build_for_model(&spec.model, &[], resilience)
                                .map_err(|e| RpcError {
                                    code: -32000,
                                    message: e.to_string(),
                                })?;
                            (Arc::from(prov), spec.model, effort.or(spec.reasoning_effort))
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
                            (prov, fallback_model, effort)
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
                            system =
                                system.dynamic(format!("Worktree: {}", ctx.worktree.path.display()));
                            let mut options = AgentOptions::new(&resolved_model);
                            options.system = system.render();
                            options.reasoning_effort = resolved_effort;
                            let mut agent = Agent::new(
                                provider,
                                ToolRegistry::core(),
                                ToolContext::new(&ctx.worktree.path),
                                options,
                            );
                            if read_only {
                                agent.set_allowlist(Some(vec![
                                    "Read".into(),
                                    "Grep".into(),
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
                let since = params.get("since").and_then(Value::as_u64).unwrap_or(0) as usize;
                match self.runtime.worker_log(&task_id, since) {
                    Some((lines, model, paused)) => {
                        Ok(json!({ "lines": lines, "model": model, "paused": paused }))
                    }
                    None => Err(RpcError {
                        code: -32000,
                        message: format!("no worker for task `{task_id}`"),
                    }),
                }
            }
            "swarm.diff" => {
                let task_id = field(&params, "task_id")?;
                let diff = self.runtime.worker_diff(&task_id).map_err(|error| RpcError {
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
            "swarm.verify" => {
                let task_id = field(&params, "task_id")?;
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
        self.store
            .lock()
            .unwrap()
            .save_graph(&graph)
            .map_err(|error| RpcError {
                code: -32001,
                message: error.to_string(),
            })
    }
}

fn field(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| RpcError {
            code: -32602,
            message: format!("missing `{name}`"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> (tempfile::TempDir, DaemonState) {
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::new(Store::in_memory().unwrap(), dir.path()).unwrap();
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

        let worktree_file = repo.join(".myriad/worktrees/worker-a/hi.txt");
        for _ in 0..100 {
            if worktree_file.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(worktree_file.exists(), "worker did not finish");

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

    #[test]
    fn daemon_health_and_session_crud_over_rpc() {
        let (_dir, state) = state();
        let health = call(&state, r#"{"jsonrpc":"2.0","id":1,"method":"daemon.health","params":{}}"#);
        assert_eq!(health["result"]["ok"], true);
        assert_eq!(health["result"]["mode"], "agent-daemon");

        let created = call(
            &state,
            r#"{"jsonrpc":"2.0","id":2,"method":"session.create","params":{"title":"Daemon Task"}}"#,
        );
        let sid = created["result"]["session_id"].as_str().unwrap().to_string();
        assert_eq!(created["result"]["summary"]["title"], "Daemon Task");

        let mut tree = SessionTree::open(state.store_sessions.path_for(&sid).unwrap()).unwrap();
        tree.update_meta(|m| m.title = "Daemon Task".into()).unwrap();
        tree.append(myriad_wire::Message::user("hello daemon")).unwrap();
        drop(tree);

        let listed = call(&state, r#"{"jsonrpc":"2.0","id":3,"method":"session.list","params":{}}"#);
        assert_eq!(listed["result"]["sessions"].as_array().unwrap().len(), 1);

        let renamed = call(
            &state,
            &format!(r#"{{"jsonrpc":"2.0","id":4,"method":"session.rename","params":{{"session_id":"{sid}","title":"Updated Title"}}}}"#),
        );
        assert_eq!(renamed["result"]["summary"]["title"], "Updated Title");

        let got = call(
            &state,
            &format!(r#"{{"jsonrpc":"2.0","id":5,"method":"session.get","params":{{"session_id":"{sid}"}}}}"#),
        );
        assert_eq!(got["result"]["transcript"].as_array().unwrap().len(), 1);

        let deleted = call(
            &state,
            &format!(r#"{{"jsonrpc":"2.0","id":6,"method":"session.delete","params":{{"session_id":"{sid}"}}}}"#),
        );
        assert_eq!(deleted["result"]["deleted"], true);
    }
}
