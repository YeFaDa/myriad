//! Unified command-line entry point for Myriad.

use std::io::Write;
use std::sync::Arc;

use anyhow::Context;
use myriad_core::agent::{Agent, AgentEvent};
use myriad_core::compaction::CompactionIndex;
use myriad_core::config::{Config, ProviderConfig};
use myriad_core::optimizer::{FrictionKind, OrchestratorMetrics, PromptFrictionLog};
use myriad_core::orchestrator::{Guardrails, Mode, ModelSlot, ModelSpec, Orchestrator, SavedOrchConfig};
use myriad_core::prompt::{AgentDef, SystemPrompt, discover_primary_agents, discover_project_rules};
use myriad_core::session::{SessionStore, SessionTree};
use myriad_core::stream::{TurnEvent, history_to_transcript, stop_reason_label};
use myriad_core::subagent::SubagentTool;
use myriad_swarm::{SwarmMode, SwarmMonitor, SwarmTool, WorkerModelResolver, build_swarm_directive};
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::Provider;
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "\
myriad - native high-performance Coding & Cyber swarm agent

Usage:
  myriad [--resume [id]] [--standalone]    Launch the interactive TUI (auto-starts myriadd).
  myriad web [--port 4848] [--no-open] [--standalone]
                                          Launch the local Web Hub and open it in your browser.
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
  F1             help                       esc      interrupt active turn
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
        None | Some("--resume") | Some("--standalone") | Some("--no-daemon") => {
            let resume = parse_resume_arg(&args);
            let standalone = has_standalone_flag(&args);
            return cmd_tui(resume, standalone).await;
        }
        Some("tui") => {
            let resume = parse_resume_arg(&args[1..]);
            let standalone = has_standalone_flag(&args[1..]);
            return cmd_tui(resume, standalone).await;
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
            return repl().await;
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

/// Build the default [`Orchestrator`] with core tools + built-in [`SubagentTool`].
fn build_session(
    config: &Config,
    cwd: &std::path::Path,
    shared_catalog: Arc<std::sync::Mutex<Vec<myriad_wire::ModelInfo>>>,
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
    let provider: Arc<dyn Provider> = Arc::from(provider_config.build_with(resilience.clone())?);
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
    let mut tools = ToolRegistry::core();
    tools.push(Box::new(SubagentTool::new(
        Arc::clone(&provider),
        &model,
        profile_dirs.clone(),
    )));

    let mut system_prompt = SystemPrompt::new();
    if let Some(profile) = &config.agent.profile {
        match myriad_core::prompt::load_profile_from(&profile_dirs, profile) {
            Ok(instructions) => system_prompt = system_prompt.role(profile.clone(), instructions),
            Err(error) => eprintln!("warning: {error}"),
        }
    }
    if let Some(rules) = discover_project_rules(&cwd) {
        system_prompt = system_prompt.project_rules(rules);
    }
    system_prompt = system_prompt.dynamic(format!("Workspace: {}", cwd.display()));

    let mut options = myriad_core::agent::AgentOptions::new(&model);
    options.system = system_prompt.render();
    options.max_tokens = config.agent.max_tokens;
    options.temperature = config.agent.temperature;
    if let Some(rounds) = config.agent.max_tool_rounds {
        options.max_tool_rounds = rounds;
    }

    let store = SessionStore::for_workspace(&cwd);
    let session = store.new_session()?;
    let session_path = session.path().map(std::path::Path::to_path_buf).unwrap_or_default();
    let agent = Agent::new(provider.clone(), tools, ctx, options).with_session(session);
    let saved_orch = SavedOrchConfig::load_default();
    let mut orchestrator =
        Orchestrator::new(agent, Guardrails::default()).with_enabled(saved_orch.enabled);

    let planner_slot = saved_orch
        .planner
        .as_deref()
        .and_then(|raw| resolve_model_slot(config, &provider_config, &[], &resilience, raw).ok())
        .unwrap_or_else(|| orchestrator.planner_slot().clone());
    let executor_slot = saved_orch
        .executor
        .as_deref()
        .and_then(|raw| resolve_model_slot(config, &provider_config, &[], &resilience, raw).ok())
        .unwrap_or_else(|| orchestrator.executor_slot().clone());
    orchestrator = orchestrator.with_roles(planner_slot, executor_slot);

    let resolver_cfg = config.clone();
    let resolver_pcfg = provider_config.clone();
    let resolver_res = resilience.clone();
    let resolver_cat = Arc::clone(&shared_catalog);
    let worker_resolver: WorkerModelResolver = Arc::new(move |raw: &str| {
        let cat = resolver_cat.lock().unwrap().clone();
        resolve_model_slot(&resolver_cfg, &resolver_pcfg, &cat, &resolver_res, raw)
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
    orchestrator.agent_mut().tools_mut().push(Box::new(swarm_tool));

    Ok((
        provider_name.to_string(),
        provider_config.clone(),
        resilience,
        orchestrator,
        session_path,
        swarm_monitor,
    ))
}

fn resolve_model_slot(
    config: &Config,
    base_pcfg: &ProviderConfig,
    catalog: &[myriad_wire::ModelInfo],
    resilience: &myriad_wire::resilience::Resilience,
    raw: &str,
) -> anyhow::Result<ModelSlot> {
    let spec = ModelSpec::parse(raw)?;
    let provider = match spec.provider.as_deref() {
        Some(pname) => {
            let pcfg = config
                .providers
                .get(pname)
                .cloned()
                .or_else(|| ProviderConfig::preset(pname))
                .ok_or_else(|| anyhow::anyhow!("unknown provider `{pname}`"))?;
            let (prov, _, _) = pcfg.build_for_model(&spec.model, catalog, resilience.clone())?;
            Arc::from(prov)
        }
        None => {
            let (prov, _, _) = base_pcfg.build_for_model(&spec.model, catalog, resilience.clone())?;
            Arc::from(prov)
        }
    };
    Ok(ModelSlot::new(provider, spec.model).with_effort(spec.reasoning_effort))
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
    if let Some(rules) = discover_project_rules(&cwd) {
        system_prompt = system_prompt.project_rules(rules);
    }
    system_prompt = system_prompt.dynamic(format!("Workspace: {}", cwd.display()));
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
    store: SessionStore,
    agents: Vec<AgentDef>,
    active_agent: usize,
    session: Option<(
        String,
        myriad_core::config::ProviderConfig,
        myriad_wire::resilience::Resilience,
        Orchestrator,
    )>,
    catalog: Arc<std::sync::Mutex<Vec<myriad_wire::ModelInfo>>>,
    swarm_monitor: Arc<std::sync::Mutex<Option<SwarmMonitor>>>,
    metrics: OrchestratorMetrics,
    friction: PromptFrictionLog,
    compaction: CompactionIndex,
}

impl Driver {
    fn new(config: Config, cwd: std::path::PathBuf) -> Self {
        let agents = discover_primary_agents(&cwd);
        let catalog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (session, monitor) = match build_session(&config, &cwd, Arc::clone(&catalog)) {
            Ok((name, pcfg, resilience, orch, _path, mon)) => {
                (Some((name, pcfg, resilience, orch)), Some(mon))
            }
            Err(_) => (None, None),
        };
        Self {
            config,
            cwd: cwd.clone(),
            store: SessionStore::for_workspace(&cwd),
            agents,
            active_agent: 0,
            session,
            catalog,
            swarm_monitor: Arc::new(std::sync::Mutex::new(monitor)),
            metrics: OrchestratorMetrics::default(),
            friction: PromptFrictionLog::new(),
            compaction: CompactionIndex::new(),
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

    async fn run(
        mut self,
        mut lines: tokio::sync::mpsc::UnboundedReceiver<String>,
        events: tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>,
        mut cancel: tokio::sync::watch::Receiver<u64>,
    ) {
        self.announce(&events);
        if let Some((_, pcfg, resilience, _)) = &self.session {
            let pcfg = pcfg.clone();
            let resilience = resilience.clone();
            let events_bg = events.clone();
            let catalog_bg = Arc::clone(&self.catalog);
            tokio::spawn(async move {
                if let Ok(models) = pcfg.fetch_models(&resilience).await {
                    let ids = models.iter().map(|m| m.id.clone()).collect();
                    let limits = models
                        .iter()
                        .filter_map(|m| m.context_limit.map(|l| (m.id.clone(), l)))
                        .collect();
                    *catalog_bg.lock().unwrap() = models;
                    let _ = events_bg.send(myriad_tui::UiEvent::Catalog { models: ids });
                    let _ = events_bg.send(myriad_tui::UiEvent::ContextLimits { limits });
                }
            });
        }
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
        while let Some(line) = lines.recv().await {
            self.handle(&line, &events, &mut cancel).await;
            let _ = events.send(myriad_tui::UiEvent::Status {
                mode: None,
                model: None,
                provider: None,
                busy: Some(false),
            });
        }
    }

    fn announce(&self, events: &tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>) {
        match &self.session {
            Some((provider, _, _, orch)) => {
                let _ = events.send(myriad_tui::UiEvent::Status {
                    mode: Some(orch_mode_label(orch)),
                    model: Some(orch.agent().model().to_string()),
                    provider: Some(provider.clone()),
                    busy: Some(false),
                });
                let _ = events.send(myriad_tui::UiEvent::OrchSummary(orch_summary_label(orch)));
                let _ = events.send(myriad_tui::UiEvent::OrchSlots {
                    planner: orch.planner_slot().display_label(),
                    executor: orch.executor_slot().display_label(),
                });
                let _ = events.send(myriad_tui::UiEvent::Agent {
                    name: self.active_agent_name(),
                    agents: self.agent_names(),
                });
                let _ = events.send(myriad_tui::UiEvent::Sessions(
                    self.store.list().unwrap_or_default(),
                ));
                let _ = events.send(myriad_tui::UiEvent::Turns {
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
        let worker_resolver: WorkerModelResolver = Arc::new(move |raw: &str| {
            let cat = resolver_cat.lock().unwrap().clone();
            resolve_model_slot(&resolver_cfg, &resolver_pcfg, &cat, &resolver_res, raw)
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
        let list = self.store.list()?;
        if let Some(exact) = list.iter().find(|s| s.id == q) {
            return Ok(exact.id.clone());
        }
        let lower = q.to_lowercase();
        let matches: Vec<_> = list
            .iter()
            .filter(|s| {
                s.id.to_lowercase().starts_with(&lower)
                    || s.title.to_lowercase().contains(&lower)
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

    fn load_session(
        &mut self,
        tree: SessionTree,
        events: &tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>,
    ) {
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
        let rendered_system = active_def
            .as_ref()
            .map(|def| render_agent_system(def, &self.config, &self.cwd));

        let cat_snap = self.catalog.lock().unwrap().clone();
        let planner_slot = meta.planner.as_deref().and_then(|raw| {
            let (_, pcfg, res, _) = self.session.as_ref()?;
            resolve_model_slot(&self.config, pcfg, &cat_snap, res, raw).ok()
        });
        let executor_slot = meta.executor.as_deref().and_then(|raw| {
            let (_, pcfg, res, _) = self.session.as_ref()?;
            resolve_model_slot(&self.config, pcfg, &cat_snap, res, raw).ok()
        });
        let single_slot = meta.model.as_deref().and_then(|raw| {
            let (_, pcfg, res, _) = self.session.as_ref()?;
            resolve_model_slot(&self.config, pcfg, &cat_snap, res, raw).ok()
        });

        let items = {
            let Some((_, _, _, orch)) = self.session.as_mut() else {
                notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    "no provider configured — /login <provider> <key>",
                );
                return;
            };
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
            history_to_transcript(&orch.agent().history())
        };

        if let Err(error) = self.attach_fresh_swarm_tool() {
            notice(
                events,
                myriad_tui::NoticeLevel::Warn,
                format!("swarm rebind warning: {error}"),
            );
        }
        self.compaction = CompactionIndex::new();
        let _ = events.send(myriad_tui::UiEvent::SessionLoaded { id, title, items });
        self.announce(events);
    }

    async fn login(
        &mut self,
        rest: &str,
        events: &tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>,
    ) {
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
        match build_session(&self.config, &self.cwd, Arc::clone(&self.catalog)) {
            Ok((name, pcfg, resilience, orch, _path, mon)) => {
                let model = orch.agent().model().to_string();
                let mode = orch.mode().to_string();
                self.session = Some((name.clone(), pcfg, resilience, orch));
                *self.swarm_monitor.lock().unwrap() = Some(mon);
                let _ = events.send(myriad_tui::UiEvent::Status {
                    mode: Some(mode),
                    model: Some(model.clone()),
                    provider: Some(name),
                    busy: Some(false),
                });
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
        events: &tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>,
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
            let def = &self.agents[target_idx];
            let rendered = render_agent_system(def, &self.config, &self.cwd);
            let names = self.agent_names();
            let active_agent_name = def.name.clone();
            if let Some((_, _, _, orch)) = self.session.as_mut() {
                orch.agent_mut().set_system(rendered);
                let _ = orch.sync_session_meta(Some(&active_agent_name), None);
            }
            let _ = events.send(myriad_tui::UiEvent::Agent {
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
            let msg = match myriad_tui::DaemonClient::connect_default()
                .and_then(|mut c| c.health())
            {
                Ok(h) => format!(
                    "myriadd online · mode={} · pid={} · sessions={} · swarm_tasks={} · socket={}",
                    h.get("mode").and_then(|v| v.as_str()).unwrap_or("agent-daemon"),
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
            let _ = events.send(myriad_tui::UiEvent::Turns {
                mode: Some(mode),
                turns,
            });
            return;
        }
        if input == "/fork" || input.starts_with("/fork ") {
            let arg = input.strip_prefix("/fork").unwrap_or("").trim();
            let target_node = {
                let Some((_, _, _, orch)) = self.session.as_ref() else {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "no active session",
                    );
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
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "no active session",
                    );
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
                        history_to_transcript(&orch.agent().history()),
                    ))
                })
            };
            match res {
                Ok((out, id, title, items)) => {
                    let _ = events.send(myriad_tui::UiEvent::SessionLoaded { id, title, items });
                    if !out.prefill_prompt.is_empty() {
                        let _ = events.send(myriad_tui::UiEvent::PrefillInput(out.prefill_prompt));
                    }
                    self.announce(events);
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Info,
                        format!(
                            "reverted ({} restored, {} deleted{}) · /unrevert to undo",
                            out.restored_files.len(),
                            out.deleted_files.len(),
                            if out.used_git_tree { ", git-snapshot" } else { "" }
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
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "no active session",
                    );
                    return;
                };
                orch.agent_mut().unrevert().map(|out| {
                    let _ = orch.sync_session_meta(Some(&active_agent), None);
                    (
                        out,
                        orch.agent().session_id().to_string(),
                        orch.agent().session().summary().title,
                        history_to_transcript(&orch.agent().history()),
                    )
                })
            };
            match res {
                Ok((out, id, title, items)) => {
                    let _ = events.send(myriad_tui::UiEvent::SessionLoaded { id, title, items });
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
            let _ = events.send(myriad_tui::UiEvent::Sessions(
                self.store.list().unwrap_or_default(),
            ));
            return;
        }
        if input == "/sessions" {
            let list = self.store.list().unwrap_or_default();
            let summary = if list.is_empty() {
                "no saved sessions in `.myriad/sessions`".to_string()
            } else {
                list.iter()
                    .take(15)
                    .map(|s| format!("  {} — {} ({}m)", s.id, s.title, s.message_count))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let _ = events.send(myriad_tui::UiEvent::Sessions(list));
            notice(events, myriad_tui::NoticeLevel::Info, summary);
            return;
        }
        if input == "/new" {
            match self.store.new_session() {
                Ok(mut tree) => {
                    let saved = SavedOrchConfig::load_default();
                    let _ = tree.update_meta(|m| {
                        m.orch_enabled = saved.enabled;
                        m.planner = saved.planner.clone();
                        m.executor = saved.executor.clone();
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
                let _ = events.send(myriad_tui::UiEvent::Sessions(
                    self.store.list().unwrap_or_default(),
                ));
                return;
            }
            match self.resolve_session_query(q).and_then(|id| self.store.open(&id)) {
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
                && let Ok(tree) = self.store.new_session()
            {
                self.load_session(tree, events);
            }
            match self.store.delete(id) {
                Ok(true) => {
                    let _ = events.send(myriad_tui::UiEvent::Sessions(
                        self.store.list().unwrap_or_default(),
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
                let items = history_to_transcript(&orch.agent().history());
                let _ = events.send(myriad_tui::UiEvent::SessionLoaded {
                    id,
                    title: title.clone(),
                    items,
                });
                let _ = events.send(myriad_tui::UiEvent::Sessions(
                    self.store.list().unwrap_or_default(),
                ));
                let _ = events.send(myriad_tui::UiEvent::Turns {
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

        let active_agent = self.active_agent_name();
        let Self {
            config,
            cwd,
            session,
            catalog,
            metrics,
            friction,
            compaction,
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
                        format!("orchestrator enabled (Plan) — {}", orch_summary_label(orch).unwrap_or_default()),
                    );
                    return;
                }
                "off" => {
                    orch.set_enabled(false);
                    saved.enabled = false;
                    let _ = saved.save_default();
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
                    status(events, orch, false);
                    return;
                }
                "plan" => {
                    orch.set_enabled(true);
                    orch.set_mode(Mode::Plan);
                    status(events, orch, false);
                    return;
                }
                "exec" | "execute" => {
                    orch.approve_plan();
                    status(events, orch, false);
                    return;
                }
                "planner" => {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /orch planner <model[:effort]> (or press Ctrl+M and Tab to Planner)",
                    );
                    return;
                }
                "executor" => {
                    notice(
                        events,
                        myriad_tui::NoticeLevel::Warn,
                        "usage: /orch executor <model[:effort]> (or press Ctrl+M and Tab to Executor)",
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
                    let spec = sub.strip_prefix("planner ").unwrap_or("").trim();
                    let cat_snap = catalog.lock().unwrap().clone();
                    match resolve_model_slot(config, pcfg, &cat_snap, resilience, spec) {
                        Ok(slot) => {
                            orch.set_planner(slot);
                            saved.planner = Some(spec.to_string());
                            let _ = saved.save_default();
                            status(events, orch, false);
                            notice(events, myriad_tui::NoticeLevel::Info, format!("planner → {spec}"));
                        }
                        Err(e) => notice(events, myriad_tui::NoticeLevel::Error, e.to_string()),
                    }
                    return;
                }
                _ if sub.starts_with("executor ") => {
                    let spec = sub.strip_prefix("executor ").unwrap_or("").trim();
                    let cat_snap = catalog.lock().unwrap().clone();
                    match resolve_model_slot(config, pcfg, &cat_snap, resilience, spec) {
                        Ok(slot) => {
                            orch.set_executor(slot);
                            saved.executor = Some(spec.to_string());
                            let _ = saved.save_default();
                            status(events, orch, false);
                            notice(events, myriad_tui::NoticeLevel::Info, format!("executor → {spec}"));
                        }
                        Err(e) => notice(events, myriad_tui::NoticeLevel::Error, e.to_string()),
                    }
                    return;
                }
                _ if sub.starts_with("models ") => {
                    let mut parts = sub.strip_prefix("models ").unwrap_or("").split_whitespace();
                    let (Some(p_spec), Some(e_spec)) = (parts.next(), parts.next()) else {
                        notice(events, myriad_tui::NoticeLevel::Warn, "usage: /orch models <planner_spec> <executor_spec>");
                        return;
                    };
                    let cat_snap = catalog.lock().unwrap().clone();
                    match (
                        resolve_model_slot(config, pcfg, &cat_snap, resilience, p_spec),
                        resolve_model_slot(config, pcfg, &cat_snap, resilience, e_spec),
                    ) {
                        (Ok(p_slot), Ok(e_slot)) => {
                            orch.set_planner(p_slot);
                            orch.set_executor(e_slot);
                            saved.planner = Some(p_spec.to_string());
                            saved.executor = Some(e_spec.to_string());
                            let _ = saved.save_default();
                            status(events, orch, false);
                            notice(events, myriad_tui::NoticeLevel::Info, format!("orch models → Plan: {p_spec} | Exec: {e_spec}"));
                        }
                        (Err(e), _) | (_, Err(e)) => notice(events, myriad_tui::NoticeLevel::Error, e.to_string()),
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

        if input == "/swarm" || input.starts_with("/swarm ") || input == "/swarm-audit" || input.starts_with("/swarm-audit ") {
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
                        let _ = events.send(myriad_tui::UiEvent::ContextUsed(0));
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
                let status = compaction.status(&history);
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
                        let ids = models.iter().map(|model| model.id.clone()).collect();
                        let limits = models
                            .iter()
                            .filter_map(|m| m.context_limit.map(|l| (m.id.clone(), l)))
                            .collect();
                        let count = models.len();
                        *catalog.lock().unwrap() = models;
                        let _ = events
                            .send(myriad_tui::UiEvent::Catalog { models: ids });
                        let _ = events
                            .send(myriad_tui::UiEvent::ContextLimits { limits });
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

        if prompt_override.is_none()
            && let Some(target_model) = input.strip_prefix("/model ")
        {
            let target_model = target_model.trim();
            if target_model.is_empty() {
                notice(
                    events,
                    myriad_tui::NoticeLevel::Warn,
                    "usage: /model <id[:effort]> or <provider/id[:effort]>",
                );
                return;
            }
            if catalog.lock().unwrap().is_empty()
                && let Ok(models) = pcfg.fetch_models(resilience).await
            {
                *catalog.lock().unwrap() = models;
            }
            let cat_snap = catalog.lock().unwrap().clone();
            match resolve_model_slot(config, pcfg, &cat_snap, resilience, target_model) {
                Ok(slot) => {
                    let label = slot.display_label();
                    orch.set_active_slot(slot);
                    if orch.is_enabled() {
                        let mut saved = SavedOrchConfig::load_default();
                        match orch.mode() {
                            Mode::Plan => saved.planner = Some(target_model.to_string()),
                            Mode::Execute => saved.executor = Some(target_model.to_string()),
                        }
                        let _ = saved.save_default();
                    }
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
        let _ = cancel.borrow_and_update();
        let mut is_plan_prefix = prompt_override.is_none() && input.starts_with("/plan ");
        let mut current_prompt = prompt_override.unwrap_or_else(|| input.to_string());

        for handoff_round in 0..=2 {
            let sink = events.clone();
            let forward = move |event: AgentEvent| {
                let _ = sink.send(myriad_tui::UiEvent::Turn(TurnEvent::from_agent(event)));
            };
            let outcome = tokio::select! {
                _ = cancel.changed() => {
                    orch.on_user_interrupt();
                    if orch.is_enabled() {
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            format!("turn interrupted \u{2014} back on Planner ({})", orch.agent().model()),
                        );
                    } else {
                        notice(events, myriad_tui::NoticeLevel::Warn, "turn interrupted");
                    }
                    status(events, orch, false);
                    return;
                }
                res = async {
                    if is_plan_prefix {
                        let goal = current_prompt.strip_prefix("/plan ").unwrap_or(&current_prompt);
                        orch.plan(goal.trim(), forward).await
                    } else {
                        orch.turn(&current_prompt, forward).await
                    }
                } => res,
            };
            metrics.turns += 1;

            match outcome {
                Ok(out) => {
                    let _ = events.send(myriad_tui::UiEvent::Turn(TurnEvent::Usage {
                        input_tokens: out.usage.input_tokens,
                        output_tokens: out.usage.output_tokens,
                    }));
                    let _ = events.send(myriad_tui::UiEvent::Turn(TurnEvent::Done {
                        stop_reason: stop_reason_label(&out.stop_reason),
                    }));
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
                    let _ = events.send(myriad_tui::UiEvent::Turn(TurnEvent::Error { message }));
                    if guardrail_tripped && orch.is_enabled() && handoff_round < 2 {
                        status(events, orch, true);
                        notice(
                            events,
                            myriad_tui::NoticeLevel::Warn,
                            format!("guardrail paused execution \u{2192} Planner ({})", orch.agent().model()),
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
        orch.finish_user_turn();
        let _ = orch.sync_session_meta(Some(&active_agent), None);
        let _ = events.send(myriad_tui::UiEvent::Turns {
            mode: None,
            turns: orch.agent().session().user_turns(),
        });
        status(events, orch, false);
    }
}

fn notice(
    events: &tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>,
    level: myriad_tui::NoticeLevel,
    text: impl Into<String>,
) {
    let _ = events.send(myriad_tui::UiEvent::Notice {
        level,
        text: text.into(),
    });
}

fn status(
    events: &tokio::sync::mpsc::UnboundedSender<myriad_tui::UiEvent>,
    orch: &Orchestrator,
    busy: bool,
) {
    let _ = events.send(myriad_tui::UiEvent::Status {
        mode: Some(orch_mode_label(orch)),
        model: Some(orch.agent().model().to_string()),
        provider: None,
        busy: Some(busy),
    });
    let _ = events.send(myriad_tui::UiEvent::OrchSummary(orch_summary_label(orch)));
    let _ = events.send(myriad_tui::UiEvent::OrchSlots {
        planner: orch.planner_slot().display_label(),
        executor: orch.executor_slot().display_label(),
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
/help            this help";

fn has_standalone_flag(args: &[String]) -> bool {
    std::env::var("MYRIAD_NO_DAEMON").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || args.iter().any(|a| a == "--standalone" || a == "--no-daemon")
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
            let sibling = exe.with_file_name(if cfg!(windows) { "myriadd.exe" } else { "myriadd" });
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
                    h.get("mode").and_then(|v| v.as_str()).unwrap_or("agent-daemon"),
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
                anyhow::bail!(
                    "failed to start `myriadd` — check {}",
                    log_path.display()
                );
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
            let target = args
                .get(idx + 1)
                .filter(|v| !v.starts_with('-'))
                .cloned();
            return Some(target);
        }
        idx += 1;
    }
    None
}

async fn cmd_tui(resume: Option<Option<String>>, standalone: bool) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("cannot determine working directory")?;
    if !standalone {
        let _ = ensure_daemon_running(&cwd);
    }
    let config = Config::load_default()?;
    let client = if standalone {
        None
    } else {
        myriad_tui::DaemonClient::connect_default().ok()
    };

    let mut driver = Driver::new(config, cwd.clone());
    if let Some(target) = resume {
        let id_opt = match target {
            Some(q) => driver.resolve_session_query(&q).ok(),
            None => driver.store.latest().ok().flatten().map(|s| s.id),
        };
        if let Some(id) = id_opt
            && let Ok(tree) = driver.store.open(&id)
            && let Some((_, _, _, orch)) = driver.session.as_mut()
        {
            orch.replace_session(tree);
        }
    }
    let agent_names = driver.agent_names();
    let active_agent = driver.active_agent_name();
    let mut app = match &driver.session {
        Some((provider, _, _, orch)) => {
            let mut app = myriad_tui::App::new(cwd.display().to_string(), orch.agent().model());
            app.session_id = orch.agent().session_id().to_string();
            app.session_title = orch.agent().session().summary().title;
            app.sessions = driver.store.list().unwrap_or_default();
            app.provider = provider.clone();
            app.mode = orch_mode_label(orch);
            app.orch_summary = orch_summary_label(orch);
            app.orch_planner = orch.planner_slot().display_label();
            app.orch_executor = orch.executor_slot().display_label();
            let items = history_to_transcript(&orch.agent().history());
            if !items.is_empty() {
                app.ingest(myriad_tui::UiEvent::SessionLoaded {
                    id: app.session_id.clone(),
                    title: app.session_title.clone(),
                    items,
                });
            }
            app
        }
        None => {
            let mut app = myriad_tui::App::new(cwd.display().to_string(), "unconfigured");
            app.mode = "execute".into();
            app
        }
    };
    app.agent_name = active_agent;
    app.agents = agent_names;

    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(0u64);
    tokio::spawn(driver.run(command_rx, event_tx, cancel_rx));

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
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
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

    let cwd = std::env::current_dir().context("cannot determine working directory")?;
    let daemon_attached = if standalone {
        false
    } else {
        ensure_daemon_running(&cwd).is_some()
    };
    let config = Config::load_default()?;
    let shared_cat = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mut orchestrator, provider_config, resilience, swarm_monitor) =
        match build_session(&config, &cwd, shared_cat) {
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

    if let (Some(target), Some(orch)) = (resume, orchestrator.as_mut()) {
        let store = SessionStore::for_workspace(&cwd);
        let id_opt = match target {
            Some(q) => store
                .list()
                .ok()
                .and_then(|list| list.into_iter().find(|s| s.id == q || s.id.starts_with(&q)).map(|s| s.id)),
            None => store.latest().ok().flatten().map(|s| s.id),
        };
        if let Some(id) = id_opt
            && let Ok(tree) = store.open(&id)
        {
            orch.replace_session(tree);
        }
    }

    let state = Arc::new(tokio::sync::Mutex::new(
        myriad_web::WebState::new(cwd, orchestrator, provider_config, resilience)
            .with_config(config)
            .with_swarm_monitor(swarm_monitor)
            .with_daemon_attached(daemon_attached),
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
        Some(other) => anyhow::bail!("unknown `auth` subcommand `{other}` (expected: set, list, remove)"),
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
        AgentEvent::ToolCallStarted { name, .. } => {
            eprintln!("\n[tool] {name} \u{2026}");
        }
        AgentEvent::ToolCallFinished { name, result, .. } => {
            eprintln!(
                "[tool] {name} -> {} ({} bytes{})",
                if result.is_error { "error" } else { "ok" },
                result.content.len(),
                if result.is_error { ", see content" } else { "" }
            );
        }
    }
}

async fn repl() -> anyhow::Result<()> {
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
    let provider: Arc<dyn Provider> = Arc::from(provider_config.build_with(resilience.clone())?);
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let cwd = std::env::current_dir().context("cannot determine working directory")?;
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
    system_prompt = system_prompt.dynamic(format!("Workspace: {}", cwd.display()));

    let mut options = myriad_core::agent::AgentOptions::new(&model);
    options.system = system_prompt.render();
    options.max_tokens = config.agent.max_tokens;
    options.temperature = config.agent.temperature;
    if let Some(rounds) = config.agent.max_tool_rounds {
        options.max_tool_rounds = rounds;
    }

    let store = SessionStore::for_workspace(&cwd);
    let session = store.new_session()?;
    let session_path = session.path().map(std::path::Path::to_path_buf).unwrap_or_default();
    let agent = Agent::new(provider, tools, ctx, options).with_session(session);
    let mut orchestrator = Orchestrator::new(agent, Guardrails::default());

    println!(
        "myriad {} \u{2014} provider: {provider_name}, model: {model}, workspace: {}",
        env!("CARGO_PKG_VERSION"),
        cwd.display()
    );
    println!("session: {}", session_path.display());
    println!("Type /help for commands, /exit to quit.");

    let mut cached_catalog: Vec<myriad_wire::ModelInfo> = Vec::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("\n[{}] \u{276f} ", orchestrator.mode());
        std::io::stdout().flush()?;
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if let Some(target_model) = input.strip_prefix("/model ") {
            let target_model = target_model.trim();
            if target_model.is_empty() {
                println!("current model: {}", orchestrator.agent().model());
                continue;
            }
            if cached_catalog.is_empty()
                && let Ok(models) = provider_config.fetch_models(&resilience).await
            {
                cached_catalog = models;
            }
            match provider_config.build_for_model(target_model, &cached_catalog, resilience.clone())
            {
                Ok((new_provider, kind, endpoint)) => {
                    orchestrator
                        .agent_mut()
                        .set_provider(Arc::from(new_provider));
                    orchestrator.agent_mut().set_model(target_model);
                    println!(
                        "switched model -> {target_model} (protocol: {kind:?}, endpoint: {endpoint})"
                    );
                }
                Err(error) => eprintln!("error switching model: {error}"),
            }
            continue;
        }
        if let Some(goal) = input.strip_prefix("/plan ") {
            match orchestrator.plan(goal.trim(), render_event).await {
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

        match orchestrator.turn(input, render_event).await {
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
