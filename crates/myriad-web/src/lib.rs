//! Local Web Studio (`myriad web`) for Myriad.
//!
//! Serves an embedded desktop-style single-page UI (`GET /`) plus a JSON + SSE
//! API bridging the live [`Orchestrator`] (Plan <-> Execute, guardrails), the
//! `myriadd` swarm daemon, dynamic `/models` auto-routing, the encrypted
//! credential vault and the self-optimization engine (guardrail tuning,
//! Playbook, `/refine-prompt`, reversible compaction).
//!
//! Layout: [`http`] (wire plumbing), [`api`] (routes), [`swarm`] (daemon
//! JSON-RPC bridge), [`ui`] (embedded assets).

pub mod api;
pub mod http;
pub mod swarm;
pub mod ui;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use myriad_core::config::{Config, ProviderConfig};
use myriad_core::optimizer::{OrchestratorMetrics, PromptFrictionLog};
use myriad_core::orchestrator::Orchestrator;
use myriad_core::project::ProjectStore;
use myriad_core::prompt::{AgentDef, discover_primary_agents};
use myriad_core::session::SessionStore;
use myriad_core::subagent::{
    BackgroundEventNotifier, BackgroundNotifier, BackgroundSubagentEvent,
    BackgroundSubagentNotification,
};
use myriad_core::vault::CredentialVault;
use myriad_swarm::{PlaybookStore, SwarmMonitor};
use myriad_wire::resilience::Resilience;
use myriad_wire::{Message, ModelInfo};
use serde::Serialize;
use serde_json::Value;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, watch};

pub use api::{TurnReport, dispatch, route, run_turn};
pub use http::{Request, Response};
pub use swarm::{DaemonClient, DaemonError};

const MAX_EVENT_LOG: usize = 4000;

/// Process-wide fan-out for every browser-visible Web event.
pub struct EventBus {
    next_seq: AtomicU64,
    log: std::sync::Mutex<VecDeque<(u64, Value)>>,
    tx: tokio::sync::broadcast::Sender<Value>,
}

impl EventBus {
    fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(1024);
        Self {
            next_seq: AtomicU64::new(1),
            log: std::sync::Mutex::new(VecDeque::new()),
            tx,
        }
    }

    pub fn emit(&self, kind: &str, data: Value) -> u64 {
        // Publish in cursor order even when several child agents emit at once.
        let mut log = self.log.lock().unwrap();
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let mut event = match data {
            Value::Object(object) => Value::Object(object),
            other => serde_json::json!({ "data": other }),
        };
        let object = event.as_object_mut().expect("event object");
        object.insert("seq".into(), serde_json::json!(seq));
        object.insert("kind".into(), serde_json::json!(kind));
        log.push_back((seq, event.clone()));
        while log.len() > MAX_EVENT_LOG {
            log.pop_front();
        }
        let _ = self.tx.send(event);
        seq
    }

    pub fn subscribe(&self, since: u64) -> (Vec<Value>, tokio::sync::broadcast::Receiver<Value>) {
        let rx = self.tx.subscribe();
        let backlog = self
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(seq, _)| *seq >= since)
            .map(|(_, event)| event.clone())
            .collect();
        (backlog, rx)
    }
}

