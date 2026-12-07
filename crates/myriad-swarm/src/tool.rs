//! Native `Swarm` tool + `/swarm` directive builder for Lead Agents.
//!
//! Works seamlessly in all 3 modes:
//! - Normal Agent: full worktree coding/verification workers + read-only scouts.
//! - Vertical Orchestrator Plan mode (`plan_mode == true`): code-enforced
//!   read-only scouts/hunters (`worktree = false`, read-only allowlist), and
//!   `verify` is blocked.
//! - Vertical Orchestrator Execute mode (`plan_mode == false`): full worktree
//!   implementation workers and verifier-gated merge.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use myriad_core::agent::{Agent, AgentOptions};
use myriad_core::orchestrator::{ModelSlot, ModelSpec};
use myriad_core::prompt::{SystemPrompt, discover_project_rules, load_profile_from};
use myriad_tools::registry::Tool;
use myriad_tools::{ToolContext, ToolRegistry, ToolResult, ToolSpec};
use myriad_wire::Provider;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::agent_worker::AgentWorker;
use crate::board::{Board, BoardEvent};
use crate::mailbox::Mailbox;
use crate::runtime::{SwarmRuntime, WorkerContext, WorkerLog};
use crate::task::TaskStatus;
use crate::verifier::{CheckSpec, Verifier};
use crate::worktree::Worktree;

/// Swarm command mode (`/swarm` vs `/swarm audit` / `/swarm-audit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwarmMode {
    General,
    Audit,
}

const AUDIT_GUIDANCE: &str = "\
Authorized security research rules (Hunt -> Refute -> Verify):
- Split work into parallel hunter / refuter / verifier roles; pass worktree: false for read-only analysis.
- Require workers to report findings with <verdict>confirmed|refuted|inconclusive</verdict> and <evidence>...</evidence>.";

/// Build the structured `/swarm` directive injected into the Lead session.
pub fn build_swarm_directive(
    mode: SwarmMode,
    goal: &str,
    is_git_repo: bool,
    in_plan_mode: bool,
) -> String {
    let mode_attr = match mode {
        SwarmMode::General => "general",
        SwarmMode::Audit => "audit",
    };
    let trimmed = goal.trim();
    if trimmed.is_empty() {
        return format!(
            "<myriad_swarm_command mode=\"{mode_attr}\" state=\"status\">\n\
             Call `Swarm` with `action: \"status\"` to inspect current tasks, worker outputs, and Swarm Board events, summarize them concisely, and ask for the next objective.\n\
             </myriad_swarm_command>"
        );
    }

    let mut lines = vec![
        format!("<myriad_swarm_command mode=\"{mode_attr}\" plan_mode=\"{in_plan_mode}\">"),
        format!("Goal: {trimmed}"),
    ];
    if in_plan_mode {
        lines.push(
            "You are in read-only Plan mode: `Swarm` enforces read-only scouts/hunters (`worktree: false`).\n\
             1. Break the investigation into parallel read-only `Swarm` workers (`action: \"spawn\"`, `role: \"architect\"` or `\"cyber\"`).\n\
             2. Call `Swarm` (`action: \"wait\"`) to collect all worker reports.\n\
             3. Synthesize the findings into a concrete step-by-step plan and call `exit_plan_mode`."
                .into(),
        );
    } else {
        if !is_git_repo {
            lines.push(
                "Note: workspace is not a git repo — `Swarm` spawns in-place workers (pass `worktree: false`)."
                    .into(),
            );
        }
        lines.push(
            "Coordinate a multi-agent swarm using the `Swarm` tool:\n\
             1. Register tasks with `action: \"task_add\"` (with dependencies if staged).\n\
             2. Spawn specialized parallel workers with `action: \"spawn\"` (`role`: `architect` | `coder` | `cyber` | `verifier`; pass `worktree: false` for read-only scouts/reviewers).\n\
             3. Monitor with `action: \"status\"`, steer with `action: \"steer\"`, await results with `action: \"wait\"`, and verify+merge git worktree edits with `action: \"verify\"`."
                .into(),
        );
    }
    if mode == SwarmMode::Audit {
        lines.push(AUDIT_GUIDANCE.into());
    }
    lines.push("</myriad_swarm_command>".into());
    lines.join("\n")
}

