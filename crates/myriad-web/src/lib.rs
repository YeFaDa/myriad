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

use std::path::PathBuf;
use std::sync::Arc;

use myriad_core::compaction::CompactionIndex;
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::optimizer::{OrchestratorMetrics, PromptFrictionLog};
use myriad_core::orchestrator::Orchestrator;
use myriad_core::prompt::{AgentDef, discover_primary_agents};
use myriad_core::session::SessionStore;
use myriad_core::vault::CredentialVault;
use myriad_swarm::{PlaybookStore, SwarmMonitor};
use myriad_wire::ModelInfo;
use myriad_wire::resilience::Resilience;
use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};

pub use api::{TurnReport, dispatch, route, run_turn};
pub use http::{Request, Response};
pub use swarm::{DaemonClient, DaemonError};

/// Shared state behind `myriad web`.
pub struct WebState {
    pub workspace: PathBuf,
    pub socket_path: PathBuf,
    pub config: Config,
    pub provider_config: Option<ProviderConfig>,
    pub resilience: Resilience,
    pub catalog: Vec<ModelInfo>,
    pub store: SessionStore,
    pub agents: Vec<AgentDef>,
    pub active_agent: usize,
    pub compaction: CompactionIndex,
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
    /// Whether `myriad web` attached to a running `myriadd` agent daemon.
    pub daemon_attached: bool,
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
        let playbook = PlaybookStore::open(workspace.join(".myriad/playbook.jsonl"))
            .unwrap_or_else(|_| PlaybookStore::in_memory());
        let store = SessionStore::for_workspace(&workspace);
        let agents = discover_primary_agents(&workspace);
        let config = Config::load_default().unwrap_or_default();
        let (cancel_tx, _) = watch::channel(0u64);
        let snapshot = OrchSnapshot::of(orchestrator.as_ref());
        Self {
            workspace,
            socket_path,
            config,
            provider_config,
            resilience,
            catalog: Vec::new(),
            store,
            agents,
            active_agent: 0,
            orchestrator: Arc::new(Mutex::new(orchestrator)),
            orch_snapshot: Arc::new(std::sync::Mutex::new(snapshot)),
            swarm_monitor: Arc::new(std::sync::Mutex::new(None)),
            cancel_tx,
            daemon_attached: false,
            compaction: CompactionIndex::new(),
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
    }
}

/// UI-facing snapshot of the orchestrator, readable without its lock.
#[derive(Debug, Clone, Serialize)]
pub struct OrchSnapshot {
    pub configured: bool,
    pub orch_enabled: bool,
    pub mode: String,
    pub planner: String,
    pub executor: String,
    pub steps: usize,
    pub max_steps: usize,
    pub max_consecutive_failures: usize,
    pub model: String,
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
            executor: "-".into(),
            steps: 0,
            max_steps: 0,
            max_consecutive_failures: 0,
            model: "-".into(),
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
        Self {
            configured: true,
            orch_enabled: orchestrator.is_enabled(),
            mode: orchestrator.mode().to_string(),
            planner: orchestrator.planner_slot().display_label(),
            executor: orchestrator.executor_slot().display_label(),
            steps: orchestrator.steps(),
            max_steps: orchestrator.guardrails().max_steps,
            max_consecutive_failures: orchestrator.guardrails().max_consecutive_failures,
            model: agent.model().to_string(),
            session_id: agent.session_id().to_string(),
            session_title: summary.title,
            messages: agent.history().len(),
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
    loop {
        let (stream, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = handle_connection(stream, state).await;
        });
    }
}

async fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<WebState>>) -> anyhow::Result<()> {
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