/// Shared state behind `myriad web`.
pub struct WebState {
    pub workspace: PathBuf,
    /// Workspace used to scope persisted sessions (`None` for ephemeral sessions).
    pub session_workspace: Option<PathBuf>,
    pub socket_path: PathBuf,
    pub config: Config,
    pub provider_config: Option<ProviderConfig>,
    pub resilience: Resilience,
    pub catalog: Vec<ModelInfo>,
    /// Single-flight guard for the background `/models` catalog refresh:
    /// while a fetch is in flight, further stale responses must not spawn
    /// duplicate fetches.
    pub catalog_refreshing: Arc<AtomicBool>,
    pub store: SessionStore,
    pub projects: ProjectStore,
    pub agents: Vec<AgentDef>,
    pub active_agent: usize,
    pub metrics: OrchestratorMetrics,
    pub friction: PromptFrictionLog,
    pub playbook: PlaybookStore,
    /// Live orchestrator behind its own lock, so a long turn never blocks the
    /// status, swarm or optimize routes.
    pub orchestrator: Arc<Mutex<Option<Orchestrator>>>,
    /// Last known orchestrator snapshot, served while a turn holds the lock.
    pub orch_snapshot: Arc<std::sync::Mutex<OrchSnapshot>>,
    /// In-process swarm monitor for the active session.
    pub swarm_monitor: Arc<std::sync::Mutex<Option<SwarmMonitor>>>,
    /// Cancellation watch channel for interrupting in-flight turns.
    pub cancel_tx: watch::Sender<u64>,
    pub background_notifier: BackgroundNotifier,
    pub background_notifications:
        Arc<Mutex<mpsc::UnboundedReceiver<BackgroundSubagentNotification>>>,
    pub background_event_notifier: BackgroundEventNotifier,
    pub background_events: Arc<Mutex<mpsc::UnboundedReceiver<BackgroundSubagentEvent>>>,
    pub events: Arc<EventBus>,
    /// Whether `myriad web` attached to a running `myriadd` agent daemon.
    pub daemon_attached: bool,
    /// Whether this server is allowed to attach to `myriadd` for workspace-bound sessions.
    pub daemon_enabled: bool,
    /// Credential vault directory override (`None` = `~/.config/myriad`).
    pub vault_dir: Option<PathBuf>,
}

impl WebState {
    pub fn new(
        workspace: impl Into<PathBuf>,
        orchestrator: Option<Orchestrator>,
        provider_config: Option<ProviderConfig>,
        resilience: Resilience,
    ) -> Self {
        let workspace = workspace.into();
        let socket_path = Config::default_socket_path();
        let playbook =
            PlaybookStore::open(myriad_core::session::default_home().join("playbook.jsonl"))
                .unwrap_or_else(|_| PlaybookStore::in_memory());
        let store = SessionStore::global();
        let projects = ProjectStore::global();
        let agents = discover_primary_agents(&workspace);
        let config = Config::load_default().unwrap_or_default();
        let (cancel_tx, _) = watch::channel(0u64);
        let (background_tx, background_rx) =
            mpsc::unbounded_channel::<BackgroundSubagentNotification>();
        let (background_event_tx, background_event_rx) =
            mpsc::unbounded_channel::<BackgroundSubagentEvent>();
        let background_notifier: BackgroundNotifier = Arc::new(move |notification| {
            let _ = background_tx.send(notification);
        });
        let background_event_notifier: BackgroundEventNotifier = Arc::new(move |event| {
            let _ = background_event_tx.send(event);
        });
        let snapshot = OrchSnapshot::of(orchestrator.as_ref());
        Self {
            workspace: workspace.clone(),
            session_workspace: Some(workspace),
            socket_path,
            config,
            provider_config,
            resilience,
            catalog: Vec::new(),
            catalog_refreshing: Arc::new(AtomicBool::new(false)),
            store,
            projects,
            agents,
            active_agent: 0,
            orchestrator: Arc::new(Mutex::new(orchestrator)),
            orch_snapshot: Arc::new(std::sync::Mutex::new(snapshot)),
            swarm_monitor: Arc::new(std::sync::Mutex::new(None)),
            cancel_tx,
            background_notifier,
            background_notifications: Arc::new(Mutex::new(background_rx)),
            background_event_notifier,
            background_events: Arc::new(Mutex::new(background_event_rx)),
            events: Arc::new(EventBus::new()),
            daemon_attached: false,
            daemon_enabled: false,
            metrics: OrchestratorMetrics::default(),
            friction: PromptFrictionLog::new(),
            playbook,
            vault_dir: None,
        }
    }

    pub fn with_config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    pub fn with_session_store(mut self, store: SessionStore) -> Self {
        self.store = store;
        self
    }

    pub fn with_project_store(mut self, projects: ProjectStore) -> Self {
        self.projects = projects;
        self
    }

    pub fn with_session_workspace(mut self, workspace: Option<PathBuf>) -> Self {
        self.session_workspace = workspace;
        self
    }