/// Live snapshot of one worker's metadata, session log, and diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmWorkerSnapshot {
    pub id: String,
    pub title: String,
    pub model: String,
    pub status: TaskStatus,
    pub worktree: Option<String>,
    pub paused: bool,
    pub log: Vec<String>,
    pub diff: String,
}

/// Live snapshot of an in-process [`SwarmTool`] run (workers + board events).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SwarmSnapshot {
    pub workers: Vec<SwarmWorkerSnapshot>,
    pub board: Vec<BoardEvent>,
}

/// Read-only live handle for observing an in-process [`SwarmTool`].
#[derive(Clone)]
pub struct SwarmMonitor {
    runtime: Arc<SwarmRuntime>,
    in_place_board: Arc<Board>,
    in_place_workers: Arc<Mutex<HashMap<String, InPlaceHandle>>>,
    worktree_models: Arc<Mutex<HashMap<String, String>>>,
    outcomes: Arc<Mutex<HashMap<String, WorkerState>>>,
}

impl SwarmMonitor {
    /// Capture the current workers (with session logs & diffs) and board events.
    pub fn snapshot(&self) -> SwarmSnapshot {
        let outcomes = self.outcomes.lock().unwrap().clone();
        let wt_models = self.worktree_models.lock().unwrap().clone();
        let tasks = {
            let g = self.runtime.graph();
            g.tasks().cloned().collect::<Vec<_>>()
        };

        let mut workers = Vec::new();
        let mut seen = std::collections::BTreeSet::new();

        for task in tasks {
            seen.insert(task.id.clone());
            let (log, live_model, paused) = self
                .runtime
                .worker_log(&task.id, 0)
                .unwrap_or_else(|| (Vec::new(), String::new(), false));
            let model = if !live_model.is_empty() {
                live_model
            } else {
                wt_models.get(&task.id).cloned().unwrap_or_default()
            };
            let diff = self.runtime.worker_diff(&task.id).unwrap_or_default();
            let status = match outcomes.get(&task.id) {
                Some(WorkerState::Failed(_)) => TaskStatus::Failed,
                Some(WorkerState::Done(_)) if task.status != TaskStatus::Merged => {
                    TaskStatus::Waiting
                }
                Some(WorkerState::Running) => TaskStatus::Running,
                _ => task.status,
            };
            workers.push(SwarmWorkerSnapshot {
                id: task.id,
                title: task.title,
                model,
                status,
                worktree: task.worktree,
                paused,
                log,
                diff,
            });
        }

        let in_place_items: Vec<(String, String, String, Vec<String>)> = {
            let map = self.in_place_workers.lock().unwrap();
            map.iter()
                .map(|(id, handle)| {
                    (
                        id.clone(),
                        handle.title.clone(),
                        handle.model.clone(),
                        handle.log.snapshot(0),
                    )
                })
                .collect()
        };
        for (id, title, model, log) in in_place_items {
            if !seen.insert(id.clone()) {
                continue;
            }
            let status = match outcomes.get(&id) {
                Some(WorkerState::Running) => TaskStatus::Running,
                Some(WorkerState::Done(_)) => TaskStatus::Merged,
                Some(WorkerState::Failed(_)) => TaskStatus::Failed,
                None => TaskStatus::Pending,
            };
            workers.push(SwarmWorkerSnapshot {
                id,
                title,
                model,
                status,
                worktree: Some("in-place".into()),
                paused: false,
                log,
                diff: String::new(),
            });
        }

        workers.sort_by(|a, b| a.id.cmp(&b.id));

        let mut board = self.runtime.board_delta(0);
        board.extend(self.in_place_board.delta(0));
        board.sort_by_key(|e| e.seq);
        for (idx, event) in board.iter_mut().enumerate() {
            event.seq = (idx + 1) as u64;
        }

        SwarmSnapshot { workers, board }
    }
}

#[derive(Clone, Debug)]
enum WorkerState {
    Running,
    Done(String),
    Failed(String),
}

struct InPlaceHandle {
    title: String,
    model: String,
    kill: watch::Sender<bool>,
    mailbox: Mailbox,
    log: WorkerLog,
}

/// Callback resolving `model` / `model:effort` / `provider/model[:effort]` into a [`ModelSlot`].
pub type WorkerModelResolver = Arc<dyn Fn(&str) -> anyhow::Result<ModelSlot> + Send + Sync>;

