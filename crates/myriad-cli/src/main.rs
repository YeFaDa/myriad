//! Unified command-line entry point for Myriad.

use std::io::Write;
use std::sync::Arc;

use anyhow::Context;
use myriad_core::agent::{Agent, AgentEvent};
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::optimizer::{FrictionKind, OrchestratorMetrics, PromptFrictionLog};
use myriad_core::orchestrator::{
    Guardrails, Mode, ModelSlot, ModelSpec, Orchestrator, SavedOrchConfig,
};
use myriad_core::prompt::{
    AgentDef, SystemPrompt, discover_primary_agents, discover_project_rules,
};
use myriad_core::session::{SessionStore, SessionTree};
use myriad_core::stream::{
    TurnEvent, attach_subagent_transcripts, session_to_transcript, stop_reason_label,
};
use myriad_core::subagent::{
    BackgroundEventNotifier, BackgroundNotifier, BackgroundSubagentEvent,
    BackgroundSubagentNotification, SubagentModelResolver, SubagentTool,
};
use myriad_swarm::{
    SwarmMode, SwarmMonitor, SwarmTool, WorkerModelResolver, build_swarm_directive,
};
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::Provider;
use tokio::io::{AsyncBufReadExt, BufReader};

type UiEventSender = std::sync::mpsc::Sender<myriad_tui::UiEvent>;

struct UiSendFailed;

trait UiEventSenderExt {
    fn try_send(&self, event: myriad_tui::UiEvent) -> Result<(), UiSendFailed>;
}

impl UiEventSenderExt for UiEventSender {
    fn try_send(&self, event: myriad_tui::UiEvent) -> Result<(), UiSendFailed> {
        self.send(event).map_err(|_| UiSendFailed)
    }
}

const USAGE: &str = "\
myriad - native high-performance Coding & Cyber swarm agent

Usage:
  myriad [--workspace <dir>] [--resume [id]] [--standalone]
                                          Launch the interactive TUI (auto-starts myriadd).
                                          Defaults to the current directory.
  myriad web [--workspace <dir>] [--port 4848] [--no-open] [--standalone]
                                          Launch the local Web Hub and open it in your browser.
                                          Web and REPL use scratch unless --workspace is specified.
  myriad daemon [status|start|stop|restart|logs]
                                          Inspect or manage the background agent daemon (`myriadd`).
  myriad auth set <provider>     Save an API key in the AES-256-GCM encrypted vault.
  myriad auth list|remove <p>    List or remove stored encrypted provider keys.
  myriad tui [--resume [id]] [--standalone]
                                          Launch the interactive TUI explicitly.
  myriad repl                    Launch the plain-text REPL (for scripts/pipes).
  myriad models [--json]         Fetch live model catalog from the configured provider.
                [--provider P]
  myriad [--help | --version]