    pub fn with_daemon_enabled(mut self, enabled: bool) -> Self {
        self.daemon_enabled = enabled;
        self
    }

    pub fn with_background_notifications(
        mut self,
        notifier: BackgroundNotifier,
        receiver: mpsc::UnboundedReceiver<BackgroundSubagentNotification>,
    ) -> Self {
        self.background_notifier = notifier;
        self.background_notifications = Arc::new(Mutex::new(receiver));
        self
    }

    pub fn with_background_events(
        mut self,
        notifier: BackgroundEventNotifier,
        receiver: mpsc::UnboundedReceiver<BackgroundSubagentEvent>,
    ) -> Self {
        self.background_event_notifier = notifier;
        self.background_events = Arc::new(Mutex::new(receiver));
        self
    }

    pub fn with_swarm_monitor(self, monitor: Option<SwarmMonitor>) -> Self {
        *self
            .swarm_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = monitor;
        self
    }

    pub fn with_daemon_attached(mut self, attached: bool) -> Self {
        self.daemon_attached = attached;
        self
    }

    pub fn active_agent_name(&self) -> String {
        self.agents
            .get(self.active_agent)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| "build".into())
    }

    /// Encrypted credential vault used by the auth routes.
    pub fn vault(&self) -> CredentialVault {
        match &self.vault_dir {
            Some(dir) => CredentialVault::new(dir),
            None => CredentialVault::open_default(),
        }
    }

    /// JSON-RPC bridge to `myriadd`.
    pub fn daemon(&self) -> DaemonClient {
        DaemonClient::new(self.socket_path.clone())
    }

    /// Last orchestrator snapshot recorded outside a turn.
    pub fn cached_snapshot(&self) -> OrchSnapshot {
        self.orch_snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Record a fresh orchestrator snapshot for lock-free readers.
    pub fn store_snapshot(&self, snapshot: OrchSnapshot) {
        *self
            .orch_snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
        self.emit_status(false);
    }

    pub fn emit_status(&self, busy: bool) {
        let mut value = serde_json::to_value(self.cached_snapshot()).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.insert("busy".into(), Value::Bool(busy));
        }
        self.events.emit("status", value);
    }
}

/// UI-facing snapshot of the orchestrator, readable without its lock.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ContextBreakdown {
    pub system_tokens: u64,
    pub message_tokens: u64,
    pub tool_tokens: u64,
    pub total_messages: usize,
    pub visible_messages: usize,
    pub active_folds: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrchSnapshot {
    pub configured: bool,
    pub orch_enabled: bool,
    pub mode: String,
    pub planner: String,
    #[serde(default)]
    pub planner_provider: Option<String>,
    pub planner_effort: Option<String>,
    pub planner_levels: Option<Vec<String>>,
    pub executor: String,
    #[serde(default)]
    pub executor_provider: Option<String>,
    pub executor_effort: Option<String>,
    pub executor_levels: Option<Vec<String>>,
    pub steps: usize,
    pub max_steps: usize,
    pub max_consecutive_failures: usize,
    pub model: String,
    #[serde(default)]
    pub model_provider: Option<String>,
    pub model_effort: Option<String>,
    pub model_levels: Option<Vec<String>>,
    pub context_limit: Option<u64>,
    pub context_tokens: u64,
    pub context_breakdown: Option<ContextBreakdown>,
    pub session_id: String,
    pub session_title: String,
    pub messages: usize,
    pub nodes: usize,
    pub has_plan: bool,
    pub last_plan: Option<String>,
}

impl Default for OrchSnapshot {
    fn default() -> Self {
        Self {
            configured: false,
            orch_enabled: false,
            mode: "offline".into(),
            planner: "-".into(),
            planner_provider: None,
            planner_effort: None,
            planner_levels: None,
            executor: "-".into(),
            executor_provider: None,
            executor_effort: None,
            executor_levels: None,
            steps: 0,
            max_steps: 0,
            max_consecutive_failures: 0,
            model: "-".into(),
            model_provider: None,
            model_effort: None,
            model_levels: None,
            context_limit: None,
            context_tokens: 0,
            context_breakdown: None,
            session_id: String::new(),
            session_title: String::new(),
            messages: 0,
            nodes: 0,
            has_plan: false,
            last_plan: None,
        }
    }
}