/// Model-callable `Swarm` tool backed by `SwarmRuntime` (git worktree) and
/// in-place read-only scouts, with hard Plan-mode read-only enforcement.
pub struct SwarmTool {
    workspace: PathBuf,
    provider: Arc<dyn Provider>,
    default_model: String,
    profile_dirs: Vec<PathBuf>,
    plan_mode: Arc<AtomicBool>,
    resolver: Option<WorkerModelResolver>,
    active_slot: Option<Arc<RwLock<ModelSlot>>>,
    runtime: Arc<SwarmRuntime>,
    in_place_board: Arc<Board>,
    in_place_workers: Arc<Mutex<HashMap<String, InPlaceHandle>>>,
    worktree_models: Arc<Mutex<HashMap<String, String>>>,
    outcomes: Arc<Mutex<HashMap<String, WorkerState>>>,
}

impl SwarmTool {
    pub fn new(
        workspace: impl Into<PathBuf>,
        provider: Arc<dyn Provider>,
        default_model: impl Into<String>,
        profile_dirs: Vec<PathBuf>,
        plan_mode: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        let workspace = workspace.into();
        let verifier = Verifier::new(vec![CheckSpec::new("diff-check", "git diff --check")]);
        let runtime = Arc::new(SwarmRuntime::new(&workspace, verifier)?);
        Ok(Self {
            workspace,
            provider,
            default_model: default_model.into(),
            profile_dirs,
            plan_mode,
            resolver: None,
            active_slot: None,
            runtime,
            in_place_board: Arc::new(Board::new()),
            in_place_workers: Arc::new(Mutex::new(HashMap::new())),
            worktree_models: Arc::new(Mutex::new(HashMap::new())),
            outcomes: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Return a cloneable [`SwarmMonitor`] for live UI observation.
    pub fn monitor(&self) -> SwarmMonitor {
        SwarmMonitor {
            runtime: Arc::clone(&self.runtime),
            in_place_board: Arc::clone(&self.in_place_board),
            in_place_workers: Arc::clone(&self.in_place_workers),
            worktree_models: Arc::clone(&self.worktree_models),
            outcomes: Arc::clone(&self.outcomes),
        }
    }

    /// Attach a cross-provider / auto-routed model resolver for spawned workers.
    pub fn with_model_resolver(mut self, resolver: WorkerModelResolver) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Track the live active leader [`ModelSlot`] when workers omit `model`.
    pub fn with_active_slot(mut self, slot: Arc<RwLock<ModelSlot>>) -> Self {
        self.active_slot = Some(slot);
        self
    }

    fn resolve_worker_slot(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> anyhow::Result<ModelSlot> {
        let explicit_effort = effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(raw) = model.map(str::trim).filter(|s| !s.is_empty()) else {
            if let Some(live) = &self.active_slot {
                let mut slot = live.read().unwrap().clone();
                if explicit_effort.is_some() {
                    slot.reasoning_effort = explicit_effort;
                }
                return Ok(slot);
            }
            return Ok(
                ModelSlot::new(Arc::clone(&self.provider), &self.default_model)
                    .with_effort(explicit_effort),
            );
        };
        let mut slot = match &self.resolver {
            Some(resolver) => resolver(raw)?,
            None => {
                let spec = ModelSpec::parse(raw)?;
                ModelSlot::new(Arc::clone(&self.provider), spec.model)
                    .with_effort(spec.reasoning_effort)
            }
        };
        if explicit_effort.is_some() {
            slot.reasoning_effort = explicit_effort;
        }
        Ok(slot)
    }

    fn is_git_repo(&self) -> bool {
        self.workspace.join(".git").exists()
    }

    fn build_worker_agent(
        &self,
        work_dir: &Path,
        role: Option<&str>,
        slot: &ModelSlot,
        read_only: bool,
    ) -> Agent {
        let mut system = SystemPrompt::new();
        if let Some(role_name) = role
            && let Ok(instructions) = load_profile_from(&self.profile_dirs, role_name)
        {
            system = system.role(role_name, instructions);
        }
        if let Some(rules) = discover_project_rules(work_dir) {
            system = system.project_rules(rules);
        }
        system = system.dynamic(format!("Worker directory: {}", work_dir.display()));

        let mut options = AgentOptions::new(&slot.model);
        options.system = system.render();
        options.reasoning_effort = slot.reasoning_effort.clone();

        let mut agent = Agent::new(
            Arc::clone(&slot.provider),
            ToolRegistry::core(),
            ToolContext::new(work_dir),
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
        agent
    }

    fn spawn_in_place(
        &self,
        task_id: String,
        prompt: String,
        role: Option<String>,
        slot: ModelSlot,
        read_only: bool,
    ) -> ToolResult {
        let model_label = slot.display_label();
        let agent = self.build_worker_agent(&self.workspace, role.as_deref(), &slot, read_only);
        let mailbox = Mailbox::new();
        let rx = mailbox.register(&task_id);
        let (kill_tx, kill_rx) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(false);
        let (_model_tx, model_rx) = watch::channel(agent.model().to_string());
        let log = WorkerLog::default();

        let title: String = prompt.chars().take(60).collect();
        self.in_place_workers.lock().unwrap().insert(
            task_id.clone(),
            InPlaceHandle {
                title,
                model: model_label.clone(),
                kill: kill_tx,
                mailbox,
                log: log.clone(),
            },
        );
        self.outcomes
            .lock()
            .unwrap()
            .insert(task_id.clone(), WorkerState::Running);
        self.in_place_board.publish(
            "worker.spawned",
            Some(&task_id),
            format!(
                "in-place ({}) role={} model={model_label}",
                if read_only { "read-only" } else { "full" },
                role.as_deref().unwrap_or("default")
            ),
        );

        let ctx = WorkerContext {
            task_id: task_id.clone(),
            worktree: Worktree {
                path: self.workspace.clone(),
                branch: "in-place".into(),
            },
            mailbox: rx,
            kill: kill_rx,
            pause: pause_rx,
            model: model_rx,
            log,
        };
        let outcomes = Arc::clone(&self.outcomes);
        let board = Arc::clone(&self.in_place_board);
        tokio::spawn(async move {
            match AgentWorker::new(agent).run(ctx, prompt).await {
                Ok(output) => {
                    outcomes
                        .lock()
                        .unwrap()
                        .insert(task_id.clone(), WorkerState::Done(output));
                    board.publish("worker.done", Some(&task_id), "completed");
                }
                Err(err) => {
                    let msg = err.to_string();
                    outcomes
                        .lock()
                        .unwrap()
                        .insert(task_id.clone(), WorkerState::Failed(msg.clone()));
                    board.publish("worker.failed", Some(&task_id), msg);
                }
            }
        });

        ToolResult::ok(format!(
            "spawned in-place worker `{}` (model={}, read_only={read_only}); call Swarm(action=\"wait\") to collect output",
            "ok", model_label
        ))
    }

    fn spawn_worktree(
        &self,
        task_id: String,
        prompt: String,
        role: Option<String>,
        slot: ModelSlot,
    ) -> ToolResult {
        {
            let mut graph = self.runtime.graph();
            if graph.get(&task_id).is_none() {
                graph.add(&task_id, prompt.chars().take(60).collect::<String>(), vec![]);
            }
        }
        let branch = format!("worker/{task_id}");
        let model_label = slot.display_label();
        self.worktree_models
            .lock()
            .unwrap()
            .insert(task_id.clone(), model_label.clone());
        let profile_dirs = self.profile_dirs.clone();
        let outcomes = Arc::clone(&self.outcomes);
        let id_for_outcome = task_id.clone();

        outcomes
            .lock()
            .unwrap()
            .insert(task_id.clone(), WorkerState::Running);

        let spawn_res = self.runtime.spawn_worker(
            &task_id,
            &branch,
            Some("lead"),
            move |ctx| async move {
                let mut system = SystemPrompt::new();
                if let Some(role_name) = role.as_deref()
                    && let Ok(instructions) = load_profile_from(&profile_dirs, role_name)
                {
                    system = system.role(role_name, instructions);
                }
                if let Some(rules) = discover_project_rules(&ctx.worktree.path) {
                    system = system.project_rules(rules);
                }
                system = system.dynamic(format!("Worktree: {}", ctx.worktree.path.display()));

                let mut options = AgentOptions::new(&slot.model);
                options.system = system.render();
                options.reasoning_effort = slot.reasoning_effort;

                let agent = Agent::new(
                    slot.provider,
                    ToolRegistry::core(),
                    ToolContext::new(&ctx.worktree.path),
                    options,
                );
                let result = AgentWorker::new(agent).run(ctx, prompt).await;
                match &result {
                    Ok(text) => {
                        outcomes
                            .lock()
                            .unwrap()
                            .insert(id_for_outcome, WorkerState::Done(text.clone()));
                    }
                    Err(err) => {
                        outcomes
                            .lock()
                            .unwrap()
                            .insert(id_for_outcome, WorkerState::Failed(err.to_string()));
                    }
                }
                result
            },
        );

        match spawn_res {
            Ok(_) => ToolResult::ok(format!(
                "spawned worktree worker `{task_id}` on branch `{branch}` (model={model_label}); call Swarm(action=\"wait\") to collect output"
            )),
            Err(err) => {
                self.outcomes
                    .lock()
                    .unwrap()
                    .insert(task_id, WorkerState::Failed(err.to_string()));
                ToolResult::error(err.to_string())
            }
        }
    }
}

#[async_trait]
impl Tool for SwarmTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Swarm".into(),
            description: "Coordinate parallel swarm workers (`task_add`, `spawn`, `status`, `wait`, `steer`, `verify`, `kill`). In Plan mode, `spawn` is restricted to read-only scouts and `verify` is disabled.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["task_add", "spawn", "status", "wait", "steer", "verify", "kill"],
                        "description": "Swarm operation to perform."
                    },
                    "task_id": { "type": "string", "description": "Task / worker identifier." },
                    "title": { "type": "string", "description": "Short task title (for task_add)." },
                    "deps": { "type": "array", "items": { "type": "string" }, "description": "Dependency task IDs (for task_add)." },
                    "prompt": { "type": "string", "description": "Worker assignment prompt (for spawn)." },
                    "role": { "type": "string", "enum": ["architect", "coder", "cyber", "verifier"], "description": "Optional worker profile." },
                    "model": { "type": "string", "description": "Optional model spec: 'model', 'model:effort', or cross-provider 'provider/model[:effort]'." },
                    "reasoning_effort": { "type": "string", "enum": ["off", "low", "medium", "high", "max"] },
                    "worktree": { "type": "boolean", "description": "Use isolated git worktree (forced false in Plan mode)." },
                    "instruction": { "type": "string", "description": "Steering instruction (for steer)." },
                    "target": { "type": "string", "description": "Target git branch for verify+merge (default main)." },
                    "timeout_secs": { "type": "integer", "description": "Wait timeout in seconds (default 120)." }
                },
                "required": ["action"]
            }),
        }
    }

    async fn run(&self, _ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(action) = input.get("action").and_then(Value::as_str) else {
            return ToolResult::error("missing `action`");
        };
        let in_plan_mode = self.plan_mode.load(Ordering::SeqCst);

        match action {
            "task_add" => {
                let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
                    return ToolResult::error("`task_add` requires `task_id`");
                };
                let title = input
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(task_id);
                let deps: Vec<String> = input
                    .get("deps")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                self.runtime.add_task(task_id, title, deps);
                ToolResult::ok(format!("task `{task_id}` added"))
            }
            "spawn" => {
                let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
                    return ToolResult::error("`spawn` requires `task_id`");
                };
                let Some(prompt) = input.get("prompt").and_then(Value::as_str) else {
                    return ToolResult::error("`spawn` requires `prompt`");
                };
                let role = input.get("role").and_then(Value::as_str).map(str::to_string);
                let model = input.get("model").and_then(Value::as_str).map(str::to_string);
                let effort = input
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let requested_wt = input
                    .get("worktree")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);

                let slot = match self.resolve_worker_slot(model.as_deref(), effort.as_deref()) {
                    Ok(slot) => slot,
                    Err(err) => return ToolResult::error(err.to_string()),
                };

                // Hard Plan-mode guardrail: force read-only in-place scouts.
                let use_worktree = !in_plan_mode && requested_wt && self.is_git_repo();
                if use_worktree {
                    self.spawn_worktree(task_id.to_string(), prompt.to_string(), role, slot)
                } else {
                    self.spawn_in_place(
                        task_id.to_string(),
                        prompt.to_string(),
                        role,
                        slot,
                        in_plan_mode,
                    )
                }
            }
            "status" => {
                let graph_tasks: Vec<_> = {
                    let g = self.runtime.graph();
                    g.tasks().cloned().collect()
                };
                let outcomes = self.outcomes.lock().unwrap().clone();
                let mut report = serde_json::Map::new();
                report.insert("plan_mode".into(), json!(in_plan_mode));
                report.insert("tasks".into(), json!(graph_tasks));
                let worker_map: serde_json::Map<String, Value> = outcomes
                    .into_iter()
                    .map(|(k, v)| {
                        let val = match v {
                            WorkerState::Running => json!({ "state": "running" }),
                            WorkerState::Done(out) => json!({ "state": "done", "output": out }),
                            WorkerState::Failed(err) => json!({ "state": "failed", "error": err }),
                        };
                        (k, val)
                    })
                    .collect();
                report.insert("workers".into(), Value::Object(worker_map));
                report.insert(
                    "board".into(),
                    json!(self.runtime.board_delta(0)),
                );
                report.insert(
                    "in_place_board".into(),
                    json!(self.in_place_board.delta(0)),
                );
                ToolResult::ok(
                    serde_json::to_string_pretty(&Value::Object(report)).unwrap_or_default(),
                )
            }
            "wait" => {
                let target = input.get("task_id").and_then(Value::as_str).map(str::to_string);
                let timeout = input
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(120)
                    .min(600);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);

                loop {
                    let snapshot = self.outcomes.lock().unwrap().clone();
                    let done = match &target {
                        Some(id) => snapshot
                            .get(id)
                            .is_some_and(|s| !matches!(s, WorkerState::Running)),
                        None => {
                            !snapshot.is_empty()
                                && snapshot
                                    .values()
                                    .all(|s| !matches!(s, WorkerState::Running))
                        }
                    };
                    if done || tokio::time::Instant::now() >= deadline {
                        let mut out = serde_json::Map::new();
                        for (k, v) in snapshot {
                            if target.as_ref().is_some_and(|t| t != &k) {
                                continue;
                            }
                            let val = match v {
                                WorkerState::Running => json!({ "state": "running" }),
                                WorkerState::Done(text) => json!({ "state": "done", "output": text }),
                                WorkerState::Failed(err) => json!({ "state": "failed", "error": err }),
                            };
                            out.insert(k, val);
                        }
                        return ToolResult::ok(
                            serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default(),
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            "steer" => {
                let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
                    return ToolResult::error("`steer` requires `task_id`");
                };
                let Some(instruction) = input.get("instruction").and_then(Value::as_str) else {
                    return ToolResult::error("`steer` requires `instruction`");
                };
                let mut delivered = self.runtime.steer(task_id, instruction);
                let mut is_in_place = false;
                if !delivered
                    && let Some(handle) = self.in_place_workers.lock().unwrap().get(task_id)
                {
                    delivered = handle.mailbox.steer(task_id, "lead", instruction) > 0;
                    is_in_place = delivered;
                }
                if delivered {
                    if is_in_place {
                        self.in_place_board.publish(
                            "worker.steer",
                            Some(task_id),
                            format!("lead → {task_id}: {instruction}"),
                        );
                    }
                    ToolResult::ok(format!("steered `{task_id}`"))
                } else {
                    ToolResult::error(format!("no running worker `{task_id}`"))
                }
            }
            "verify" => {
                if in_plan_mode {
                    return ToolResult::error(
                        "`Swarm(action=\"verify\")` is disabled in Plan mode; call `exit_plan_mode` first",
                    );
                }
                let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
                    return ToolResult::error("`verify` requires `task_id`");
                };
                let target = input
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                match self.runtime.verify_and_merge(task_id, target) {
                    Ok(report) => ToolResult::ok(
                        serde_json::to_string_pretty(&json!({
                            "passed": report.passed(),
                            "diff_stat": report.diff_stat,
                            "checks": report.checks,
                        }))
                        .unwrap_or_default(),
                    ),
                    Err(err) => ToolResult::error(err.to_string()),
                }
            }
            "kill" => {
                let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
                    return ToolResult::error("`kill` requires `task_id`");
                };
                self.runtime.kill(task_id);
                if let Some(handle) = self.in_place_workers.lock().unwrap().get(task_id) {
                    let _ = handle.kill.send(true);
                    let _ = handle.log.snapshot(0);
                }
                ToolResult::ok(format!("killed `{task_id}`"))
            }
            other => ToolResult::error(format!("unknown Swarm action `{other}`")),
        }
    }
}