TUI keys:
  tab            switch primary agent (build <-> .myriad/agents/*.md)
  shift+tab      toggle Plan (read-only) <-> Execute
  ctrl+r         open session picker (/resume)
  ctrl+m         open interactive model picker
  ctrl+b / F2    toggle the swarm rail      ctrl+o   verbose tool output and diffs
  F1             help                       esc x2   interrupt active turn
  j/k \u{00b7} \u{21b5}       select a task \u{00b7} inspect    s/p/m    steer \u{00b7} pause \u{00b7} model
  v / x / n      verify+merge \u{00b7} kill \u{00b7} new task   ctrl+c (\u{00d7}2) quit

Commands inside Chat / REPL:
  /resume [id]           Browse or switch saved workspace sessions (Ctrl+R).
  /new                   Start a fresh session.
  /fork [turn]           Clone conversation up to a turn into a new session.
  /revert [turn]         Rewind conversation & restore workspace files.
  /unrevert              Restore the most recent /revert.
  /rename <title>        Rename the active session.
  /agent [name]          List or switch primary agent prompts (Tab cycles).
  /plan <goal>           Enter Plan mode (read-only) and investigate the goal.
  /execute               Approve the plan and switch to Execute mode.
  /orch [on|off|status|planner|executor|models|<goal>]  Vertical dual-model orchestrator.
  /mode                  Show the current mode and guardrail counters.
  /models                Fetch and list models from the active provider.
  /model <id>            Hot-swap model (auto-routes protocol & endpoint via catalog).
  /swarm <goal>          Launch parallel worktree swarm (read-only scouts in Plan mode).
  /swarm-audit <goal>    Authorized security Hunt -> Refute -> Verify swarm.
  /refine-prompt         Propose evidence-backed prompt refinements.
  /compact               Show reversible hierarchical compaction status.
  /clear                 Reset the conversation (old branches stay on disk).
  /login <p> <key>       Save an encrypted provider key and start the session.
  /subagents             List child subagent sessions of the current session.
  /subagent <id> [task]  Inspect a child or continue it in the background.
  /back                  Return from a viewed subagent to the parent session.
  /help                  Show this help.
  /exit, /quit           Leave the session.

The daemon binary is `myriadd`.
";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("myriad {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return Ok(());
        }
        None | Some("--resume") | Some("--standalone") | Some("--no-daemon")
        | Some("--workspace") | Some("-w") => {
            let resume = parse_resume_arg(&args);
            let standalone = has_standalone_flag(&args);
            let workspace = parse_workspace_arg(&args)?;
            return cmd_tui(resume, standalone, workspace).await;
        }
        Some("tui") => {
            let resume = parse_resume_arg(&args[1..]);
            let standalone = has_standalone_flag(&args[1..]);
            let workspace = parse_workspace_arg(&args[1..])?;
            return cmd_tui(resume, standalone, workspace).await;
        }
        Some("web") => {
            return cmd_web(&args[1..]).await;
        }
        Some("daemon") => {
            return cmd_daemon(&args[1..]);
        }
        Some("auth") => {
            return cmd_auth(&args[1..]);
        }
        Some("repl") => {
            return repl(parse_workspace_arg(&args[1..])?).await;
        }
        Some("models") => {
            return cmd_models(&args[1..]).await;
        }
        Some(other) => {
            eprintln!("myriad: unknown argument `{other}`");
            eprintln!("try `myriad --help`");
            std::process::exit(2);
        }
    }
}

/// Resolve the tool workspace and the workspace recorded in session metadata.
///
/// TUI supplies the launch directory by default (including `~`, which is
/// treated like any other workspace). Unscoped Web/REPL sessions run in a
/// temporary `/tmp` scratch directory with `session_workspace = None`.
fn resolve_workspace(
    explicit: Option<std::path::PathBuf>,
) -> (std::path::PathBuf, Option<std::path::PathBuf>) {
    match explicit {
        Some(path) => {
            let path = expand_home_path(path);
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            (canonical.clone(), Some(canonical))
        }
        None => (myriad_core::session::ephemeral_workspace(), None),
    }
}

fn expand_home_path(path: std::path::PathBuf) -> std::path::PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| (raw == "~").then_some(""))
    else {
        return path;
    };
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .map(|home| home.join(rest))
        .unwrap_or(path)
}

/// Parse `--workspace <dir>` (also `-w`) from CLI arguments.
fn parse_workspace_arg(args: &[String]) -> anyhow::Result<Option<std::path::PathBuf>> {
    let mut idx = 0;
    while idx < args.len() {
        if args[idx] == "--workspace" || args[idx] == "-w" {
            let value = args
                .get(idx + 1)
                .ok_or_else(|| anyhow::anyhow!("`--workspace` requires a directory"))?;
            return Ok(Some(std::path::PathBuf::from(value)));
        }
        idx += 1;
    }
    Ok(None)
}

/// Build the default [`Orchestrator`] with core tools + built-in [`SubagentTool`].
fn build_session(
    config: &Config,
    cwd: &std::path::Path,
    store: &SessionStore,
    session_workspace: Option<&std::path::Path>,
    shared_catalog: Arc<std::sync::Mutex<Vec<myriad_wire::ModelInfo>>>,
    background_notifier: Option<BackgroundNotifier>,
    background_event_notifier: Option<BackgroundEventNotifier>,
) -> anyhow::Result<(
    String,
    myriad_core::config::ProviderConfig,
    myriad_wire::resilience::Resilience,
    Orchestrator,
    std::path::PathBuf,
    SwarmMonitor,
)> {
    let config_path = Config::default_path();
    let (provider_name, provider_config) = config.selected_provider_or_preset()?;
    let resilience = config.limits.resilience();
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let mut ctx = ToolContext::new(cwd).with_hooks(config.hooks.hooks());
    if let Some(policy) = config.sandbox.policy(cwd)? {
        ctx = ctx.with_sandbox(policy);
    }
    let profile_dirs = vec![
        cwd.join("profiles"),
        config_path
            .parent()
            .map(|dir| dir.join("profiles"))
            .unwrap_or_default(),
    ];
    let tools = ToolRegistry::core();

    let mut system_prompt = SystemPrompt::new();
    if let Some(profile) = &config.agent.profile {
        match myriad_core::prompt::load_profile_from(&profile_dirs, profile) {
            Ok(instructions) => system_prompt = system_prompt.role(profile.clone(), instructions),
            Err(error) => eprintln!("warning: {error}"),
        }
    }
    if let Some(rules) = discover_project_rules(cwd) {
        system_prompt = system_prompt.project_rules(rules);
    }
    let session = store.new_session_in(session_workspace)?;
    let session_path = session
        .path()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let scratch_dir = if myriad_core::agent::is_ephemeral_workspace(cwd) {
        cwd.to_path_buf()
    } else {
        myriad_core::agent::scratch_root_for(session.id())
    };
    for line in myriad_core::prompt::workspace_context_lines(
        cwd,
        session_workspace,
        Some(&scratch_dir),
    ) {
        system_prompt = system_prompt.dynamic(line);
    }

    let mut options = myriad_core::agent::AgentOptions::new(&model);
    options.memory = config.memory;
    options.system = system_prompt.render();
    options.max_tokens = config.agent.max_tokens;
    options.temperature = config.agent.temperature;
    options.max_tool_rounds = config.agent.max_tool_rounds.filter(|&r| r > 0);
    // Seed the catalog (shared live catalog first, then on-disk cache) so
    // context-limit folding and effort ladders work from turn 1.
    let initial_catalog = {
        let live = shared_catalog.lock().unwrap().clone();
        if live.is_empty() {
            provider_config.cached_models()
        } else {
            live
        }
    };
    if options.reasoning_effort.is_none() {
        options.reasoning_effort = initial_catalog
            .iter()
            .find(|m| m.id == model)
            .and_then(myriad_wire::ModelInfo::default_reasoning_effort)
            .or_else(|| myriad_wire::ModelInfo::new(&model).default_reasoning_effort());
    }
    let (provider, _, _) =
        provider_config.build_for_model(&model, &initial_catalog, resilience.clone())?;
    let provider: Arc<dyn Provider> = Arc::from(provider);
    let agent = Agent::new(provider.clone(), tools, ctx, options).with_session(session);
    let saved_orch = SavedOrchConfig::load_default();
    let mut orchestrator = Orchestrator::new(agent, Guardrails::default())
        .with_enabled(saved_orch.enabled)
        .with_provider_name(provider_name.clone());

    let planner_slot = saved_orch
        .planner
        .as_ref()
        .and_then(|spec| {
            resolve_model_slot(
                config,
                &provider_config,
                &initial_catalog,
                &resilience,
                spec,
            )
            .ok()
        })
        .unwrap_or_else(|| orchestrator.planner_slot().clone());
    let executor_slot = saved_orch
        .executor
        .as_ref()
        .and_then(|spec| {
            resolve_model_slot(
                config,
                &provider_config,
                &initial_catalog,
                &resilience,
                spec,
            )
            .ok()
        })
        .unwrap_or_else(|| orchestrator.executor_slot().clone());
    orchestrator = orchestrator.with_roles(planner_slot, executor_slot);
    if !orchestrator.is_enabled()
        && let Some(spec) = saved_orch.model.as_ref()
        && let Ok(slot) = resolve_model_slot(
            config,
            &provider_config,
            &initial_catalog,
            &resilience,
            spec,
        )
    {
        orchestrator.set_active_slot(slot);
    }
    apply_catalog_limits_for_active(
        &mut orchestrator,
        config,
        &provider_config,
        &initial_catalog,
    );
    let _ = orchestrator.sync_session_meta(None, None);

    let resolver_cfg = config.clone();
    let resolver_pcfg = provider_config.clone();
    let resolver_res = resilience.clone();
    let resolver_cat = Arc::clone(&shared_catalog);
    let subagent_resolver: SubagentModelResolver = Arc::new(move |spec: &ModelSpec| {
        let cat = resolver_cat.lock().unwrap().clone();
        resolve_model_slot(&resolver_cfg, &resolver_pcfg, &cat, &resolver_res, spec)
    });
    let mut subagent_tool = SubagentTool::new(Arc::clone(&provider), &model, profile_dirs.clone())
        .with_sessions(store.clone())
        .with_active_slot(orchestrator.active_slot())
        .with_model_resolver(subagent_resolver)
        .with_plan_mode(orchestrator.plan_mode_flag());
    if let Some(notifier) = background_notifier {
        subagent_tool = subagent_tool.with_background_notifier(notifier);
    }
    if let Some(notifier) = background_event_notifier {
        subagent_tool = subagent_tool.with_background_event_notifier(notifier);
    }
    orchestrator
        .agent_mut()
        .tools_mut()
        .insert_or_replace(Box::new(subagent_tool));

    let resolver_cfg = config.clone();
    let resolver_pcfg = provider_config.clone();
    let resolver_res = resilience.clone();
    let resolver_cat = Arc::clone(&shared_catalog);
    let worker_resolver: WorkerModelResolver = Arc::new(move |spec: &ModelSpec| {
        let cat = resolver_cat.lock().unwrap().clone();
        resolve_model_slot(&resolver_cfg, &resolver_pcfg, &cat, &resolver_res, spec)
    });

    let swarm_tool = SwarmTool::new(
        cwd,
        provider,
        &model,
        profile_dirs,
        orchestrator.plan_mode_flag(),
    )?
    .with_model_resolver(worker_resolver)
    .with_active_slot(orchestrator.active_slot());
    let swarm_monitor = swarm_tool.monitor();
    orchestrator
        .agent_mut()
        .tools_mut()
        .push(Box::new(swarm_tool));

    Ok((
        provider_name.to_string(),
        provider_config.clone(),
        resilience,
        orchestrator,
        session_path,
        swarm_monitor,
    ))
}

fn apply_catalog_limits_for_active(
    orch: &mut Orchestrator,
    config: &Config,
    base_pcfg: &ProviderConfig,
    base_catalog: &[myriad_wire::ModelInfo],
) {
    config.apply_catalog(orch, Some(base_pcfg), base_catalog);
}

fn resolve_model_slot(
    config: &Config,
    base_pcfg: &ProviderConfig,
    catalog: &[myriad_wire::ModelInfo],
    resilience: &myriad_wire::resilience::Resilience,
    raw: &ModelSpec,
) -> anyhow::Result<ModelSlot> {
    config.resolve_slot(Some(base_pcfg), catalog, resilience, raw)
}

fn orch_mode_label(orch: &Orchestrator) -> String {
    orch.mode().to_string()
}

fn orch_summary_label(orch: &Orchestrator) -> Option<String> {
    orch.is_enabled().then(|| {
        format!(
            "Plan: {} | Exec: {}",
            orch.planner_slot().display_label(),
            orch.executor_slot().display_label()
        )
    })
}

fn render_agent_system(
    agent_def: &AgentDef,
    config: &Config,
    cwd: &std::path::Path,
    session_workspace: Option<&std::path::Path>,
    scratch_dir: Option<&std::path::Path>,
) -> String {
    let config_path = Config::default_path();
    let profile_dirs = vec![
        cwd.join("profiles"),
        config_path
            .parent()
            .map(|dir| dir.join("profiles"))
            .unwrap_or_default(),
    ];
    let mut system_prompt = SystemPrompt::new().base(&agent_def.prompt);
    if let Some(profile) = &config.agent.profile
        && let Ok(instructions) = myriad_core::prompt::load_profile_from(&profile_dirs, profile)
    {
        system_prompt = system_prompt.role(profile.clone(), instructions);
    }
    if let Some(rules) = discover_project_rules(cwd) {
        system_prompt = system_prompt.project_rules(rules);
    }
    for line in myriad_core::prompt::workspace_context_lines(cwd, session_workspace, scratch_dir) {
        system_prompt = system_prompt.dynamic(line);
    }
    system_prompt.render()
}

/// Owns the live session and turns submitted lines into UI events.
///
/// The TUI never blocks on a turn: it pushes a line here and renders the
/// [`TurnEvent`]s that stream back, so tokens, tool calls and diffs appear
/// while the model is still working.
struct Driver {
    config: Config,
    cwd: std::path::PathBuf,
    session_workspace: Option<std::path::PathBuf>,
    store: SessionStore,
    projects: myriad_core::ProjectStore,
    agents: Vec<AgentDef>,
    active_agent: usize,
    session: Option<(
        String,
        myriad_core::config::ProviderConfig,
        myriad_wire::resilience::Resilience,
        Orchestrator,
    )>,
    catalog: Arc<std::sync::Mutex<Vec<myriad_wire::ModelInfo>>>,
    /// Subagent session currently being viewed read-only in the TUI (the
    /// live orchestrator session always remains the parent's).
    viewing_subagent: Option<String>,
    swarm_monitor: Arc<std::sync::Mutex<Option<SwarmMonitor>>>,
    metrics: OrchestratorMetrics,
    friction: PromptFrictionLog,
    background_notifier: Option<BackgroundNotifier>,
    background_event_notifier: Option<BackgroundEventNotifier>,
}

enum BackgroundWake {
    Command(myriad_tui::SessionCommand),
    Subagent(BackgroundSubagentNotification),
}

impl Driver {
    fn new(
        config: Config,
        cwd: std::path::PathBuf,
        session_workspace: Option<std::path::PathBuf>,
        store: SessionStore,
        background_notifier: Option<BackgroundNotifier>,
        background_event_notifier: Option<BackgroundEventNotifier>,
    ) -> Self {
        let agents = discover_primary_agents(&cwd);
        let catalog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (session, monitor) = match build_session(
            &config,
            &cwd,
            &store,
            session_workspace.as_deref(),
            Arc::clone(&catalog),
            background_notifier.clone(),
            background_event_notifier.clone(),
        ) {
            Ok((name, pcfg, resilience, orch, _path, mon)) => {
                (Some((name, pcfg, resilience, orch)), Some(mon))
            }
            Err(_) => (None, None),
        };
        Self {
            config,
            cwd: cwd.clone(),
            session_workspace,
            store,
            projects: myriad_core::ProjectStore::global(),
            agents,
            active_agent: 0,
            session,
            catalog,
            viewing_subagent: None,
            swarm_monitor: Arc::new(std::sync::Mutex::new(monitor)),
            metrics: OrchestratorMetrics::default(),
            friction: PromptFrictionLog::new(),
            background_notifier,
            background_event_notifier,
        }
    }

    fn agent_names(&self) -> Vec<String> {
        self.agents.iter().map(|a| a.name.clone()).collect()
    }

    fn active_agent_name(&self) -> String {
        self.agents
            .get(self.active_agent)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| "build".into())
    }

    /// Background live catalog refresh (startup, after /login, picker reopen):
    /// every open of Myriad re-fetches the gateway's model list so effort
    /// ladders are always the gateway's current word, with `cached_models`
    /// covering the window before the fetch lands.
    fn spawn_catalog_refresh(&self, events: &UiEventSender) {
        let Some((_, pcfg, resilience, _)) = &self.session else {
            return;
        };
        let pcfg = pcfg.clone();
        let resilience = resilience.clone();
        let events_bg = events.clone();
        let catalog_bg = Arc::clone(&self.catalog);
        tokio::spawn(async move {
            if let Ok(models) = pcfg.fetch_models(&resilience).await {
                let limits = models
                    .iter()
                    .filter_map(|m| m.context_limit.map(|l| (m.id.clone(), l)))
                    .collect();
                *catalog_bg.lock().unwrap() = models.clone();
                let _ = events_bg.try_send(myriad_tui::UiEvent::Catalog { models });
                let _ = events_bg.try_send(myriad_tui::UiEvent::ContextLimits { limits });
            }
        });
    }

    async fn run(
        mut self,
        mut lines: tokio::sync::mpsc::Receiver<myriad_tui::SessionCommand>,
        mut background: tokio::sync::mpsc::UnboundedReceiver<BackgroundSubagentNotification>,
        events: UiEventSender,
        mut cancel: tokio::sync::watch::Receiver<u64>,
    ) {
        self.announce(&events);
        if let Some((_, pcfg, _, _)) = &self.session {
            let cached = pcfg.cached_models();
            if !cached.is_empty() {
                let limits = cached
                    .iter()
                    .filter_map(|m| m.context_limit.map(|l| (m.id.clone(), l)))
                    .collect();
                *self.catalog.lock().unwrap() = cached.clone();
                let _ = events.try_send(myriad_tui::UiEvent::Catalog { models: cached });
                let _ = events.try_send(myriad_tui::UiEvent::ContextLimits { limits });
            }
        }
        self.spawn_catalog_refresh(&events);
        {
            let monitor_ref = Arc::clone(&self.swarm_monitor);
            let events_bg = events.clone();
            tokio::spawn(async move {
                let mut last: Option<myriad_swarm::SwarmSnapshot> = None;
                let mut ticker = tokio::time::interval(std::time::Duration::from_millis(300));
                loop {
                    ticker.tick().await;
                    let mon = monitor_ref.lock().unwrap().clone();
                    if let Some(mon) = mon {
                        let snap = mon.snapshot();
                        if (!snap.workers.is_empty() || !snap.board.is_empty())
                            && last.as_ref() != Some(&snap)
                        {
                            last = Some(snap.clone());
                            if events_bg
                                .send(myriad_tui::UiEvent::SwarmSnapshot(snap))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            });
        }
        loop {
            let action = tokio::select! {
                command = lines.recv() => command.map(BackgroundWake::Command),
                notification = background.recv() => {
                    notification.map(BackgroundWake::Subagent)
                }
                else => None,
            };
            let Some(action) = action else {
                break;
            };
            match action {
                BackgroundWake::Command(myriad_tui::SessionCommand::Line(line)) => {
                    self.handle(&line, &events, &mut cancel).await;
                }
                BackgroundWake::Command(myriad_tui::SessionCommand::Model {
                    role,
                    model,
                    effort,
                }) => {
                    let effort = effort.as_deref().unwrap_or("auto");
                    let line = match role.as_deref() {
                        Some(role) => format!("/orch {role} {model} {effort}"),
                        None => format!("/model {model} {effort}"),
                    };
                    self.handle(line.trim_end(), &events, &mut cancel).await;
                }
                BackgroundWake::Subagent(notification) => {
                    self.handle_background_completion(notification, &events, &mut cancel)
                        .await;
                }
            }
            let _ = events.try_send(myriad_tui::UiEvent::Status {
                mode: None,
                model: None,
                effort: None,
                provider: None,
                busy: Some(false),
            });
        }
    }

    async fn handle_background_completion(
        &mut self,
        notification: BackgroundSubagentNotification,
        events: &UiEventSender,
        cancel: &mut tokio::sync::watch::Receiver<u64>,
    ) {
        let Some((_, _, _, orch)) = self.session.as_ref() else {
            return;
        };
        let current = orch.agent().session_id().to_string();
        if notification.parent_session != current {
            notice(
                events,
                myriad_tui::NoticeLevel::Info,
                format!(
                    "background subagent {} finished for session {}",
                    notification.subagent_id, notification.parent_session
                ),
            );
            return;
        }
        let status = if notification.result.is_ok() {
            "finished"
        } else {
            "failed"
        };
        notice(
            events,
            if status == "finished" {
                myriad_tui::NoticeLevel::Info
            } else {
                myriad_tui::NoticeLevel::Warn
            },
            format!(
                "background subagent {} {status}; waking parent agent",
                notification.subagent_id
            ),
        );
        let prompt = notification.parent_prompt();
        self.handle(&prompt, events, cancel).await;
    }

    fn announce(&self, events: &UiEventSender) {
        match &self.session {
            Some((provider, _, _, orch)) => {
                let _ = events.try_send(myriad_tui::UiEvent::Status {
                    mode: Some(orch_mode_label(orch)),
                    model: Some(orch.agent().model().to_string()),
                    effort: Some(orch.agent().reasoning_effort().map(str::to_string)),
                    provider: Some(provider.clone()),
                    busy: Some(false),
                });
                let _ = events.try_send(myriad_tui::UiEvent::OrchSummary(orch_summary_label(orch)));
                let _ = events.try_send(myriad_tui::UiEvent::OrchSlots {
                    planner: orch.planner_slot().model.clone(),
                    planner_effort: orch.planner_slot().reasoning_effort.clone(),
                    executor: orch.executor_slot().model.clone(),
                    executor_effort: orch.executor_slot().reasoning_effort.clone(),
                });
                let _ = events.try_send(myriad_tui::UiEvent::Agent {
                    name: self.active_agent_name(),
                    agents: self.agent_names(),
                });
                let _ = events.try_send(myriad_tui::UiEvent::Sessions(
                    self.store
                        .list_for_workspace(self.session_workspace.as_deref())
                        .unwrap_or_default(),
                ));
                let _ = events.try_send(myriad_tui::UiEvent::Turns {
                    mode: None,
                    turns: orch.agent().session().user_turns(),
                });
            }
            None => notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                "no API key stored yet \u{2014} /login opencode-go <key> (or deepseek / anthropic) saves it encrypted and starts the session",
            ),
        }
    }

    fn attach_fresh_swarm_tool(&mut self) -> anyhow::Result<()> {
        let Some((_, pcfg, resilience, orch)) = self.session.as_mut() else {
            return Ok(());
        };
        let config_path = Config::default_path();
        let profile_dirs = vec![
            self.cwd.join("profiles"),
            config_path
                .parent()
                .map(|dir| dir.join("profiles"))
                .unwrap_or_default(),
        ];
        let resolver_cfg = self.config.clone();
        let resolver_pcfg = pcfg.clone();
        let resolver_res = resilience.clone();
        let resolver_cat = Arc::clone(&self.catalog);
        let worker_resolver: WorkerModelResolver = Arc::new(move |spec: &ModelSpec| {
            let cat = resolver_cat.lock().unwrap().clone();
            resolve_model_slot(&resolver_cfg, &resolver_pcfg, &cat, &resolver_res, spec)
        });
        let provider = Arc::clone(orch.agent().provider());
        let model = orch.agent().model().to_string();
        let swarm_tool = SwarmTool::new(
            &self.cwd,
            provider,
            &model,
            profile_dirs,
            orch.plan_mode_flag(),
        )?
        .with_model_resolver(worker_resolver)
        .with_active_slot(orch.active_slot());
        let monitor = swarm_tool.monitor();
        orch.agent_mut()
            .tools_mut()
            .insert_or_replace(Box::new(swarm_tool));
        *self.swarm_monitor.lock().unwrap() = Some(monitor);
        Ok(())
    }

    fn resolve_session_query(&self, query: &str) -> anyhow::Result<String> {
        let q = query.trim();
        let list = self
            .store
            .list_for_workspace(self.session_workspace.as_deref())?;
        if let Some(exact) = list.iter().find(|s| s.id == q) {
            return Ok(exact.id.clone());
        }
        let lower = q.to_lowercase();
        let matches: Vec<_> = list
            .iter()
            .filter(|s| {
                s.id.to_lowercase().starts_with(&lower) || s.title.to_lowercase().contains(&lower)
            })
            .collect();
        match matches.as_slice() {
            [only] => Ok(only.id.clone()),
            [] => anyhow::bail!("no saved session matching `{q}`"),
            many => anyhow::bail!(
                "ambiguous session `{q}` ({} matches: {})",
                many.len(),
                many.iter()
                    .take(4)
                    .map(|s| s.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    fn restore_session(
        &mut self,
        tree: SessionTree,
    ) -> Option<(String, String, Vec<myriad_core::stream::TranscriptItem>)> {
        self.viewing_subagent = None;
        let meta = tree.meta().clone();
        let id = tree.id().to_string();
        let title = tree.summary().title;

        if let Some(agent_name) = meta.agent.as_deref()
            && let Some(idx) = self
                .agents
                .iter()
                .position(|a| a.name.eq_ignore_ascii_case(agent_name))
        {
            self.active_agent = idx;
        }
        let active_def = self.agents.get(self.active_agent).cloned();
        let scratch_dir = self
            .session
            .as_ref()
            .and_then(|(_, _, _, orch)| orch.agent().scratch_dir().map(std::path::Path::to_path_buf));
        let rendered_system = active_def.as_ref().map(|def| {
            render_agent_system(
                def,
                &self.config,
                &self.cwd,
                self.session_workspace.as_deref(),
                scratch_dir.as_deref(),
            )
        });

        let cat_snap = {
            let live = self.catalog.lock().unwrap().clone();
            if live.is_empty() {
                self.session
                    .as_ref()
                    .map(|(_, pcfg, _, _)| pcfg.cached_models())
                    .unwrap_or_default()
            } else {
                live
            }
        };
        let planner_slot = meta.planner.as_ref().and_then(|spec| {
            let (_, pcfg, res, _) = self.session.as_ref()?;
            resolve_model_slot(&self.config, pcfg, &cat_snap, res, spec).ok()
        });
        let executor_slot = meta.executor.as_ref().and_then(|spec| {
            let (_, pcfg, res, _) = self.session.as_ref()?;
            resolve_model_slot(&self.config, pcfg, &cat_snap, res, spec).ok()
        });
        let single_slot = meta.model.as_ref().and_then(|spec| {
            let (_, pcfg, res, _) = self.session.as_ref()?;
            resolve_model_slot(&self.config, pcfg, &cat_snap, res, spec).ok()
        });

        let (_, pcfg, _, orch) = self.session.as_mut()?;
        if let Some(sys) = rendered_system {
            orch.agent_mut().set_system(sys);
        }
        orch.replace_session(tree);
        if let Some(slot) = planner_slot {
            orch.set_planner(slot);
        }
        if let Some(slot) = executor_slot {
            orch.set_executor(slot);
        }
        if !orch.is_enabled()
            && let Some(slot) = single_slot
        {
            orch.set_active_slot(slot);
        }
        apply_catalog_limits_for_active(orch, &self.config, pcfg, &cat_snap);
        let mut items = session_to_transcript(orch.agent().session());
        attach_subagent_transcripts(&mut items, &self.store, orch.agent().session_id());
        Some((id, title, items))
    }

    fn resolve_user_path(&self, raw: &str) -> std::path::PathBuf {
        let expanded = expand_home_path(std::path::PathBuf::from(raw.trim()));
        if expanded.is_absolute() {
            expanded
        } else if let Some(ws) = &self.session_workspace {
            ws.join(expanded)
        } else if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
            home.join(expanded)
        } else {
            self.cwd.join(expanded)
        }
    }

    fn switch_workspace(
        &mut self,
        target: Option<std::path::PathBuf>,
        register_project: bool,
        events: &UiEventSender,
    ) {
        let (next_cwd, next_bound) = match target {
            Some(dir) => {
                if !dir.is_dir() {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Error,
                        format!("directory does not exist: {}", dir.display()),
                    );
                    return;
                }
                let canonical = dir.canonicalize().unwrap_or(dir);
                if register_project {
                    let _ = self.projects.add(&canonical, None);
                }
                (canonical.clone(), Some(canonical))
            }
            None => (myriad_core::session::ephemeral_workspace(), None),
        };
        self.session_workspace = next_bound.clone();
        self.cwd = next_cwd.clone();

        let prev_agent = self.active_agent_name();
        self.agents = discover_primary_agents(&self.cwd);
        self.active_agent = self
            .agents
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(&prev_agent))
            .unwrap_or(0);
        let active_agent = self.active_agent_name();
        let scratch_dir = self.session.as_ref().map(|(_, _, _, orch)| {
            if myriad_core::agent::is_ephemeral_workspace(&self.cwd) {
                self.cwd.clone()
            } else {
                myriad_core::agent::scratch_root_for(orch.agent().session_id())
            }
        });
        let active_sys = self.agents.get(self.active_agent).map(|def| {
            render_agent_system(
                def,
                &self.config,
                &self.cwd,
                self.session_workspace.as_deref(),
                scratch_dir.as_deref(),
            )
        });

        let mut loaded_tree: Option<SessionTree> = None;
        if let Some((_, _, _, orch)) = self.session.as_mut() {
            orch.agent_mut().set_workspace(&self.cwd);
            if let Some(sys) = active_sys {
                orch.agent_mut().set_system(sys);
            }
            if orch.agent().session().is_empty() {
                let ws_str = next_bound.as_ref().map(|p| p.display().to_string());
                let _ = orch
                    .agent_mut()
                    .session_mut()
                    .update_meta(|m| m.workspace = ws_str.clone());
                let _ = orch.sync_session_meta(Some(&active_agent), None);
            } else if let Ok(tree) = self.store.new_session_in(self.session_workspace.as_deref()) {
                loaded_tree = Some(tree);
            }
        }
        if let Some(tree) = loaded_tree {
            self.load_session(tree, events);
        }
        let _ = self.attach_fresh_swarm_tool();

        let _ = events.try_send(myriad_tui::UiEvent::Workspace {
            path: self
                .session_workspace
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            bound: self.session_workspace.is_some(),
            projects: self.projects.list().unwrap_or_default(),
        });
        let _ = events.try_send(myriad_tui::UiEvent::Agent {
            name: active_agent,
            agents: self.agent_names(),
        });
        let _ = events.try_send(myriad_tui::UiEvent::Sessions(
            self.store
                .list_for_workspace(self.session_workspace.as_deref())
                .unwrap_or_default(),
        ));
        let label = self
            .session_workspace
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "standalone (no workspace)".into());
        notice(
            events,
            myriad_tui::NoticeLevel::Info,
            format!("workspace → {label}"),
        );
    }

    fn load_session(&mut self, tree: SessionTree, events: &UiEventSender) {
        let Some((id, title, items)) = self.restore_session(tree) else {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                "no provider configured — /login <provider> <key>",
            );
            return;
        };

        if let Err(error) = self.attach_fresh_swarm_tool() {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                format!("swarm rebind warning: {error}"),
            );
        }
        send_ui_reliable(
            events,
            myriad_tui::UiEvent::SessionLoaded {
                id,
                title,
                items,
                parent_id: None,
            },
        );
        self.announce(events);
    }

    async fn login(&mut self, rest: &str, events: &UiEventSender) {
        let mut parts = rest.split_whitespace();
        let (Some(provider_name), Some(key)) = (parts.next(), parts.next()) else {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                "usage: /login <opencode-go|deepseek|anthropic> <api_key>",
            );
            return;
        };
        if let Err(error) = myriad_core::CredentialVault::open_default().set(provider_name, key) {
            notice(
                events,
                myriad_tui::NoticeLevel::Error,
                format!("vault error: {error}"),
            );
            return;
        }
        let mut active_config = self.config.clone();
        active_config.agent.provider = Some(provider_name.to_string());
        match build_session(
            &active_config,
            &self.cwd,
            &self.store,
            self.session_workspace.as_deref(),
            Arc::clone(&self.catalog),
            self.background_notifier.clone(),
            self.background_event_notifier.clone(),
        ) {
            Ok((name, pcfg, resilience, orch, _path, mon)) => {
                let model = orch.agent().model().to_string();
                self.config = active_config;
                self.session = Some((name, pcfg, resilience, orch));
                self.viewing_subagent = None;
                self.spawn_catalog_refresh(events);
                *self.swarm_monitor.lock().unwrap() = Some(mon);
                self.announce(events);
                notice(
                    events,
                    myriad_tui::NoticeLevel::Info,
                    format!("saved encrypted key for `{provider_name}` and activated `{model}`"),
                );
            }
            Err(error) => notice(
                events,
                myriad_tui::NoticeLevel::Error,
                format!("key saved, but session init failed: {error}"),
            ),
        }
    }

    async fn handle(
        &mut self,
        line: &str,
        events: &UiEventSender,
        cancel: &mut tokio::sync::watch::Receiver<u64>,
    ) {
        let input = line.trim();
        if input.is_empty() {
            return;
        }
        if input == "/agent" || input.starts_with("/agent ") {
            let arg = input.strip_prefix("/agent").unwrap_or("").trim();
            if arg.is_empty() {
                let list = self
                    .agents
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let mark = if i == self.active_agent { "*" } else { " " };
                        let desc = if a.description.is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", a.description)
                        };
                        let src = a
                            .source
                            .as_ref()
                            .map(|p| format!(" ({})", p.display()))
                            .unwrap_or_default();
                        format!("  {mark} {}{desc}{src}", a.name)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                notice(
                    events,
                    myriad_tui::NoticeLevel::Info,
                    format!("primary agents (Tab to cycle):\n{list}"),
                );
                return;
            }
            let target_idx = if arg == "--next" {
                if self.agents.len() <= 1 {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "only 1 primary agent (`build`) loaded — add `.myriad/agents/*.md` or `~/.config/myriad/agents/*.md` to A/B switch with Tab",
                    );
                    return;
                }
                (self.active_agent + 1) % self.agents.len()
            } else {
                match self
                    .agents
                    .iter()
                    .position(|a| a.name.eq_ignore_ascii_case(arg))
                {
                    Some(idx) => idx,
                    None => {
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            format!(
                                "unknown agent `{arg}` — available: {}",
                                self.agent_names().join(", ")
                            ),
                        );
                        return;
                    }
                }
            };
            self.active_agent = target_idx;
            let scratch_dir = self
                .session
                .as_ref()
                .and_then(|(_, _, _, orch)| orch.agent().scratch_dir().map(std::path::Path::to_path_buf));
            let def = &self.agents[target_idx];
            let rendered = render_agent_system(
                def,
                &self.config,
                &self.cwd,
                self.session_workspace.as_deref(),
                scratch_dir.as_deref(),
            );
            let names = self.agent_names();
            let active_agent_name = def.name.clone();
            if let Some((_, _, _, orch)) = self.session.as_mut() {
                orch.agent_mut().set_system(rendered);
                let _ = orch.sync_session_meta(Some(&active_agent_name), None);
            }
            let _ = events.try_send(myriad_tui::UiEvent::Agent {
                name: def.name.clone(),
                agents: names,
            });
            let detail = if def.description.is_empty() {
                String::new()
            } else {
                format!(" · {}", def.description)
            };
            notice(
                events,
                myriad_tui::NoticeLevel::Info,
                format!("agent → {}{detail}", def.name),
            );
            return;
        }
        if input == "/help" {
            notice(events, myriad_tui::NoticeLevel::Info, TUI_HELP);
            return;
        }
        if input == "/daemon" {
            let msg = match myriad_tui::DaemonClient::connect_default().and_then(|mut c| c.health())
            {
                Ok(h) => format!(
                    "myriadd online · mode={} · pid={} · sessions={} · swarm_tasks={} · socket={}",
                    h.get("mode")
                        .and_then(|v| v.as_str())
                        .unwrap_or("agent-daemon"),
                    h.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("sessions").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("swarm_tasks").and_then(|v| v.as_u64()).unwrap_or(0),
                    Config::default_socket_path().display(),
                ),
                Err(_) => format!(
                    "myriadd offline (running in-process; start with `myriad daemon start`, socket {})",
                    Config::default_socket_path().display()
                ),
            };
            notice(events, myriad_tui::NoticeLevel::Info, msg);
            return;
        }
        if input == "/turns --fork" || input == "/turns --revert" {
            let mode = if input.ends_with("--fork") {
                myriad_tui::TurnPickerMode::Fork
            } else {
                myriad_tui::TurnPickerMode::Revert
            };
            let turns = self
                .session
                .as_ref()
                .map(|(_, _, _, o)| o.agent().session().user_turns())
                .unwrap_or_default();
            let _ = events.try_send(myriad_tui::UiEvent::Turns {
                mode: Some(mode),
                turns,
            });
            return;
        }
        if input == "/fork" || input.starts_with("/fork ") {
            let arg = input.strip_prefix("/fork").unwrap_or("").trim();
            let target_node = {
                let Some((_, _, _, orch)) = self.session.as_ref() else {
                    notice(events, myriad_tui::NoticeLevel::Warn, "no active session");
                    return;
                };
                if arg.is_empty() || arg == "--current" || arg == "current" {
                    Ok(None)
                } else if let Some(node_id) = arg.strip_prefix("--node ") {
                    Ok(Some(node_id.trim().to_string()))
                } else if let Ok(index) = arg.parse::<usize>() {
                    let turns = orch.agent().session().user_turns();
                    turns
                        .into_iter()
                        .find(|t| t.index == index)
                        .map(|t| Some(t.node_id))
                        .ok_or_else(|| anyhow::anyhow!("no turn #{index} in active session"))
                } else {
                    Ok(Some(arg.to_string()))
                }
            };
            match target_node.and_then(|node| {
                let (_, _, _, orch) = self.session.as_ref().expect("checked");
                self.store
                    .fork_clone(orch.agent().session(), node.as_deref(), None)
            }) {
                Ok(forked) => {
                    let fid = forked.id().to_string();
                    self.load_session(forked, events);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!("forked into independent session `{fid}`"),
                    );
                }
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("fork failed: {error}"),
                ),
            }
            return;
        }
        if input == "/revert" || input.starts_with("/revert ") {
            let arg = input.strip_prefix("/revert").unwrap_or("").trim();
            let active_agent = self.active_agent_name();
            let res = {
                let Some((_, _, _, orch)) = self.session.as_mut() else {
                    notice(events, myriad_tui::NoticeLevel::Warn, "no active session");
                    return;
                };
                let turns = orch.agent().session().user_turns();
                let target_id = if let Some(node_id) = arg.strip_prefix("--node ") {
                    Ok(node_id.trim().to_string())
                } else if let Some(raw_idx) = arg.strip_prefix("--index ") {
                    raw_idx
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| anyhow::anyhow!("invalid turn index `{raw_idx}`"))
                        .and_then(|idx| {
                            turns
                                .iter()
                                .find(|t| t.index == idx)
                                .map(|t| t.node_id.clone())
                                .ok_or_else(|| anyhow::anyhow!("no turn #{idx} in active session"))
                        })
                } else if arg.is_empty() {
                    turns
                        .last()
                        .map(|t| t.node_id.clone())
                        .ok_or_else(|| anyhow::anyhow!("nothing to revert"))
                } else if let Ok(steps) = arg.parse::<usize>() {
                    if steps == 0 || steps > turns.len() {
                        Err(anyhow::anyhow!(
                            "cannot revert {steps} turn(s) ({} available)",
                            turns.len()
                        ))
                    } else {
                        Ok(turns[turns.len() - steps].node_id.clone())
                    }
                } else {
                    Ok(arg.to_string())
                };
                target_id.and_then(|id| {
                    let out = orch.agent_mut().revert_to_user_node(&id)?;
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    Ok((
                        out,
                        orch.agent().session_id().to_string(),
                        orch.agent().session().summary().title,
                        session_to_transcript(orch.agent().session()),
                    ))
                })
            };
            match res {
                Ok((out, id, title, mut items)) => {
                    attach_subagent_transcripts(&mut items, &self.store, &id);
                    send_ui_reliable(
                        events,
                        myriad_tui::UiEvent::SessionLoaded {
                            id,
                            title,
                            items,
                            parent_id: None,
                        },
                    );
                    if !out.prefill_prompt.is_empty() {
                        let _ =
                            events.try_send(myriad_tui::UiEvent::PrefillInput(out.prefill_prompt));
                    }
                    self.announce(events);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!(
                            "reverted ({} restored, {} deleted{}) · /unrevert to undo",
                            out.restored_files.len(),
                            out.deleted_files.len(),
                            if out.used_git_tree {
                                ", git-snapshot"
                            } else {
                                ""
                            }
                        ),
                    );
                }
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("revert failed: {error}"),
                ),
            }
            return;
        }
        if input == "/unrevert" || input == "/redo" {
            let active_agent = self.active_agent_name();
            let res = {
                let Some((_, _, _, orch)) = self.session.as_mut() else {
                    notice(events, myriad_tui::NoticeLevel::Warn, "no active session");
                    return;
                };
                orch.agent_mut().unrevert().map(|out| {
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    (
                        out,
                        orch.agent().session_id().to_string(),
                        orch.agent().session().summary().title,
                        session_to_transcript(orch.agent().session()),
                    )
                })
            };
            match res {
                Ok((out, id, title, mut items)) => {
                    attach_subagent_transcripts(&mut items, &self.store, &id);
                    send_ui_reliable(
                        events,
                        myriad_tui::UiEvent::SessionLoaded {
                            id,
                            title,
                            items,
                            parent_id: None,
                        },
                    );
                    self.announce(events);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!(
                            "unreverted ({} restored, {} deleted)",
                            out.restored_files.len(),
                            out.deleted_files.len()
                        ),
                    );
                }
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("unrevert failed: {error}"),
                ),
            }
            return;
        }
        if input == "/sessions --silent" {
            let _ = events.try_send(myriad_tui::UiEvent::Sessions(
                self.store
                    .list_for_workspace(self.session_workspace.as_deref())
                    .unwrap_or_default(),
            ));
            return;
        }
        if input == "/sessions" {
            let list = self
                .store
                .list_for_workspace(self.session_workspace.as_deref())
                .unwrap_or_default();
            let summary = if list.is_empty() {
                format!("no saved sessions in `{}`", self.store.dir().display())
            } else {
                list.iter()
                    .take(15)
                    .map(|s| {
                        let workspace = s.workspace.as_deref().unwrap_or("ephemeral");
                        format!(
                            "  {} — {} [{}] ({}m)",
                            s.id, s.title, workspace, s.message_count
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let _ = events.try_send(myriad_tui::UiEvent::Sessions(list));
            notice(events, myriad_tui::NoticeLevel::Info, summary);
            return;
        }
        if input == "/new" {
            match self.store.new_session_in(self.session_workspace.as_deref()) {
                Ok(mut tree) => {
                    let saved = SavedOrchConfig::load_default();
                    let _ = tree.update_meta(|m| {
                        m.orch_enabled = saved.enabled;
                        m.planner = saved.planner.clone();
                        m.executor = saved.executor.clone();
                        m.model = saved.model.clone();
                        m.agent = Some(self.active_agent_name());
                    });
                    self.load_session(tree, events);
                }
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Error,
                    format!("new session failed: {error}"),
                ),
            }
            return;
        }
        if let Some(rest) = input.strip_prefix("/resume ") {
            let q = rest.trim();
            if q.is_empty() {
                let _ = events.try_send(myriad_tui::UiEvent::Sessions(
                    self.store
                        .list_for_workspace(self.session_workspace.as_deref())
                        .unwrap_or_default(),
                ));
                return;
            }
            match self.resolve_session_query(q).and_then(|id| {
                self.store
                    .open_for_workspace(&id, self.session_workspace.as_deref())
            }) {
                Ok(tree) => self.load_session(tree, events),
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("resume failed: {error}"),
                ),
            }
            return;
        }
        if let Some(rest) = input.strip_prefix("/session-delete ") {
            let id = rest.trim();
            let active_id = self
                .session
                .as_ref()
                .map(|(_, _, _, o)| o.agent().session_id().to_string());
            if active_id.as_deref() == Some(id)
                && let Ok(tree) = self.store.new_session_in(self.session_workspace.as_deref())
            {
                self.load_session(tree, events);
            }
            match self.store.delete(id) {
                Ok(true) => {
                    let _ = events.try_send(myriad_tui::UiEvent::Sessions(
                        self.store
                            .list_for_workspace(self.session_workspace.as_deref())
                            .unwrap_or_default(),
                    ));
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!("deleted session `{id}`"),
                    );
                }
                Ok(false) => notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("session `{id}` not found on disk"),
                ),
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Error,
                    format!("delete failed: {error}"),
                ),
            }
            return;
        }
        if let Some(rest) = input.strip_prefix("/rename ") {
            let title = rest.trim().to_string();
            if title.is_empty() {
                notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    "usage: /rename <title>",
                );
                return;
            }
            if let Some((_, _, _, orch)) = self.session.as_mut() {
                let id = orch.agent().session_id().to_string();
                let _ = orch
                    .agent_mut()
                    .session_mut()
                    .update_meta(|m| m.title = title.clone());
                let mut items = session_to_transcript(orch.agent().session());
                attach_subagent_transcripts(&mut items, &self.store, &id);
                send_ui_reliable(
                    events,
                    myriad_tui::UiEvent::SessionLoaded {
                        id,
                        title: title.clone(),
                        items,
                        parent_id: None,
                    },
                );
                let _ = events.try_send(myriad_tui::UiEvent::Sessions(
                    self.store
                        .list_for_workspace(self.session_workspace.as_deref())
                        .unwrap_or_default(),
                ));
                let _ = events.try_send(myriad_tui::UiEvent::Turns {
                    mode: None,
                    turns: orch.agent().session().user_turns(),
                });
                notice(
                    events,
                    myriad_tui::NoticeLevel::Info,
                    format!("session renamed → {title}"),
                );
            }
            return;
        }
        if let Some(rest) = input.strip_prefix("/login ") {
            self.login(rest, events).await;
            return;
        }
        if input == "/cd" || input.starts_with("/cd ") {
            let arg = input.strip_prefix("/cd").unwrap_or("").trim();
            if arg.is_empty() {
                let current = self
                    .session_workspace
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "standalone (no workspace)".into());
                notice(
                    events,
                    myriad_tui::NoticeLevel::Info,
                    format!("workspace: {current} · usage: /cd <path|project|none>"),
                );
            } else if matches!(arg, "none" | "standalone" | "-") {
                self.switch_workspace(None, false, events);
            } else {
                let project_match = self
                    .projects
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|p| p.name.eq_ignore_ascii_case(arg));
                let candidate = self.resolve_user_path(arg);
                let target = if candidate.is_dir() {
                    candidate
                } else if let Some(proj) = project_match {
                    std::path::PathBuf::from(proj.path)
                } else {
                    candidate
                };
                self.switch_workspace(Some(target), false, events);
            }
            return;
        }
        if input == "/project" || input.starts_with("/project ") {
            let arg = input.strip_prefix("/project").unwrap_or("").trim();
            if arg.is_empty() {
                let list = self.projects.list().unwrap_or_default();
                let active = self
                    .session_workspace
                    .as_ref()
                    .map(|p| p.display().to_string());
                if list.is_empty() {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        "no saved projects · use `/project add <path>` or `/cd <path>`",
                    );
                } else {
                    let summary = list
                        .iter()
                        .map(|p| {
                            let mark = if active.as_deref() == Some(p.path.as_str()) {
                                "*"
                            } else {
                                ""
                            };
                            format!("{mark}{} ({})", p.name, p.path)
                        })
                        .collect::<Vec<_>>()
                        .join(" · ");
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!("projects: {summary}"),
                    );
                }
                return;
            }
            if matches!(arg, "none" | "standalone") {
                self.switch_workspace(None, false, events);
                return;
            }
            if let Some(rest) = arg.strip_prefix("add ") {
                let rest = rest.trim();
                let mut parts = rest.splitn(2, char::is_whitespace);
                let raw_path = parts.next().unwrap_or("").trim();
                let custom_name = parts.next().map(str::trim).filter(|s| !s.is_empty());
                if raw_path.is_empty() {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /project add <path> [name]",
                    );
                    return;
                }
                let resolved = self.resolve_user_path(raw_path);
                match self.projects.add(&resolved, custom_name) {
                    Ok(entry) => {
                        self.switch_workspace(
                            Some(std::path::PathBuf::from(entry.path)),
                            false,
                            events,
                        );
                    }
                    Err(error) => notice(
                        events,
                        myriad_tui::NoticeLevel::Error,
                        format!("project add failed: {error}"),
                    ),
                }
                return;
            }
            if let Some(rem) = arg.strip_prefix("remove ") {
                let key = rem.trim();
                if key.is_empty() {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /project remove <name|id>",
                    );
                    return;
                }
                let list = self.projects.list().unwrap_or_default();
                let found = list.into_iter().find(|p| {
                    p.id == key || p.name.eq_ignore_ascii_case(key) || p.path == key
                });
                let Some(entry) = found else {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        format!("project `{key}` not found"),
                    );
                    return;
                };
                match self.projects.remove(&entry.id) {
                    Ok(true) => {
                        let _ = events.try_send(myriad_tui::UiEvent::Workspace {
                            path: self
                                .session_workspace
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default(),
                            bound: self.session_workspace.is_some(),
                            projects: self.projects.list().unwrap_or_default(),
                        });
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Info,
                            format!("removed project `{}`", entry.name),
                        );
                    }
                    Ok(false) => notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        format!("project `{key}` not found"),
                    ),
                    Err(error) => notice(
                        events,
                        myriad_tui::NoticeLevel::Error,
                        format!("remove failed: {error}"),
                    ),
                }
                return;
            }
            let list = self.projects.list().unwrap_or_default();
            if let Some(entry) = list
                .into_iter()
                .find(|p| p.id == arg || p.name.eq_ignore_ascii_case(arg))
            {
                self.switch_workspace(Some(std::path::PathBuf::from(entry.path)), false, events);
            } else {
                let resolved = self.resolve_user_path(arg);
                self.switch_workspace(Some(resolved), true, events);
            }
            return;
        }

        let active_agent = self.active_agent_name();
        let Self {
            config,
            cwd,
            session,
            catalog,
            metrics,
            friction,
            ..
        } = self;
        let Some((_, pcfg, resilience, orch)) = session.as_mut() else {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                "no provider configured \u{2014} /login <provider> <key>",
            );
            return;
        };

        let mut prompt_override: Option<String> = None;

        if input == "/orch" || input == "/orch status" {
            notice(events, myriad_tui::NoticeLevel::Info, orch.status_report());
            return;
        }
        if let Some(rest) = input.strip_prefix("/orch ") {
            let sub = rest.trim();
            let mut saved = SavedOrchConfig::load_default();
            match sub {
                "on" => {
                    orch.set_enabled(true);
                    orch.set_mode(Mode::Plan);
                    saved.enabled = true;
                    let _ = saved.save_default();
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!(
                            "orchestrator enabled (Plan) — {}",
                            orch_summary_label(orch).unwrap_or_default()
                        ),
                    );
                    return;
                }
                "off" => {
                    orch.set_enabled(false);
                    saved.enabled = false;
                    let _ = saved.save_default();
                    if let Some(spec) = saved.model.as_ref() {
                        let cat_snap = catalog.lock().unwrap().clone();
                        if let Ok(slot) =
                            resolve_model_slot(config, pcfg, &cat_snap, resilience, spec)
                        {
                            orch.set_active_slot(slot);
                            apply_catalog_limits_for_active(orch, config, pcfg, &cat_snap);
                        }
                    }
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        "orchestrator disabled — returned to normal agent mode",
                    );
                    return;
                }
                "toggle" => {
                    if !orch.is_enabled() {
                        orch.set_enabled(true);
                        orch.set_mode(Mode::Plan);
                        saved.enabled = true;
                        let _ = saved.save_default();
                    } else if orch.mode() == Mode::Plan {
                        orch.approve_plan();
                    } else {
                        orch.set_mode(Mode::Plan);
                    }
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    return;
                }
                "plan" => {
                    orch.set_enabled(true);
                    orch.set_mode(Mode::Plan);
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    return;
                }
                "exec" | "execute" => {
                    orch.approve_plan();
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    return;
                }
                "planner" => {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /orch planner <model> [effort] (or press Ctrl+M and Tab to Planner)",
                    );
                    return;
                }
                "executor" => {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /orch executor <model> [effort] (or press Ctrl+M and Tab to Executor)",
                    );
                    return;
                }
                "models" => {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /orch models <planner_spec> <executor_spec>",
                    );
                    return;
                }
                _ if sub.starts_with("planner ") => {
                    let mut parts = sub
                        .strip_prefix("planner ")
                        .unwrap_or("")
                        .split_whitespace();
                    let raw = parts.next().unwrap_or("");
                    let effort = parts.next();
                    let Ok(spec) = ModelSpec::parse(raw) else {
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            format!("invalid model spec `{raw}`"),
                        );
                        return;
                    };
                    if catalog.lock().unwrap().is_empty()
                        && let Ok(models) = pcfg.fetch_models(resilience).await
                    {
                        publish_catalog(catalog, events, models);
                    }
                    let cat_snap = catalog.lock().unwrap().clone();
                    let spec = config.select_model(
                        pcfg,
                        &cat_snap,
                        &orch.planner_slot().spec(),
                        spec,
                        effort,
                    );
                    match resolve_model_slot(config, pcfg, &cat_snap, resilience, &spec) {
                        Ok(slot) => {
                            let label = slot.display_label();
                            let recorded = slot.spec();
                            orch.set_planner(slot);
                            apply_catalog_limits_for_active(orch, config, pcfg, &cat_snap);
                            saved.planner = Some(recorded);
                            let _ = saved.save_default();
                            let _ = orch.sync_session_meta(Some(&active_agent), None);
                            status(events, orch, false);
                            notice(
                                events,
                                myriad_tui::NoticeLevel::Info,
                                format!("planner → {label}"),
                            );
                        }
                        Err(e) => notice(events, myriad_tui::NoticeLevel::Error, e.to_string()),
                    }
                    return;
                }
                _ if sub.starts_with("executor ") => {
                    let mut parts = sub
                        .strip_prefix("executor ")
                        .unwrap_or("")
                        .split_whitespace();
                    let raw = parts.next().unwrap_or("");
                    let effort = parts.next();
                    let Ok(spec) = ModelSpec::parse(raw) else {
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            format!("invalid model spec `{raw}`"),
                        );
                        return;
                    };
                    if catalog.lock().unwrap().is_empty()
                        && let Ok(models) = pcfg.fetch_models(resilience).await
                    {
                        publish_catalog(catalog, events, models);
                    }
                    let cat_snap = catalog.lock().unwrap().clone();
                    let spec = config.select_model(
                        pcfg,
                        &cat_snap,
                        &orch.executor_slot().spec(),
                        spec,
                        effort,
                    );
                    match resolve_model_slot(config, pcfg, &cat_snap, resilience, &spec) {
                        Ok(slot) => {
                            let label = slot.display_label();
                            let recorded = slot.spec();
                            orch.set_executor(slot);
                            apply_catalog_limits_for_active(orch, config, pcfg, &cat_snap);
                            saved.executor = Some(recorded);
                            let _ = saved.save_default();
                            let _ = orch.sync_session_meta(Some(&active_agent), None);
                            status(events, orch, false);
                            notice(
                                events,
                                myriad_tui::NoticeLevel::Info,
                                format!("executor → {label}"),
                            );
                        }
                        Err(e) => notice(events, myriad_tui::NoticeLevel::Error, e.to_string()),
                    }
                    return;
                }
                _ if sub.starts_with("models ") => {
                    let mut parts = sub.strip_prefix("models ").unwrap_or("").split_whitespace();
                    let (Some(p_raw), Some(e_raw)) = (parts.next(), parts.next()) else {
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            "usage: /orch models <planner_model> <executor_model>",
                        );
                        return;
                    };
                    let (Ok(p_spec), Ok(e_spec)) =
                        (ModelSpec::parse(p_raw), ModelSpec::parse(e_raw))
                    else {
                        notice(events, myriad_tui::NoticeLevel::Warn, "invalid model spec");
                        return;
                    };
                    if catalog.lock().unwrap().is_empty()
                        && let Ok(models) = pcfg.fetch_models(resilience).await
                    {
                        publish_catalog(catalog, events, models);
                    }
                    let cat_snap = catalog.lock().unwrap().clone();
                    let p_spec = config.select_model(
                        pcfg,
                        &cat_snap,
                        &orch.planner_slot().spec(),
                        p_spec,
                        None,
                    );
                    let e_spec = config.select_model(
                        pcfg,
                        &cat_snap,
                        &orch.executor_slot().spec(),
                        e_spec,
                        None,
                    );
                    match (
                        resolve_model_slot(config, pcfg, &cat_snap, resilience, &p_spec),
                        resolve_model_slot(config, pcfg, &cat_snap, resilience, &e_spec),
                    ) {
                        (Ok(p_slot), Ok(e_slot)) => {
                            let p_label = p_slot.display_label();
                            let e_label = e_slot.display_label();
                            let p_rec = p_slot.spec();
                            let e_rec = e_slot.spec();
                            orch.set_planner(p_slot);
                            orch.set_executor(e_slot);
                            apply_catalog_limits_for_active(orch, config, pcfg, &cat_snap);
                            saved.planner = Some(p_rec);
                            saved.executor = Some(e_rec);
                            let _ = saved.save_default();
                            let _ = orch.sync_session_meta(Some(&active_agent), None);
                            status(events, orch, false);
                            notice(
                                events,
                                myriad_tui::NoticeLevel::Info,
                                format!("orch models → Plan: {p_label} | Exec: {e_label}"),
                            );
                        }
                        (Err(e), _) | (_, Err(e)) => {
                            notice(events, myriad_tui::NoticeLevel::Error, e.to_string())
                        }
                    }
                    return;
                }
                goal => {
                    orch.set_enabled(true);
                    orch.set_mode(Mode::Plan);
                    saved.enabled = true;
                    let _ = saved.save_default();
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    prompt_override = Some(goal.to_string());
                }
            }
        }

        if input == "/swarm"
            || input.starts_with("/swarm ")
            || input == "/swarm-audit"
            || input.starts_with("/swarm-audit ")
        {
            let (mode, goal) = if let Some(rest) = input.strip_prefix("/swarm-audit") {
                (SwarmMode::Audit, rest.trim())
            } else {
                let raw = input.strip_prefix("/swarm").unwrap_or("").trim();
                if let Some(rest) = raw.strip_prefix("audit")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    (SwarmMode::Audit, rest.trim())
                } else {
                    (SwarmMode::General, raw)
                }
            };
            let is_git = cwd.join(".git").exists();
            let in_plan = orch.is_enabled() && orch.mode() == Mode::Plan;
            let _ = orch.sync_session_meta(Some(&active_agent), Some(true));
            prompt_override = Some(build_swarm_directive(mode, goal, is_git, in_plan));
        }

        if prompt_override.is_none() {
            match input {
                "/execute" => {
                    orch.approve_plan();
                    status(events, orch, false);
                    return;
                }
                "/plan" => {
                    orch.set_mode(Mode::Plan);
                    status(events, orch, false);
                    return;
                }
                "/mode toggle" => {
                    if orch.is_enabled() {
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Info,
                            "orchestrator manages Plan \u{2194} Execute automatically \u{2014} use `/orch off` for manual permission mode",
                        );
                        return;
                    }
                    if orch.mode() == Mode::Plan {
                        orch.approve_plan();
                    } else {
                        orch.set_mode(Mode::Plan);
                    }
                    status(events, orch, false);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        if orch.mode() == Mode::Plan {
                            "permission \u{2192} PLAN (read-only)"
                        } else {
                            "permission \u{2192} EXECUTE (full write)"
                        },
                    );
                    return;
                }
                "/mode" => {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!(
                            "mode {} \u{00b7} steps {}/{} \u{00b7} failures {}/{} \u{00b7} session nodes {}",
                            orch.mode(),
                            orch.steps(),
                            orch.guardrails().max_steps,
                            orch.consecutive_failures(),
                            orch.guardrails().max_consecutive_failures,
                            orch.agent().session().len(),
                        ),
                    );
                    return;
                }
                "/clear" => {
                    match orch.agent_mut().clear_history() {
                        Ok(()) => {
                            let _ = events.try_send(myriad_tui::UiEvent::ContextUsed(0));
                            notice(
                                events,
                                myriad_tui::NoticeLevel::Info,
                                "conversation cleared (previous branches stay on disk)",
                            );
                        }
                        Err(error) => notice(
                            events,
                            myriad_tui::NoticeLevel::Error,
                            format!("clear failed: {error}"),
                        ),
                    }
                    return;
                }
                "/refine-prompt" => {
                    let tuning = metrics.suggest_tuning(
                        orch.guardrails().max_steps,
                        orch.guardrails().max_consecutive_failures,
                    );
                    let patch = friction
                        .propose_profile_patch("", 1)
                        .unwrap_or_else(|| "no prompt friction recorded yet".into());
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!("guardrail tuning: {:?}\n{patch}", tuning.reasons),
                    );
                    return;
                }
                "/compact" => {
                    let history = orch.agent().history();
                    let status = orch.agent().compaction().status(&history);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!(
                            "compaction: {} visible / {} total messages \u{00b7} {} active folds \u{00b7} {} \u{2192} {} bytes",
                            status.visible_messages,
                            status.total_messages,
                            status.active_folds,
                            status.raw_bytes,
                            status.projected_bytes
                        ),
                    );
                    return;
                }
                "/models" | "/models --silent" => {
                    let silent = input == "/models --silent";
                    match pcfg.fetch_models(resilience).await {
                        Ok(models) => {
                            let listing = models
                                .iter()
                                .take(40)
                                .map(|model| {
                                    format!(
                                        "  {:<32} {:<18} {}",
                                        model.id,
                                        model.recommended_api.as_deref().unwrap_or("-"),
                                        model
                                            .context_limit
                                            .map(|limit| format!("{}k", limit / 1000))
                                            .unwrap_or_else(|| "-".into())
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            let limits = models
                                .iter()
                                .filter_map(|m| m.context_limit.map(|l| (m.id.clone(), l)))
                                .collect();
                            let count = models.len();
                            *catalog.lock().unwrap() = models.clone();
                            let _ = events.try_send(myriad_tui::UiEvent::Catalog { models });
                            let _ = events.try_send(myriad_tui::UiEvent::ContextLimits { limits });
                            if !silent {
                                notice(
                                    events,
                                    myriad_tui::NoticeLevel::Info,
                                    format!("{count} models\n{listing}"),
                                );
                            }
                        }
                        Err(error) => notice(
                            events,
                            myriad_tui::NoticeLevel::Error,
                            format!("model catalog failed: {error}"),
                        ),
                    }
                    return;
                }
                _ => {}
            }
        }

        if input == "/free"
            || input.starts_with("/free ")
            || input == "/mode free"
            || input == "/mode preset"
        {
            let arg = input.split_whitespace().nth(1).unwrap_or("");
            let free = arg == "on" || arg == "free" || (arg.is_empty() && !orch.is_free_mode());
            orch.set_free_mode(free);
            let _ = orch.sync_session_meta(Some(&active_agent), None);
            status(events, orch, false);
            notice(
                events,
                myriad_tui::NoticeLevel::Info,
                format!(
                    "free mode {} \u{2014} shell-first tool policy, decoupled from Plan/Execute slots (model/effort unchanged)",
                    if free { "on" } else { "off" }
                ),
            );
            return;
        }

        if self.viewing_subagent.is_some() && (input == "/back" || input == "/subagents") {
            // Return to the parent view: the orchestrator session never
            // changed, so reloading its transcript restores the parent UI.
            self.viewing_subagent = None;
            let parent = orch.agent().session_id().to_string();
            let title = orch.agent().session().summary().title;
            let mut items = session_to_transcript(orch.agent().session());
            attach_subagent_transcripts(&mut items, &self.store, &parent);
            send_ui_reliable(
                events,
                myriad_tui::UiEvent::SessionLoaded {
                    id: parent.clone(),
                    title,
                    items,
                    parent_id: None,
                },
            );
            notice(
                events,
                myriad_tui::NoticeLevel::Info,
                format!("back to parent session {parent}"),
            );
            return;
        }
        if input == "/back" {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                "not viewing a subagent session",
            );
            return;
        }

        if input == "/subagents" {
            let parent = orch.agent().session_id().to_string();
            let children: Vec<_> = self
                .store
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| {
                    self.store
                        .open_readonly(&s.id)
                        .map(|tree| tree.meta().parent.as_deref() == Some(parent.as_str()))
                        .unwrap_or(false)
                })
                .collect();
            if children.is_empty() {
                notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    "no subagent sessions belong to this session yet",
                );
            } else {
                let lines = children
                    .iter()
                    .map(|s| format!("{s:?}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                notice(
                    events,
                    myriad_tui::NoticeLevel::Info,
                    format!("subagents of {parent}:\n{lines}\ninspect one with /subagent <id>"),
                );
            }
            return;
        }

        if let Some(args) = input.strip_prefix("/subagent ") {
            let args = args.trim();
            if let Some((id, task)) = args.split_once(char::is_whitespace) {
                let result = orch.agent().continue_subagent(id, task.trim()).await;
                let level = if result.is_error {
                    myriad_tui::NoticeLevel::Error
                } else {
                    myriad_tui::NoticeLevel::Info
                };
                notice(events, level, result.content);
                return;
            }
            let id = args;
            let parent = orch.agent().session_id().to_string();
            match self.store.open_readonly(id) {
                Ok(tree) if tree.meta().parent.as_deref() == Some(parent.as_str()) => {
                    let mut items = session_to_transcript(&tree);
                    attach_subagent_transcripts(&mut items, &self.store, id);
                    self.viewing_subagent = Some(id.to_string());
                    send_ui_reliable(
                        events,
                        myriad_tui::UiEvent::SessionLoaded {
                            id: id.to_string(),
                            title: tree.meta().title.clone(),
                            items,
                            parent_id: Some(parent),
                        },
                    );
                    // A checkpoint sums multiple requests. Estimate the current
                    // window from the projected branch, not cumulative billing.
                    let bytes = tree
                        .saved_compaction()
                        .status(&tree.active_history())
                        .projected_bytes;
                    send_ui_reliable(
                        events,
                        myriad_tui::UiEvent::ContextUsed(bytes.div_ceil(4) as u64),
                    );
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        "viewing subagent session; send a follow-up here or /back to return",
                    );
                }
                Ok(_) => notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("subagent `{id}` does not belong to this session"),
                ),
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Error,
                    format!("cannot open subagent `{id}`: {error}"),
                ),
            }
            return;
        }

        if prompt_override.is_none()
            && let Some(target_model) = input.strip_prefix("/model ")
        {
            let mut parts = target_model.split_whitespace();
            let raw = parts.next().unwrap_or("").trim();
            let effort = parts.next();
            if raw.is_empty() {
                notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    "usage: /model <id> [effort] or <provider/id> [effort]",
                );
                return;
            }
            let Ok(mut spec) = ModelSpec::parse(raw) else {
                notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    format!("invalid model spec `{raw}`"),
                );
                return;
            };
            if catalog.lock().unwrap().is_empty()
                && let Ok(models) = pcfg.fetch_models(resilience).await
            {
                publish_catalog(catalog, events, models);
            }
            let cat_snap = catalog.lock().unwrap().clone();
            spec = config.select_model(
                pcfg,
                &cat_snap,
                &orch.active_slot().read().unwrap().spec(),
                spec,
                effort,
            );
            match resolve_model_slot(config, pcfg, &cat_snap, resilience, &spec) {
                Ok(slot) => {
                    let label = slot.display_label();
                    let recorded = slot.spec();
                    orch.set_active_slot(slot);
                    apply_catalog_limits_for_active(orch, config, pcfg, &cat_snap);
                    let mut saved = SavedOrchConfig::load_default();
                    if orch.is_enabled() && !orch.is_free_mode() {
                        match orch.mode() {
                            Mode::Plan => saved.planner = Some(recorded),
                            Mode::Execute => saved.executor = Some(recorded),
                        }
                    } else {
                        saved.model = Some(recorded);
                    }
                    let _ = saved.save_default();
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    status(events, orch, false);
                    let role_note = if orch.is_enabled() {
                        match orch.mode() {
                            Mode::Plan => " (Planner)",
                            Mode::Execute => " (Executor)",
                        }
                    } else {
                        ""
                    };
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!("model{role_note} \u{2192} {label}"),
                    );
                }
                Err(error) => notice(
                    events,
                    myriad_tui::NoticeLevel::Error,
                    format!("model switch failed: {error}"),
                ),
            }
            return;
        }

        if prompt_override.is_none() && input.starts_with('/') && !input.starts_with("/plan ") {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                format!("unknown command `{input}` \u{2014} /help lists everything"),
            );
            return;
        }

        orch.begin_user_turn();
        status(events, orch, true);
        // The agent loop consumes the interrupt signal itself so the turn can
        // finalize its checkpoint instead of being dropped mid-flight.
        orch.agent_mut().set_cancel(Some(cancel.clone()));
        let mut is_plan_prefix = prompt_override.is_none() && input.starts_with("/plan ");
        let mut current_prompt = prompt_override.unwrap_or_else(|| input.to_string());

        for handoff_round in 0..=2 {
            let cat_snap = catalog.lock().unwrap().clone();
            apply_catalog_limits_for_active(orch, config, pcfg, &cat_snap);
            let sink = events.clone();
            let forward = move |event: AgentEvent| {
                let _ = sink.try_send(myriad_tui::UiEvent::Turn(TurnEvent::from_agent(event)));
            };
            let outcome = if is_plan_prefix {
                let goal = current_prompt
                    .strip_prefix("/plan ")
                    .unwrap_or(&current_prompt);
                orch.plan(goal.trim(), forward).await
            } else {
                orch.turn(&current_prompt, forward).await
            };
            metrics.turns += 1;

            match outcome {
                Ok(out) => {
                    let _ = events.try_send(myriad_tui::UiEvent::Turn(TurnEvent::usage(
                        &out.usage,
                        out.elapsed_ms,
                    )));
                    send_ui_reliable(
                        events,
                        myriad_tui::UiEvent::Turn(TurnEvent::Done {
                            stop_reason: stop_reason_label(&out.stop_reason),
                            model: Some(out.model.clone()),
                            reasoning_effort: out.reasoning_effort.clone(),
                        }),
                    );
                    if matches!(
                        &out.stop_reason,
                        myriad_wire::StopReason::Other(reason) if reason == "interrupted"
                    ) {
                        orch.agent_mut().set_cancel(None);
                        orch.on_user_interrupt();
                        if orch.is_enabled() {
                            notice(
                                events,
                                myriad_tui::NoticeLevel::Warn,
                                format!(
                                    "turn interrupted \u{2014} back on Planner ({})",
                                    orch.agent().model()
                                ),
                            );
                        } else {
                            notice(events, myriad_tui::NoticeLevel::Warn, "turn interrupted");
                        }
                        let _ = orch.sync_session_meta(Some(&active_agent), None);
                        let _ = events.try_send(myriad_tui::UiEvent::Turns {
                            mode: None,
                            turns: orch.agent().session().user_turns(),
                        });
                        status(events, orch, false);
                        let _ = cancel.borrow_and_update();
                        return;
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let guardrail_tripped = matches!(
                        error,
                        myriad_core::OrchestratorError::StepLimit { .. }
                            | myriad_core::OrchestratorError::FailureLimit { .. }
                    );
                    if message.contains("step limit") {
                        metrics.step_rollbacks += 1;
                    } else if message.contains("failure limit") {
                        metrics.failure_rollbacks += 1;
                        friction.record(FrictionKind::InvalidToolArgs);
                    }
                    send_ui_reliable(
                        events,
                        myriad_tui::UiEvent::Turn(TurnEvent::Error { message }),
                    );
                    if guardrail_tripped && orch.is_enabled() && handoff_round < 2 {
                        status(events, orch, true);
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            format!(
                                "guardrail paused execution \u{2192} Planner ({})",
                                orch.agent().model()
                            ),
                        );
                        current_prompt = "Review the guardrail pause above, inspect what was completed, and either hand off a corrected continuation plan via `exit_plan_mode` or report the block to the user.".into();
                        is_plan_prefix = false;
                        continue;
                    }
                    break;
                }
            }

            if orch.is_enabled()
                && handoff_round < 2
                && let Some(next_mode) = orch.take_last_handoff()
            {
                status(events, orch, true);
                notice(
                    events,
                    myriad_tui::NoticeLevel::Info,
                    format!("handoff \u{2192} {next_mode} ({})", orch.agent().model()),
                );
                current_prompt = match next_mode {
                    Mode::Execute => "Plan approved. Execute the plan in order and verify each check.".into(),
                    Mode::Plan => "Review the execution report above and provide an updated continuation plan or final answer.".into(),
                };
                is_plan_prefix = false;
                continue;
            }
            break;
        }
        orch.agent_mut().set_cancel(None);
        let _ = cancel.borrow_and_update();
        orch.finish_user_turn();
        let _ = orch.sync_session_meta(Some(&active_agent), None);
        let _ = events.try_send(myriad_tui::UiEvent::Turns {
            mode: None,
            turns: orch.agent().session().user_turns(),
        });
        status(events, orch, false);
    }
}

/// Send a lifecycle UI event. The UI queue is unbounded so lifecycle and text
/// events remain ordered without blocking the async session driver.
fn send_ui_reliable(events: &UiEventSender, ev: myriad_tui::UiEvent) {
    let _ = events.send(ev);
}

fn notice(events: &UiEventSender, level: myriad_tui::NoticeLevel, text: impl Into<String>) {
    let _ = events.try_send(myriad_tui::UiEvent::Notice {
        level,
        text: text.into(),
    });
}

fn publish_catalog(
    catalog: &Arc<std::sync::Mutex<Vec<myriad_wire::ModelInfo>>>,
    events: &UiEventSender,
    models: Vec<myriad_wire::ModelInfo>,
) {
    let limits = models
        .iter()
        .filter_map(|m| m.context_limit.map(|l| (m.id.clone(), l)))
        .collect();
    *catalog.lock().unwrap() = models.clone();
    let _ = events.try_send(myriad_tui::UiEvent::Catalog { models });
    let _ = events.try_send(myriad_tui::UiEvent::ContextLimits { limits });
}

fn status(events: &UiEventSender, orch: &Orchestrator, busy: bool) {
    send_ui_reliable(
        events,
        myriad_tui::UiEvent::Status {
            mode: Some(orch_mode_label(orch)),
            model: Some(orch.agent().model().to_string()),
            effort: Some(orch.agent().reasoning_effort().map(str::to_string)),
            provider: None,
            busy: Some(busy),
        },
    );
    let _ = events.try_send(myriad_tui::UiEvent::OrchSummary(orch_summary_label(orch)));
    let _ = events.try_send(myriad_tui::UiEvent::OrchSlots {
        planner: orch.planner_slot().model.clone(),
        planner_effort: orch.planner_slot().reasoning_effort.clone(),
        executor: orch.executor_slot().model.clone(),
        executor_effort: orch.executor_slot().reasoning_effort.clone(),
    });
}

const TUI_HELP: &str = "\
/resume [id]     browse or switch saved sessions (Ctrl+R)
/new             start a fresh session
/fork [turn]     clone conversation up to a turn into a new session
/revert [turn]   rewind conversation & restore workspace files
/unrevert        restore the most recent /revert
/rename <title>  rename the active session
/agent [name]    switch primary agent prompt (Tab cycles A/B)
/orch on|off|status|planner|executor|<goal>  vertical dual-model orchestrator
/swarm <goal> | /swarm audit <goal>        parallel worktree swarm / Hunt->Refute->Verify
/plan <goal>     read-only investigation, then hand off to Execute
/execute         approve the plan and switch to Execute
/mode            show mode and guardrail counters
/model <id>      hot-swap the model (protocol auto-routed)
/models          list the live model catalog
/refine-prompt   propose evidence-backed prompt refinements
/compact         show reversible compaction status
/clear           reset the conversation (branches stay on disk)
/daemon          show background myriadd agent daemon status
/login <p> <key> save an encrypted provider key
/subagent <id> [task]  inspect or continue a child; /back returns to the parent
/help            this help";

fn has_standalone_flag(args: &[String]) -> bool {
    std::env::var("MYRIAD_NO_DAEMON").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || args
            .iter()
            .any(|a| a == "--standalone" || a == "--no-daemon")
}

fn ensure_daemon_running(workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    let socket = Config::default_socket_path();
    if myriad_tui::DaemonClient::connect(&socket)
        .and_then(|mut c| c.health())
        .is_ok()
    {
        return Some(socket);
    }

    let bin = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let sibling = exe.with_file_name(if cfg!(windows) {
                "myriadd.exe"
            } else {
                "myriadd"
            });
            sibling.exists().then_some(sibling)
        })
        .unwrap_or_else(|| std::path::PathBuf::from("myriadd"));

    let log_path = Config::default_log_path();
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let log_out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();
    let log_err = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();

    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("--workspace")
        .arg(workspace)
        .stdin(std::process::Stdio::null());
    if let Some(f) = log_out {
        cmd.stdout(f);
    } else {
        cmd.stdout(std::process::Stdio::null());
    }
    if let Some(f) = log_err {
        cmd.stderr(f);
    } else {
        cmd.stderr(std::process::Stdio::null());
    }

    if cmd.spawn().is_err() {
        return None;
    }

    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(35));
        if myriad_tui::DaemonClient::connect(&socket)
            .and_then(|mut c| c.health())
            .is_ok()
        {
            return Some(socket);
        }
    }
    None
}

fn cmd_daemon(args: &[String]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("cannot determine working directory")?;
    let socket = Config::default_socket_path();
    let log_path = Config::default_log_path();
    let sub = args.first().map(String::as_str).unwrap_or("status");

    match sub {
        "status" => match myriad_tui::DaemonClient::connect(&socket).and_then(|mut c| c.health()) {
            Ok(h) => {
                println!(
                    "myriadd online\n  socket:    {}\n  pid:       {}\n  version:   {}\n  mode:      {}\n  workspace: {}\n  sessions:  {}\n  tasks:     {}\n  uptime:    {}s",
                    socket.display(),
                    h.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("version").and_then(|v| v.as_str()).unwrap_or("-"),
                    h.get("mode")
                        .and_then(|v| v.as_str())
                        .unwrap_or("agent-daemon"),
                    h.get("workspace").and_then(|v| v.as_str()).unwrap_or("-"),
                    h.get("sessions").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("swarm_tasks").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("uptime_ms").and_then(|v| v.as_u64()).unwrap_or(0) / 1000,
                );
                Ok(())
            }
            Err(_) => {
                println!("myriadd is not running (socket: {})", socket.display());
                Ok(())
            }
        },
        "start" => {
            if let Some(sock) = ensure_daemon_running(&cwd) {
                println!(
                    "myriadd started (socket: {}, log: {})",
                    sock.display(),
                    log_path.display()
                );
                Ok(())
            } else {
                anyhow::bail!("failed to start `myriadd` — check {}", log_path.display());
            }
        }
        "stop" => {
            let Ok(mut client) = myriad_tui::DaemonClient::connect(&socket) else {
                println!("myriadd is not running");
                return Ok(());
            };
            let _ = client.request("daemon.shutdown", serde_json::json!({}));
            for _ in 0..30 {
                if !socket.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            println!("myriadd stopped");
            Ok(())
        }
        "restart" => {
            if let Ok(mut client) = myriad_tui::DaemonClient::connect(&socket) {
                let _ = client.request("daemon.shutdown", serde_json::json!({}));
                for _ in 0..30 {
                    if !socket.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
            }
            if let Some(sock) = ensure_daemon_running(&cwd) {
                println!("myriadd restarted (socket: {})", sock.display());
                Ok(())
            } else {
                anyhow::bail!("failed to restart `myriadd`");
            }
        }
        "logs" => {
            if !log_path.exists() {
                println!("no daemon log yet at {}", log_path.display());
                return Ok(());
            }
            let content = std::fs::read_to_string(&log_path)?;
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(50);
            for line in &lines[start..] {
                println!("{line}");
            }
            Ok(())
        }
        other => anyhow::bail!(
            "unknown daemon command `{other}` (expected status|start|stop|restart|logs)"
        ),
    }
}

fn parse_resume_arg(args: &[String]) -> Option<Option<String>> {
    let mut idx = 0;
    while idx < args.len() {
        if args[idx] == "--resume" || args[idx] == "-r" {
            let target = args.get(idx + 1).filter(|v| !v.starts_with('-')).cloned();
            return Some(target);
        }
        idx += 1;
    }
    None
}

async fn cmd_tui(
    resume: Option<Option<String>>,
    standalone: bool,
    workspace_arg: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    let (cwd, session_workspace) =
        resolve_workspace(workspace_arg.or_else(|| std::env::current_dir().ok()));
    let store = SessionStore::global();
    if !standalone {
        let _ = ensure_daemon_running(&cwd);
    }
    let config = Config::load_default()?;
    let client = if standalone {
        None
    } else {
        myriad_tui::DaemonClient::connect_default().ok()
    };

    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let driver_event_tx = event_tx.clone();
    let (background_tx, background_rx) =
        tokio::sync::mpsc::unbounded_channel::<BackgroundSubagentNotification>();
    let background_notifier: BackgroundNotifier = Arc::new(move |notification| {
        let _ = background_tx.send(notification);
    });
    let background_event_notifier: BackgroundEventNotifier = Arc::new(move |event| {
        let _ = event_tx.send(myriad_tui::UiEvent::BackgroundTurn {
            parent: event.parent_session,
            event: TurnEvent::Subagent {
                id: event.subagent_id,
                role: event.role,
                event: Box::new(event.event),
            },
        });
    });
    let mut driver = Driver::new(
        config,
        cwd.clone(),
        session_workspace,
        store,
        Some(background_notifier),
        Some(background_event_notifier),
    );
    if let Some(target) = resume {
        let id_opt = match target {
            Some(q) => driver.resolve_session_query(&q).ok(),
            None => driver
                .store
                .latest_for_workspace(driver.session_workspace.as_deref())
                .ok()
                .flatten()
                .map(|s| s.id),
        };
        if let Some(id) = id_opt
            && let Ok(tree) = driver
                .store
                .open_for_workspace(&id, driver.session_workspace.as_deref())
        {
            let _ = driver.restore_session(tree);
            let _ = driver.attach_fresh_swarm_tool();
        }
    }
    let agent_names = driver.agent_names();
    let active_agent = driver.active_agent_name();
    let display_workspace = driver
        .session_workspace
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "standalone (no workspace)".into());
    let mut app = match &driver.session {
        Some((provider, _, _, orch)) => {
            let mut app = myriad_tui::App::new(display_workspace.clone(), orch.agent().model());
            app.session_id = orch.agent().session_id().to_string();
            app.session_title = orch.agent().session().summary().title;
            app.sessions = driver
                .store
                .list_for_workspace(driver.session_workspace.as_deref())
                .unwrap_or_default();
            app.provider = provider.clone();
            app.effort = orch.agent().reasoning_effort().map(str::to_string);
            app.mode = orch_mode_label(orch);
            app.orch_summary = orch_summary_label(orch);
            app.orch_planner = orch.planner_slot().model.clone();
            app.orch_planner_effort = orch.planner_slot().reasoning_effort.clone();
            app.orch_executor = orch.executor_slot().model.clone();
            app.orch_executor_effort = orch.executor_slot().reasoning_effort.clone();
            let store = driver.store.clone();
            let mut items = session_to_transcript(orch.agent().session());
            attach_subagent_transcripts(&mut items, &store, orch.agent().session_id());
            if !items.is_empty() {
                app.ingest(myriad_tui::UiEvent::SessionLoaded {
                    id: app.session_id.clone(),
                    title: app.session_title.clone(),
                    items,
                    parent_id: None,
                });
            }
            app
        }
        None => {
            let mut app = myriad_tui::App::new(display_workspace, "unconfigured");
            app.mode = "execute".into();
            app
        }
    };
    app.workspace_dir = driver.session_workspace.clone();
    app.projects = driver.projects.list().unwrap_or_default();
    app.agent_name = active_agent;
    app.agents = agent_names;

    let (command_tx, command_rx) = tokio::sync::mpsc::channel(64);
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(0u64);
    tokio::spawn(driver.run(command_rx, background_rx, driver_event_tx, cancel_rx));

    tokio::task::block_in_place(move || {
        myriad_tui::run(
            app,
            client,
            myriad_tui::Session {
                commands: command_tx,
                events: event_rx,
                cancel: cancel_tx,
            },
        )
    })?;
    Ok(())
}

async fn cmd_web(args: &[String]) -> anyhow::Result<()> {
    let mut port: u16 = 4848;
    let mut explicit_port = false;
    let mut open_browser = true;
    let mut workspace_arg: Option<std::path::PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-w" => {
                i += 1;
                workspace_arg =
                    Some(std::path::PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("`--workspace` requires a directory")
                    })?));
            }
            "--port" | "-p" => {
                i += 1;
                port = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("`--port` requires a port number"))?
                    .parse()
                    .context("invalid port number")?;
                explicit_port = true;
            }
            "--no-open" => {
                open_browser = false;
            }
            "--standalone" | "--no-daemon" => {}
            "--resume" | "-r" => {
                if args.get(i + 1).is_some_and(|v| !v.starts_with('-')) {
                    i += 1;
                }
            }
            other => anyhow::bail!("unknown option for `web`: `{other}`"),
        }
        i += 1;
    }
    let resume = parse_resume_arg(args);
    let standalone = has_standalone_flag(args);

    let (cwd, session_workspace) = resolve_workspace(workspace_arg);
    if let Some(ws) = session_workspace.as_deref() {
        let _ = myriad_core::project::ProjectStore::global().add(ws, None);
    }
    let store = SessionStore::global();
    let daemon_attached = if standalone || session_workspace.is_none() {
        false
    } else {
        ensure_daemon_running(&cwd).is_some()
    };
    let config = Config::load_default()?;
    let shared_cat = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (background_tx, background_rx) =
        tokio::sync::mpsc::unbounded_channel::<BackgroundSubagentNotification>();
    let (background_event_tx, background_event_rx) =
        tokio::sync::mpsc::unbounded_channel::<BackgroundSubagentEvent>();
    let background_notifier: BackgroundNotifier = Arc::new(move |notification| {
        let _ = background_tx.send(notification);
    });
    let background_event_notifier: BackgroundEventNotifier = Arc::new(move |event| {
        let _ = background_event_tx.send(event);
    });
    let (mut orchestrator, provider_config, resilience, swarm_monitor) = match build_session(
        &config,
        &cwd,
        &store,
        session_workspace.as_deref(),
        shared_cat,
        Some(background_notifier.clone()),
        Some(background_event_notifier.clone()),
    ) {
        Ok((_name, pcfg, resilience, orch, _path, mon)) => {
            (Some(orch), Some(pcfg), resilience, Some(mon))
        }
        Err(error) => {
            eprintln!(
                "note: starting web hub without active provider ({error}); click Add key / Vault in the top bar to save a key"
            );
            (None, None, config.limits.resilience(), None)
        }
    };

    if let (Some(target), Some(orch), Some(pcfg)) =
        (resume, orchestrator.as_mut(), provider_config.as_ref())
    {
        let id_opt = match target {
            Some(q) => store
                .list_for_workspace(session_workspace.as_deref())
                .ok()
                .and_then(|list| {
                    list.into_iter()
                        .find(|s| s.id == q || s.id.starts_with(&q))
                        .map(|s| s.id)
                }),
            None => store
                .latest_for_workspace(session_workspace.as_deref())
                .ok()
                .flatten()
                .map(|s| s.id),
        };
        if let Some(id) = id_opt
            && let Ok(tree) = store.open_for_workspace(&id, session_workspace.as_deref())
        {
            let meta = tree.meta().clone();
            let cat_snap = pcfg.cached_models();
            orch.replace_session(tree);
            if let Some(spec) = meta.planner.as_ref()
                && let Ok(slot) = resolve_model_slot(&config, pcfg, &cat_snap, &resilience, spec)
            {
                orch.set_planner(slot);
            }
            if let Some(spec) = meta.executor.as_ref()
                && let Ok(slot) = resolve_model_slot(&config, pcfg, &cat_snap, &resilience, spec)
            {
                orch.set_executor(slot);
            }
            if !orch.is_enabled()
                && let Some(spec) = meta.model.as_ref()
                && let Ok(slot) = resolve_model_slot(&config, pcfg, &cat_snap, &resilience, spec)
            {
                orch.set_active_slot(slot);
            }
            apply_catalog_limits_for_active(orch, &config, pcfg, &cat_snap);
        }
    }

    if daemon_attached && let Some(orch) = orchestrator.as_mut() {
        // The daemon opens the session by id on the very first request.
        orch.sync_session_meta(None, None)?;
        orch.agent_mut().session_mut().flush_meta()?;
    }

    let state = Arc::new(tokio::sync::Mutex::new(
        myriad_web::WebState::new(cwd, orchestrator, provider_config, resilience)
            .with_config(config)
            .with_session_store(store)
            .with_session_workspace(session_workspace)
            .with_swarm_monitor(swarm_monitor)
            .with_daemon_attached(daemon_attached)
        .with_daemon_enabled(!standalone)
            .with_background_notifications(background_notifier, background_rx)
            .with_background_events(background_event_notifier, background_event_rx),
    ));
    let (listener, bound_port) = myriad_web::bind_port(port, !explicit_port).await?;
    if bound_port != port {
        eprintln!("note: port {port} is busy, fell back to {bound_port}");
    }
    let url = format!("http://127.0.0.1:{bound_port}");
    eprintln!("myriad web listening on {url}");
    if open_browser {
        open_in_browser(&url);
    }
    myriad_web::serve_listener(listener, state).await
}

fn open_in_browser(url: &str) {
    use std::process::{Command, Stdio};

    let mut candidates: Vec<(String, Vec<&str>)> = Vec::new();
    if cfg!(target_os = "macos") {
        candidates.push(("open".into(), vec![url]));
    } else if cfg!(target_os = "windows") {
        candidates.push(("cmd".into(), vec!["/C", "start", "", url]));
    } else {
        if let Ok(browser) = std::env::var("BROWSER")
            && !browser.trim().is_empty()
        {
            candidates.push((browser, vec![url]));
        }
        candidates.push(("xdg-open".into(), vec![url]));
        candidates.push(("gio".into(), vec!["open", url]));
    }

    for (cmd, args) in candidates {
        if Command::new(&cmd)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
    eprintln!("note: could not open browser automatically; open {url} manually");
}

fn cmd_auth(args: &[String]) -> anyhow::Result<()> {
    let vault = myriad_core::CredentialVault::open_default();
    match args.first().map(String::as_str) {
        Some("list") | None => {
            let names = vault.list()?;
            if names.is_empty() {
                println!("No credentials stored in encrypted vault.");
            } else {
                println!("Encrypted vault providers:");
                for name in names {
                    println!("  - {name}");
                }
            }
            Ok(())
        }
        Some("set") => {
            let provider = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: myriad auth set <provider> [api_key]"))?;
            let key = match args.get(2) {
                Some(k) => k.clone(),
                None => {
                    print!("Enter API key for `{provider}`: ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line.trim().to_string()
                }
            };
            anyhow::ensure!(!key.is_empty(), "API key cannot be empty");
            vault.set(provider, &key)?;
            println!("Saved encrypted key for `{provider}` in local vault.");
            Ok(())
        }
        Some("remove" | "rm") => {
            let provider = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: myriad auth remove <provider>"))?;
            if vault.remove(provider)? {
                println!("Removed `{provider}` from encrypted vault.");
            } else {
                println!("No entry found for `{provider}`.");
            }
            Ok(())
        }
        Some(other) => {
            anyhow::bail!("unknown `auth` subcommand `{other}` (expected: set, list, remove)")
        }
    }
}

async fn cmd_models(args: &[String]) -> anyhow::Result<()> {
    let mut as_json = false;
    let mut provider_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--provider" | "-p" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("`--provider` requires a provider name"))?;
                provider_override = Some(name.clone());
            }
            other => anyhow::bail!("unknown option for `models`: `{other}`"),
        }
        i += 1;
    }

    let config = Config::load_default()?;
    let (name, provider_config) = match provider_override.as_deref() {
        Some(name) => {
            let entry = config
                .providers
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("provider `{name}` is not configured"))?;
            (name, entry)
        }
        None => config.selected_provider()?,
    };
    let resilience = config.limits.resilience();
    let models = provider_config.fetch_models(&resilience).await?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&models)?);
    } else {
        print_models_table(name, &models);
    }
    Ok(())
}

fn print_models_table(provider_name: &str, models: &[myriad_wire::ModelInfo]) {
    println!(
        "Models for provider `{provider_name}` ({} total):",
        models.len()
    );
    for model in models {
        let api = model.recommended_api.as_deref().unwrap_or("-");
        let ctx = model
            .context_limit
            .map(|n| format!("{}k", n / 1000))
            .unwrap_or_else(|| "-".to_string());
        let effort = if model.reasoning_efforts.is_empty() {
            String::new()
        } else {
            format!("  reasoning=[{}]", model.reasoning_efforts.join(","))
        };
        let endpoint = model
            .recommended_api
            .as_deref()
            .and_then(|proto| model.api_endpoints.get(proto))
            .map(|url| format!("  {url}"))
            .unwrap_or_default();
        println!(
            "  {:<28} api={:<17} ctx={:<7}{effort}{endpoint}",
            model.id, api, ctx
        );
    }
}

fn render_event(event: AgentEvent) {
    match event {
        AgentEvent::TextDelta(text) => {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
        AgentEvent::ThinkingDelta(text) => {
            eprint!("\x1b[2m{text}\x1b[0m");
            let _ = std::io::stderr().flush();
        }
        AgentEvent::ThinkingRedacted => {
            eprintln!("\x1b[2m[thinking omitted by provider]\x1b[0m");
        }
        AgentEvent::RoundUsage { .. } => {}
        AgentEvent::ToolCallStarted { id, name, .. } => {
            eprintln!("\n[tool] {name} ({id}) \u{2026}");
        }
        AgentEvent::ToolCallFinished {
            id, name, result, ..
        } => {
            eprintln!(
                "[tool] {name} ({id}) -> {} ({} bytes{})",
                if result.is_error { "error" } else { "ok" },
                result.content.len(),
                if result.is_error { ", see content" } else { "" }
            );
        }
        AgentEvent::Subagent { id, role, event } => match *event {
            TurnEvent::Text { text } => {
                print!("[subagent] {text}");
                let _ = std::io::stdout().flush();
            }
            TurnEvent::ToolStarted {
                id: tool_id, name, ..
            } => {
                eprintln!("\n[subagent {role} {id}] {name} ({tool_id}) \u{2026}");
            }
            TurnEvent::ToolFinished {
                id: tool_id,
                name,
                is_error,
                ..
            } => {
                eprintln!(
                    "[subagent {role}] {name} ({tool_id}) -> {}",
                    if is_error { "error" } else { "ok" }
                );
            }
            TurnEvent::Error { message } => eprintln!("[subagent {role}] error: {message}"),
            _ => {}
        },
    }
}

async fn repl(workspace_arg: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let config = Config::load_default()?;
    let config_path = Config::default_path();
    if config.providers.is_empty() {
        anyhow::bail!(
            "no providers configured.\nCreate `{}` with at least one provider entry, for example:\n\n\
[agent]\nprovider = \"deepseek\"\n\n\
[providers.deepseek]\nkind = \"openai\"\nbase_url = \"https://api.deepseek.com\"\napi_key_env = \"DEEPSEEK_API_KEY\"\nmodel = \"deepseek-chat\"\n",
            config_path.display()
        );
    }

    let (provider_name, provider_config) = config.selected_provider()?;
    let resilience = config.limits.resilience();
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let (cwd, session_workspace) = resolve_workspace(workspace_arg);
    if let Some(ws) = session_workspace.as_deref() {
        let _ = myriad_core::project::ProjectStore::global().add(ws, None);
    }
    let store = SessionStore::global();
    let mut ctx = ToolContext::new(&cwd).with_hooks(config.hooks.hooks());
    if let Some(policy) = config.sandbox.policy(&cwd)? {
        ctx = ctx.with_sandbox(policy);
    }
    let tools = ToolRegistry::core();

    // Three-layer system prompt: base, profile, project rules, dynamic context.
    let mut system_prompt = SystemPrompt::new();
    if let Some(profile) = &config.agent.profile {
        let profile_dirs = vec![
            cwd.join("profiles"),
            config_path
                .parent()
                .map(|dir| dir.join("profiles"))
                .unwrap_or_default(),
        ];
        match myriad_core::prompt::load_profile_from(&profile_dirs, profile) {
            Ok(instructions) => system_prompt = system_prompt.role(profile.clone(), instructions),
            Err(error) => eprintln!("warning: {error}"),
        }
    }
    if let Some(rules) = discover_project_rules(&cwd) {
        system_prompt = system_prompt.project_rules(rules);
    }
    let session = store.new_session_in(session_workspace.as_deref())?;
    let session_path = session
        .path()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let scratch_dir = if myriad_core::agent::is_ephemeral_workspace(&cwd) {
        cwd.clone()
    } else {
        myriad_core::agent::scratch_root_for(session.id())
    };
    for line in myriad_core::prompt::workspace_context_lines(
        &cwd,
        session_workspace.as_deref(),
        Some(&scratch_dir),
    ) {
        system_prompt = system_prompt.dynamic(line);
    }

    let mut options = myriad_core::agent::AgentOptions::new(&model);
    options.memory = config.memory;
    options.memory.extraction = false;
    options.system = system_prompt.render();
    options.max_tokens = config.agent.max_tokens;
    options.temperature = config.agent.temperature;
    options.max_tool_rounds = config.agent.max_tool_rounds.filter(|&r| r > 0);
    let mut cached_catalog = provider_config.cached_models();
    let (provider, _, _) =
        provider_config.build_for_model(&model, &cached_catalog, resilience.clone())?;
    let provider: Arc<dyn Provider> = Arc::from(provider);
    let mut agent = Agent::new(provider, tools, ctx, options).with_session(session);
    agent.set_context_limit(
        cached_catalog
            .iter()
            .find(|info| info.id == model)
            .and_then(|info| info.context_limit),
    );
    let mut orchestrator = Orchestrator::new(agent, Guardrails::default());

    println!(
        "myriad {} \u{2014} provider: {provider_name}, model: {model}, workspace: {}",
        env!("CARGO_PKG_VERSION"),
        cwd.display()
    );
    println!("session: {}", session_path.display());
    println!("Type /help for commands, /exit to quit.");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut pending_inputs: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut input_closed = false;
    loop {
        print!("\n[{}] \u{276f} ", orchestrator.mode());
        std::io::stdout().flush()?;
        let line = if let Some(line) = pending_inputs.pop_front() {
            line
        } else {
            let Some(line) = lines.next_line().await? else {
                break;
            };
            line
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        // Keep catalog context limit and effort ladder current.
        apply_catalog_limits_for_active(
            &mut orchestrator,
            &config,
            provider_config,
            &cached_catalog,
        );
        if let Some(target_model) = input.strip_prefix("/model ") {
            let mut parts = target_model.split_whitespace();
            let raw = parts.next().unwrap_or("").trim();
            let effort = parts.next();
            if raw.is_empty() {
                println!(
                    "current model: {}{}",
                    orchestrator.agent().model(),
                    orchestrator
                        .agent()
                        .reasoning_effort()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default()
                );
                continue;
            }
            let Ok(mut spec) = ModelSpec::parse(raw) else {
                eprintln!("invalid model spec `{raw}`");
                continue;
            };
            if cached_catalog.is_empty()
                && let Ok(models) = provider_config.fetch_models(&resilience).await
            {
                cached_catalog = models;
            }
            spec = config.select_model(
                provider_config,
                &cached_catalog,
                &orchestrator.active_slot().read().unwrap().spec(),
                spec,
                effort,
            );
            match resolve_model_slot(
                &config,
                provider_config,
                &cached_catalog,
                &resilience,
                &spec,
            ) {
                Ok(slot) => {
                    let label = slot.display_label();
                    let recorded = slot.spec();
                    orchestrator.set_active_slot(slot);
                    apply_catalog_limits_for_active(
                        &mut orchestrator,
                        &config,
                        provider_config,
                        &cached_catalog,
                    );
                    let mut saved = SavedOrchConfig::load_default();
                    if orchestrator.is_enabled() && !orchestrator.is_free_mode() {
                        match orchestrator.mode() {
                            Mode::Plan => saved.planner = Some(recorded),
                            Mode::Execute => saved.executor = Some(recorded),
                        }
                    } else {
                        saved.model = Some(recorded);
                    }
                    let _ = saved.save_default();
                    let _ = orchestrator.sync_session_meta(None, None);
                    println!("switched model -> {label}");
                }
                Err(error) => eprintln!("error switching model: {error}"),
            }
            continue;
        }
        if let Some(goal) = input.strip_prefix("/plan ") {
            let outcome = {
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(0u64);
                orchestrator.agent_mut().set_cancel(Some(cancel_rx));
                let turn = orchestrator.plan(goal.trim(), render_event);
                tokio::pin!(turn);
                loop {
                    tokio::select! {
                        result = &mut turn => break result,
                        line = lines.next_line(), if !input_closed => {
                            match line? {
                                Some(line) if !line.trim().is_empty() => {
                                    eprintln!("\n[interrupt] inserting new user input; planning is stopping");
                                    pending_inputs.push_back(line);
                                    let next = cancel_tx.borrow().wrapping_add(1);
                                    let _ = cancel_tx.send(next);
                                }
                                Some(_) => {}
                                None => input_closed = true,
                            }
                        }
                    }
                }
            };
            orchestrator.agent_mut().set_cancel(None);
            match outcome {
                Ok(outcome) => {
                    println!();
                    eprintln!("[plan] stop: {:?}", outcome.stop_reason);
                }
                Err(error) => eprintln!("\nerror: {error}"),
            }
            continue;
        }
        match input {
            "/exit" | "/quit" => break,
            "/execute" => {
                orchestrator.approve_plan();
                println!("execute mode approved (step budget reset)");
                continue;
            }
            "/mode" => {
                println!(
                    "mode: {}, execute steps: {}/{}, consecutive failures: {}/{}, session nodes: {}",
                    orchestrator.mode(),
                    orchestrator.steps(),
                    orchestrator.guardrails().max_steps,
                    orchestrator.consecutive_failures(),
                    orchestrator.guardrails().max_consecutive_failures,
                    orchestrator.agent().session().len(),
                );
                continue;
            }
            "/models" => {
                match provider_config.fetch_models(&resilience).await {
                    Ok(models) => {
                        print_models_table(provider_name, &models);
                        cached_catalog = models;
                    }
                    Err(error) => eprintln!("error fetching models: {error}"),
                }
                continue;
            }
            "/clear" => {
                orchestrator.agent_mut().clear_history()?;
                println!("history cleared (new root, old branches kept on disk)");
                continue;
            }
            "/help" => {
                print!("{USAGE}");
                continue;
            }
            _ => {}
        }

        let outcome = {
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(0u64);
            orchestrator.agent_mut().set_cancel(Some(cancel_rx));
            let turn = orchestrator.turn(input, render_event);
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    result = &mut turn => break result,
                    line = lines.next_line(), if !input_closed => {
                        match line? {
                            Some(line) if !line.trim().is_empty() => {
                                eprintln!("\n[interrupt] inserting new user input; current turn is stopping");
                                pending_inputs.push_back(line);
                                let next = cancel_tx.borrow().wrapping_add(1);
                                let _ = cancel_tx.send(next);
                            }
                            Some(_) => {}
                            None => input_closed = true,
                        }
                    }
                }
            }
        };
        orchestrator.agent_mut().set_cancel(None);
        match outcome {
            Ok(outcome) => {
                println!();
                eprintln!(
                    "[turn] mode: {}, stop: {:?}, tokens: {} in / {} out",
                    orchestrator.mode(),
                    outcome.stop_reason,
                    outcome.usage.input_tokens,
                    outcome.usage.output_tokens
                );
            }
            Err(error) => eprintln!("\nerror: {error}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::resolve_workspace;

    #[test]
    fn resolve_workspace_treats_home_like_any_workspace() {
        let (ephemeral_cwd, ephemeral_ws) = resolve_workspace(None);
        assert!(myriad_core::agent::is_ephemeral_workspace(&ephemeral_cwd));
        assert!(ephemeral_ws.is_none());

        let project = std::env::temp_dir().join(format!("myriad-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        let (proj_cwd, proj_ws) = resolve_workspace(Some(project.clone()));
        let expected = project.canonicalize().unwrap();
        assert_eq!(proj_cwd, expected);
        assert_eq!(proj_ws.as_deref(), Some(expected.as_path()));
        let _ = std::fs::remove_dir_all(&project);

        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home_path = std::path::PathBuf::from(home);
            let canonical_home = home_path.canonicalize().unwrap_or(home_path);
            let (home_cwd, home_ws) = resolve_workspace(Some(canonical_home.clone()));
            assert_eq!(home_cwd, canonical_home);
            assert_eq!(home_ws.as_deref(), Some(canonical_home.as_path()));
        }
    }
}