impl OrchSnapshot {
    pub fn of(orchestrator: Option<&Orchestrator>) -> Self {
        let Some(orchestrator) = orchestrator else {
            return Self::default();
        };
        let agent = orchestrator.agent();
        let summary = agent.session().summary();
        let model_provider = orchestrator
            .active_slot()
            .read()
            .ok()
            .and_then(|s| s.provider_name.clone());
        let history = agent.history();
        let projected = agent.compaction().project(&history);
        let active_folds = agent.compaction().folds().len();
        let system_tokens = (agent.options().system.len() as u64).div_ceil(4);
        let mut message_tokens = 0u64;
        let mut tool_tokens = 0u64;
        for msg in &projected {
            for block in &msg.content {
                match block {
                    myriad_wire::ContentBlock::Text(t)
                    | myriad_wire::ContentBlock::Thinking(t)
                    | myriad_wire::ContentBlock::ThinkingSigned { text: t, .. } => {
                        message_tokens = message_tokens.saturating_add((t.len() as u64).div_ceil(4));
                    }
                    myriad_wire::ContentBlock::ToolCall(c) => {
                        let bytes = c.name.len() + c.arguments.to_string().len();
                        tool_tokens = tool_tokens.saturating_add((bytes as u64).div_ceil(4));
                    }
                    myriad_wire::ContentBlock::ToolResult(r) => {
                        tool_tokens =
                            tool_tokens.saturating_add((r.content.len() as u64).div_ceil(4));
                    }
                    _ => {}
                }
            }
        }
        let context_tokens = system_tokens
            .saturating_add(message_tokens)
            .saturating_add(tool_tokens);
        let context_breakdown = Some(ContextBreakdown {
            system_tokens,
            message_tokens,
            tool_tokens,
            total_messages: history.len(),
            visible_messages: projected.len(),
            active_folds,
        });
        Self {
            configured: true,
            orch_enabled: orchestrator.is_enabled() && !orchestrator.is_free_mode(),
            mode: orchestrator.mode_label(),
            planner: orchestrator.planner_slot().model.clone(),
            planner_provider: orchestrator.planner_slot().provider_name.clone(),
            planner_levels: orchestrator.planner_slot().effort_levels.clone(),
            planner_effort: orchestrator.planner_slot().reasoning_effort.clone(),
            executor: orchestrator.executor_slot().model.clone(),
            executor_provider: orchestrator.executor_slot().provider_name.clone(),
            executor_levels: orchestrator.executor_slot().effort_levels.clone(),
            executor_effort: orchestrator.executor_slot().reasoning_effort.clone(),
            steps: orchestrator.steps(),
            max_steps: orchestrator.guardrails().max_steps,
            max_consecutive_failures: orchestrator.guardrails().max_consecutive_failures,
            model: agent.model().to_string(),
            model_provider,
            model_levels: orchestrator
                .active_slot()
                .read()
                .ok()
                .and_then(|s| s.effort_levels.clone()),
            model_effort: agent.reasoning_effort().map(str::to_string),
            context_limit: agent.context_limit(),
            context_tokens,
            context_breakdown,
            session_id: agent.session_id().to_string(),
            session_title: summary.title,
            messages: history.len(),
            nodes: agent.session().len(),
            has_plan: orchestrator.last_plan().is_some(),
            last_plan: orchestrator.last_plan().map(str::to_string),
        }
    }
}