/// Quiet unused channel warning helper when needed.
#[allow(dead_code)]
fn _unused(_: mpsc::UnboundedSender<String>) {}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use async_trait::async_trait;
    use myriad_wire::{ChatRequest, EventStream, Result as WireResult, StreamEvent, Usage};

    use super::*;

    struct Scripted {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    #[async_trait]
    impl Provider for Scripted {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, request: ChatRequest) -> WireResult<EventStream> {
            self.requests.lock().unwrap().push(request);
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    #[tokio::test]
    async fn plan_mode_forces_read_only_scouts_and_blocks_verify() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(Scripted {
            scripts: Mutex::new(vec![vec![
                StreamEvent::TextDelta {
                    text: "scout findings".into(),
                },
                StreamEvent::Done {
                    stop_reason: myriad_wire::StopReason::EndTurn,
                    usage: Usage::default(),
                },
            ]]
            .into()),
            requests: Mutex::new(Vec::new()),
        });
        let plan_flag = Arc::new(AtomicBool::new(true));
        let tool = SwarmTool::new(dir.path(), provider.clone(), "m", vec![], plan_flag).unwrap();
        let ctx = ToolContext::new(dir.path());

        let verify_res = tool
            .run(&ctx, json!({ "action": "verify", "task_id": "t1" }))
            .await;
        assert!(verify_res.is_error);
        assert!(verify_res.content.contains("Plan mode"));

        let spawn_res = tool
            .run(
                &ctx,
                json!({
                    "action": "spawn",
                    "task_id": "scout-1",
                    "prompt": "inspect workspace",
                    "role": "architect"
                }),
            )
            .await;
        assert!(!spawn_res.is_error, "{}", spawn_res.content);
        assert!(spawn_res.content.contains("read_only=true"));

        let wait_res = tool
            .run(&ctx, json!({ "action": "wait", "task_id": "scout-1", "timeout_secs": 5 }))
            .await;
        assert!(!wait_res.is_error);
        assert!(wait_res.content.contains("scout findings"));

        let reqs = provider.requests.lock().unwrap();
        let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!tool_names.contains(&"Edit"));
        assert!(!tool_names.contains(&"Bash"));
        assert!(tool_names.contains(&"Read"));
    }

    #[test]
    fn builds_plan_and_audit_swarm_directives() {
        let plan_dir = build_swarm_directive(SwarmMode::General, "refactor auth", true, true);
        assert!(plan_dir.contains("plan_mode=\"true\""));
        assert!(plan_dir.contains("exit_plan_mode"));

        let audit_dir = build_swarm_directive(SwarmMode::Audit, "check parsers", true, false);
        assert!(audit_dir.contains("Hunt -> Refute -> Verify"));
        assert!(audit_dir.contains("<verdict>"));
    }

    #[tokio::test]
    async fn heterogeneous_workers_resolve_provider_model_and_effort() {
        let dir = tempfile::tempdir().unwrap();
        let lead = Arc::new(Scripted {
            scripts: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        });
        let worker_a = Arc::new(Scripted {
            scripts: Mutex::new(vec![vec![
                StreamEvent::TextDelta { text: "from A".into() },
                StreamEvent::Done {
                    stop_reason: myriad_wire::StopReason::EndTurn,
                    usage: Usage::default(),
                },
            ]]
            .into()),
            requests: Mutex::new(Vec::new()),
        });
        let worker_b = Arc::new(Scripted {
            scripts: Mutex::new(vec![vec![
                StreamEvent::TextDelta { text: "from B".into() },
                StreamEvent::Done {
                    stop_reason: myriad_wire::StopReason::EndTurn,
                    usage: Usage::default(),
                },
            ]]
            .into()),
            requests: Mutex::new(Vec::new()),
        });
        let wa = worker_a.clone();
        let wb = worker_b.clone();
        let resolver: WorkerModelResolver = Arc::new(move |raw: &str| {
            let spec = ModelSpec::parse(raw)?;
            let prov: Arc<dyn Provider> = match spec.provider.as_deref() {
                Some("deepseek") => wa.clone(),
                _ => wb.clone(),
            };
            Ok(ModelSlot::new(prov, spec.model).with_effort(spec.reasoning_effort))
        });

        let plan_flag = Arc::new(AtomicBool::new(true));
        let tool = SwarmTool::new(dir.path(), lead, "lead-m", vec![], plan_flag)
            .unwrap()
            .with_model_resolver(resolver);
        let ctx = ToolContext::new(dir.path());

        let r1 = tool
            .run(
                &ctx,
                json!({
                    "action": "spawn",
                    "task_id": "w1",
                    "prompt": "hunt",
                    "model": "deepseek/deepseek-reasoner:high"
                }),
            )
            .await;
        assert!(!r1.is_error, "{}", r1.content);

        let r2 = tool
            .run(
                &ctx,
                json!({
                    "action": "spawn",
                    "task_id": "w2",
                    "prompt": "scout",
                    "model": "opencode-go/deepseek-v4.1-flash:low"
                }),
            )
            .await;
        assert!(!r2.is_error, "{}", r2.content);

        let wait = tool
            .run(&ctx, json!({ "action": "wait", "timeout_secs": 5 }))
            .await;
        assert!(!wait.is_error);
        assert!(wait.content.contains("from A"));
        assert!(wait.content.contains("from B"));

        let req_a = worker_a.requests.lock().unwrap();
        assert_eq!(req_a[0].model, "deepseek-reasoner");
        assert_eq!(req_a[0].reasoning_effort.as_deref(), Some("high"));

        let req_b = worker_b.requests.lock().unwrap();
        assert_eq!(req_b[0].model, "deepseek-v4.1-flash");
        assert_eq!(req_b[0].reasoning_effort.as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn omitted_worker_model_tracks_live_active_slot() {
        let dir = tempfile::tempdir().unwrap();
        let initial = Arc::new(Scripted {
            scripts: Mutex::new(vec![].into()),
            requests: Mutex::new(Vec::new()),
        });
        let switched = Arc::new(Scripted {
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "from live slot".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: myriad_wire::StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ]]
                .into(),
            ),
            requests: Mutex::new(Vec::new()),
        });
        let active_slot = Arc::new(RwLock::new(ModelSlot::new(initial.clone(), "old-model")));
        let plan_flag = Arc::new(AtomicBool::new(false));
        let tool = SwarmTool::new(dir.path(), initial, "old-model", vec![], plan_flag)
            .unwrap()
            .with_active_slot(Arc::clone(&active_slot));
        let ctx = ToolContext::new(dir.path());

        *active_slot.write().unwrap() =
            ModelSlot::new(switched.clone(), "new-live-model").with_effort(Some("high".into()));

        let res = tool
            .run(
                &ctx,
                json!({ "action": "spawn", "task_id": "w1", "prompt": "check" }),
            )
            .await;
        assert!(!res.is_error, "{}", res.content);

        let wait = tool
            .run(&ctx, json!({ "action": "wait", "timeout_secs": 5 }))
            .await;
        assert!(!wait.is_error);
        assert!(wait.content.contains("from live slot"), "{}", wait.content);

        let req = switched.requests.lock().unwrap();
        assert_eq!(req[0].model, "new-live-model");
        assert_eq!(req[0].reasoning_effort.as_deref(), Some("high"));
    }

    #[tokio::test]
    async fn swarm_monitor_captures_workers_logs_and_board_events() {
        let dir = tempfile::tempdir().unwrap();
        let prov = Arc::new(Scripted {
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "scout result".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: myriad_wire::StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ]]
                .into(),
            ),
            requests: Mutex::new(Vec::new()),
        });
        let plan_flag = Arc::new(AtomicBool::new(true));
        let tool = SwarmTool::new(dir.path(), prov, "deepseek-chat", vec![], plan_flag).unwrap();
        let monitor = tool.monitor();
        let ctx = ToolContext::new(dir.path());

        let res = tool
            .run(
                &ctx,
                json!({ "action": "spawn", "task_id": "scout-1", "prompt": "inspect src" }),
            )
            .await;
        assert!(!res.is_error, "{}", res.content);

        let wait = tool
            .run(&ctx, json!({ "action": "wait", "timeout_secs": 5 }))
            .await;
        assert!(!wait.is_error);

        let snap = monitor.snapshot();
        assert_eq!(snap.workers.len(), 1);
        assert_eq!(snap.workers[0].id, "scout-1");
        assert_eq!(snap.workers[0].model, "deepseek-chat");
        assert!(!snap.workers[0].log.is_empty());
        assert!(!snap.board.is_empty());
    }
}