/// Bind `127.0.0.1:port`, falling back across `port..=port + 19` when
/// `auto_fallback` is true. Returns the bound listener and actual port.
pub async fn bind_port(port: u16, auto_fallback: bool) -> anyhow::Result<(TcpListener, u16)> {
    let max_tries = if auto_fallback { 20 } else { 1 };
    let mut listener = None;
    let mut bound_port = port;
    let mut last_err = None;
    for offset in 0..max_tries {
        let candidate = port.saturating_add(offset);
        match TcpListener::bind(("127.0.0.1", candidate)).await {
            Ok(l) => {
                listener = Some(l);
                bound_port = candidate;
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && auto_fallback => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => anyhow::bail!(
            "no free port found in {}..={}: {}",
            port,
            port.saturating_add(max_tries - 1),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "address in use".into())
        ),
    };
    Ok((listener, bound_port))
}

/// Start the HTTP server on `127.0.0.1:port`. When `auto_fallback` is true and
/// `port` is already in use, tries subsequent ports up to `port + 20`.
pub async fn serve_port(
    port: u16,
    auto_fallback: bool,
    state: Arc<Mutex<WebState>>,
) -> anyhow::Result<()> {
    let (listener, bound_port) = bind_port(port, auto_fallback).await?;
    if bound_port != port {
        eprintln!("note: port {port} is busy, fell back to {bound_port}");
    }
    eprintln!("myriad web listening on http://127.0.0.1:{bound_port}");
    serve_listener(listener, state).await
}

/// Start the HTTP server on an exact `bind_addr` (e.g. `127.0.0.1:4848`).
pub async fn serve(bind_addr: &str, state: Arc<Mutex<WebState>>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    eprintln!("myriad web listening on http://{bind_addr}");
    serve_listener(listener, state).await
}

/// Accept loop: one task per connection, never blocking on a single client.
pub async fn serve_listener(
    listener: TcpListener,
    state: Arc<Mutex<WebState>>,
) -> anyhow::Result<()> {
    tokio::spawn(background_notification_worker(Arc::clone(&state)));
    tokio::spawn(background_event_worker(Arc::clone(&state)));
    tokio::spawn(swarm_event_worker(Arc::clone(&state)));
    loop {
        let (stream, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = handle_connection(stream, state).await;
        });
    }
}

async fn swarm_event_worker(state: Arc<Mutex<WebState>>) {
    let mut last: Option<myriad_swarm::SwarmSnapshot> = None;
    let mut daemon_cursor = 0u64;
    let mut daemon_event_cursor = 0u64;
    let mut daemon_event_session = String::new();
    let mut last_daemon = String::new();
    let mut last_daemon_session = String::new();
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(150));
    loop {
        ticker.tick().await;
        let (monitor, events, daemon, daemon_session) = {
            let guard = state.lock().await;
            (
                guard
                    .swarm_monitor
                    .lock()
                    .ok()
                    .and_then(|monitor| monitor.clone()),
                Arc::clone(&guard.events),
                guard
                    .daemon_attached
                    .then(|| DaemonClient::new(guard.socket_path.clone())),
                guard.cached_snapshot().session_id,
            )
        };
        if let Some(snapshot) = monitor.map(|monitor| monitor.snapshot()) {
            if last.as_ref() != Some(&snapshot) {
                last = Some(snapshot.clone());
                events.emit(
                    "swarm",
                    serde_json::json!({
                        "source": "in-process",
                        "snapshot": snapshot,
                    }),
                );
            }
        }
        if let Some(client) = daemon {
            let snapshot = client.snapshot(daemon_cursor).await;
            daemon_cursor = snapshot
                .get("cursor")
                .and_then(Value::as_u64)
                .unwrap_or(daemon_cursor);
            let signature = snapshot.to_string();
            if signature != last_daemon {
                last_daemon = signature;
                events.emit(
                    "swarm",
                    serde_json::json!({
                        "source": "daemon",
                        "snapshot": snapshot,
                    }),
                );
            }
            if !daemon_session.is_empty() {
                if let Ok(sess_snap) = client.session_swarm(&daemon_session).await {
                    let sig = sess_snap.to_string();
                    if sig != last_daemon_session {
                        last_daemon_session = sig;
                        events.emit(
                            "swarm",
                            serde_json::json!({
                                "source": "daemon-session",
                                "session_id": daemon_session,
                                "snapshot": sess_snap,
                            }),
                        );
                    }
                }
                if daemon_event_session != daemon_session {
                    daemon_event_session = daemon_session.clone();
                    daemon_event_cursor = 0;
                }
                if let Ok(events_value) = client
                    .call(
                        "session.events",
                        serde_json::json!({
                            "session_id": daemon_session,
                            "since": daemon_event_cursor,
                        }),
                    )
                    .await
                {
                    daemon_event_cursor = events_value
                        .get("next")
                        .and_then(Value::as_u64)
                        .unwrap_or(daemon_event_cursor);
                    if let Some(items) = events_value.get("events").and_then(Value::as_array) {
                        let first = daemon_event_cursor.saturating_sub(items.len() as u64);
                        for (offset, event) in items.iter().enumerate() {
                            events.emit(
                                "daemon_turn",
                                serde_json::json!({
                                    "session_id": daemon_session,
                                    "daemon_seq": first + offset as u64,
                                    "event": event,
                                }),
                            );
                        }
                    }
                }
            }
        }
    }
}

async fn background_event_worker(state: Arc<Mutex<WebState>>) {
    let (receiver, events) = {
        let guard = state.lock().await;
        (
            Arc::clone(&guard.background_events),
            Arc::clone(&guard.events),
        )
    };
    loop {
        let event = {
            let mut rx = receiver.lock().await;
            let Some(event) = rx.recv().await else {
                break;
            };
            event
        };
        events.emit(
            "turn",
            serde_json::json!({
                "session_id": event.parent_session,
                "event": myriad_core::stream::TurnEvent::Subagent {
                    id: event.subagent_id,
                    role: event.role,
                    event: Box::new(event.event),
                },
            }),
        );
    }
}

async fn background_notification_worker(state: Arc<Mutex<WebState>>) {
    let receiver = {
        let guard = state.lock().await;
        Arc::clone(&guard.background_notifications)
    };
    loop {
        let notification = {
            let mut rx = receiver.lock().await;
            let Some(notification) = rx.recv().await else {
                break;
            };
            notification
        };
        let (current_session, store) = {
            let guard = state.lock().await;
            (guard.cached_snapshot().session_id, guard.store.clone())
        };
        let prompt = notification.parent_prompt();
        if notification.parent_session != current_session {
            if let Ok(mut tree) = store.open(&notification.parent_session) {
                let _ = tree.append(Message::user(prompt));
            }
            continue;
        }
        let event_bus = {
            let guard = state.lock().await;
            Arc::clone(&guard.events)
        };
        event_bus.emit(
            "background_notice",
            serde_json::json!({
                "session_id": notification.parent_session,
                "subagent_id": notification.subagent_id,
                "role": notification.role,
                "model": notification.model,
                "ok": notification.result.is_ok(),
            }),
        );
        loop {
            let orchestrator = {
                let guard = state.lock().await;
                Arc::clone(&guard.orchestrator)
            };
            if orchestrator.try_lock().is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
        let (current_session, initial_cancel) = {
            let guard = state.lock().await;
            (
                guard.cached_snapshot().session_id,
                *guard.cancel_tx.borrow(),
            )
        };
        if current_session != notification.parent_session {
            if let Ok(mut tree) = store.open(&notification.parent_session) {
                let _ = tree.append(Message::user(prompt));
            }
            continue;
        }
        let mut sink = |event: myriad_core::stream::TurnEvent| {
            event_bus.emit(
                "background_turn",
                serde_json::json!({
                    "session_id": notification.parent_session,
                    "event": event,
                }),
            );
        };
        let _ = api::run_turn(&state, &prompt, initial_cancel, &mut sink).await;
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<WebState>>,
) -> anyhow::Result<()> {
    let request = match http::read_request(&mut stream).await {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(http::ReadError::Timeout) => {
            let resp = http::Response::error("408 Request Timeout", "request read timed out");
            return http::write_response(&mut stream, resp).await;
        }
        Err(http::ReadError::PayloadTooLarge) => {
            let resp = http::Response::error("413 Payload Too Large", "request body too large");
            return http::write_response(&mut stream, resp).await;
        }
        Err(http::ReadError::Io(err)) => return Err(err),
    };
    let response = api::route(&request, &state).await;
    http::write_response(&mut stream, response).await
}
