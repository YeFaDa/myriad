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
use futures_util::FutureExt;
use myriad_core::agent::{Agent, AgentOptions};
use myriad_core::orchestrator::{ModelSlot, ModelSpec};
use myriad_core::prompt::{SystemPrompt, discover_project_rules, load_profile_from};
use myriad_tools::registry::Tool;
use myriad_tools::{SandboxPolicy, ToolContext, ToolRegistry, ToolResult, ToolSpec};
use myriad_wire::Provider;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::agent_worker::AgentWorker;
use crate::board::BoardEvent;

const DEFAULT_WORKER_TIMEOUT_SECS: u64 = 1200;
const WORKER_MAX_REPEATED_CALLS: usize = 3;
const WORKER_MAX_CONSECUTIVE_ERRORS: usize = 5;
use crate::mailbox::Mailbox;
use crate::runtime::{SwarmRuntime, WorkerContext, WorkerLog};
use crate::task::TaskStatus;
use crate::verifier::Verifier;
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SwarmWorkerSnapshot {
    pub id: String,
    pub title: String,
    pub model: String,
    pub status: TaskStatus,
    pub worktree: Option<String>,
    pub paused: bool,
    pub log: Vec<String>,
    /// Seq cursor of the last line in `log` (0 = no lines yet); pass as
    /// `since` to fetch only newer lines incrementally.
    pub log_cursor: u64,
    pub diff: String,
}

impl Default for SwarmWorkerSnapshot {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            model: String::new(),
            status: TaskStatus::Pending,
            worktree: None,
            paused: false,
            log: Vec::new(),
            log_cursor: 0,
            diff: String::new(),
        }
    }
}

/// Live snapshot of an in-process [`SwarmTool`] run (workers + board events).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SwarmSnapshot {
    pub workers: Vec<SwarmWorkerSnapshot>,
    pub board: Vec<BoardEvent>,
}

/// Read-only live handle for observing an in-process [`SwarmTool`].
#[derive(Clone)]
pub struct SwarmMonitor {
    plan_mode: Arc<AtomicBool>,
    runtime: Arc<SwarmRuntime>,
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
            let (log, log_cursor, live_model, paused) = self
                .runtime
                .worker_log(&task.id, 0)
                .unwrap_or_else(|| (Vec::new(), 0, String::new(), false));
            let model = if !live_model.is_empty() {
                live_model
            } else {
                wt_models.get(&task.id).cloned().unwrap_or_default()
            };
            let diff = self.runtime.worker_diff(&task.id).unwrap_or_default();
            let status = match outcomes.get(&task.id) {
                Some(WorkerState::Failed(_)) => TaskStatus::Failed,
                Some(WorkerState::Done(_)) if task.status == TaskStatus::Running => {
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
                log_cursor,
                diff,
            });
        }

        let in_place_items: Vec<(String, String, String, Vec<String>, u64)> = {
            let map = self.in_place_workers.lock().unwrap();
            map.iter()
                .map(|(id, handle)| {
                    (
                        id.clone(),
                        handle.title.clone(),
                        handle.model.clone(),
                        handle.log.snapshot(0),
                        handle.log.cursor(),
                    )
                })
                .collect()
        };
        for (id, title, model, log, log_cursor) in in_place_items {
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
                log_cursor,
                diff: String::new(),
            });
        }

        workers.sort_by(|a, b| a.id.cmp(&b.id));

        // One shared board (in-place workers publish into the runtime
        // board): seqs are a single monotonic space, so `since` cursors
        // never skip or replay. The old merge renumbered two independent
        // seq spaces into 1..n on every snapshot, corrupting cursors.
        let board = self.runtime.board_delta(0);

        SwarmSnapshot { workers, board }
    }

    pub fn contains_worker(&self, task_id: &str) -> bool {
        self.runtime.graph().get(task_id).is_some()
            || self.in_place_workers.lock().unwrap().contains_key(task_id)
    }

    pub fn steer(&self, task_id: &str, instruction: &str) -> bool {
        if let Some(handle) = self.in_place_workers.lock().unwrap().get(task_id) {
            let delivered = handle.mailbox.steer(task_id, "lead", instruction) > 0;
            if delivered {
                self.runtime
                    .publish_board("worker.steered", Some(task_id), instruction);
            }
            return delivered;
        }
        self.runtime.steer(task_id, instruction)
    }

    pub fn pause(&self, task_id: &str) -> bool {
        self.runtime.pause(task_id)
    }

    pub fn resume(&self, task_id: &str) -> bool {
        self.runtime.resume(task_id)
    }

    pub fn set_model(&self, task_id: &str, model: &str) -> bool {
        self.runtime.set_model(task_id, model)
    }

    pub fn kill(&self, task_id: &str) -> bool {
        if let Some(handle) = self.in_place_workers.lock().unwrap().get(task_id) {
            let _ = handle.kill.send(true);
            self.runtime
                .publish_board("worker.killed", Some(task_id), "killed by user");
            return true;
        }
        if self.runtime.graph().get(task_id).is_some() {
            self.runtime.kill(task_id);
            return true;
        }
        false
    }

    pub async fn verify(&self, task_id: &str, target: &str) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !self.plan_mode.load(Ordering::SeqCst),
            "verification disabled in Plan mode"
        );
        anyhow::ensure!(
            matches!(
                self.outcomes.lock().unwrap().get(task_id),
                Some(WorkerState::Done(_))
            ),
            "worker did not complete successfully"
        );
        Ok(self.runtime.check(task_id, target, true).await?.passed())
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

/// Callback resolving a structured model selection (`provider/model` + effort) into a [`ModelSlot`].
pub type WorkerModelResolver = Arc<dyn Fn(&ModelSpec) -> anyhow::Result<ModelSlot> + Send + Sync>;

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
        let verifier = Verifier::configured(&workspace);
        Self::new_with_verifier(
            workspace,
            provider,
            default_model,
            profile_dirs,
            plan_mode,
            verifier,
        )
    }

    pub fn new_with_verifier(
        workspace: impl Into<PathBuf>,
        provider: Arc<dyn Provider>,
        default_model: impl Into<String>,
        profile_dirs: Vec<PathBuf>,
        plan_mode: Arc<AtomicBool>,
        verifier: Verifier,
    ) -> anyhow::Result<Self> {
        let workspace = workspace.into();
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
            in_place_workers: Arc::new(Mutex::new(HashMap::new())),
            worktree_models: Arc::new(Mutex::new(HashMap::new())),
            outcomes: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Return a cloneable [`SwarmMonitor`] for live UI observation.
    pub fn monitor(&self) -> SwarmMonitor {
        SwarmMonitor {
            plan_mode: self.plan_mode.clone(),
            runtime: Arc::clone(&self.runtime),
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
        let explicit_effort = effort.and_then(myriad_wire::normalize_reasoning_effort);
        let Some(raw) = model.map(str::trim).filter(|s| !s.is_empty()) else {
            if explicit_effort.is_some() {
                // No-model + explicit-effort must still go through the
                // resolver clamp (built from the active/default model)
                // instead of bypassing the catalog; fall back to the
                // normalized effort when no resolver is attached or it errs.
                if let Some(resolver) = &self.resolver {
                    let spec = if let Some(live) = &self.active_slot {
                        let live = live.read().unwrap().clone();
                        ModelSpec::new(live.model.clone())
                            .with_provider(live.provider_name.clone())
                            .with_effort(explicit_effort.clone())
                    } else {
                        ModelSpec::new(self.default_model.clone())
                            .with_provider(None)
                            .with_effort(explicit_effort.clone())
                    };
                    // A catalog resolver that rejects the explicit effort is
                    // an error, not a cue to fall through with the effort
                    // unclamped — propagate it so spawn reports the problem.
                    return resolver(&spec);
                }
            }
            if let Some(live) = &self.active_slot {
                let mut slot = live.read().unwrap().clone();
                if explicit_effort.is_some() {
                    slot.reasoning_effort = explicit_effort;
                }
                return Ok(slot);
            }
            return Ok(
                ModelSlot::new(Arc::clone(&self.provider), &self.default_model)
                    .with_effort(explicit_effort)
                    .with_provider_name(None),
            );
        };
        // Fold the explicit effort into the spec so a resolver that knows the
        // catalog can clamp it to the target model's advertised levels.
        let mut spec = ModelSpec::parse(raw)?;
        if explicit_effort.is_some() {
            spec.reasoning_effort = explicit_effort;
        }
        Ok(match &self.resolver {
            Some(resolver) => resolver(&spec)?,
            None => {
                // Without a resolver workers run on the lead's provider:
                // a foreign provider prefix must fail loudly instead of
                // silently mislabeling lead-provider requests.
                if let Some(prefix) = spec.provider.as_deref()
                    && prefix != self.provider.name()
                {
                    anyhow::bail!(
                        "model provider `{prefix}` does not match this agent's provider `{}`; workers run on the parent provider without a resolver",
                        self.provider.name()
                    );
                }
                ModelSlot::new(Arc::clone(&self.provider), spec.model)
                    .with_effort(spec.reasoning_effort)
                    .with_provider_name(spec.provider.clone())
            }
        })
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
        sandbox: Option<SandboxPolicy>,
        confine_reads: bool,
        max_rounds: Option<usize>,
        timeout_secs: u64,
    ) -> Agent {
        // Share the exact static base prompt + repo project rules across all
        // workers (and with the main agent) to maximize KV-cache reuse.
        let mut system = SystemPrompt::new();
        if let Some(rules) = discover_project_rules(&self.workspace) {
            system = system.project_rules(rules);
        }
        let mut suffix_parts = Vec::new();
        if let Some(role_name) = role
            && let Ok(instructions) = load_profile_from(&self.profile_dirs, role_name)
        {
            suffix_parts.push(format!("## Role: {role_name}\n\n{}", instructions.trim()));
        }
        suffix_parts.push(format!("Worker directory: {}", work_dir.display()));
        if read_only {
            suffix_parts.push("Worker mode: read-only scout (write tools are disabled at dispatch).".into());
        }

        let mut options = AgentOptions::new(&slot.model);
        options.system = system.render();
        options.max_tool_rounds = max_rounds;
        options.max_repeated_tool_calls = WORKER_MAX_REPEATED_CALLS;
        options.max_consecutive_error_rounds = WORKER_MAX_CONSECUTIVE_ERRORS;
        options.turn_timeout = Some(Duration::from_secs(timeout_secs));
        options.reasoning_effort = slot.reasoning_effort.clone();

        // Workers inherit the lead's sandbox policy: previously they got a
        // bare ToolContext, so a sandboxed lead spawned unsandboxed Bash.
        let mut worker_ctx = ToolContext::new(work_dir).with_confined_reads(confine_reads);
        if let Some(sandbox) = sandbox {
            worker_ctx = worker_ctx.with_sandbox(sandbox);
        }
        let mut agent = Agent::new(
            Arc::clone(&slot.provider),
            ToolRegistry::core(),
            worker_ctx,
            options,
        );
        agent.set_effort_levels(slot.effort_levels.clone());
        agent.set_context_limit(slot.context_limit);
        agent.set_turn_suffix(Some(suffix_parts.join("\n\n")));
        if read_only {
            agent.set_dispatch_allowlist(Some(vec![
                "Read".into(),
                "Grep".into(),
                "Symbols".into(),
                "Glob".into(),
                "web_search".into(),
                "web_fetch".into(),
                "context".into(),
            ]));
        }
        agent
    }

    fn spawn_in_place(
        &self,
        parent: &ToolContext,
        permit: tokio::sync::OwnedSemaphorePermit,
        task_id: String,
        prompt: String,
        role: Option<String>,
        slot: ModelSlot,
        read_only: bool,
        sandbox: Option<SandboxPolicy>,
        confine_reads: bool,
        max_rounds: Option<usize>,
        timeout_secs: u64,
    ) -> ToolResult {
        let model_label = slot.display_label();
        let mut agent = self.build_worker_agent(
            &self.workspace,
            role.as_deref(),
            &slot,
            read_only,
            sandbox,
            confine_reads,
            max_rounds,
            timeout_secs,
        );
        agent.inherit_worker_policy(parent);
        let mailbox = Mailbox::new();
        let rx = mailbox.register(&task_id);
        // Without a declared parent the mailbox `allowed()` gate rejects
        // every lead steer as a foreign sender.
        mailbox.set_parent(&task_id, "lead");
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
        self.runtime.publish_board(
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
        let runtime = Arc::clone(&self.runtime);
        let msg_task_id = task_id.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let result = std::panic::AssertUnwindSafe(AgentWorker::new(agent).run(ctx, prompt))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("worker task panicked")));
            match result {
                Ok(output) => {
                    outcomes
                        .lock()
                        .unwrap()
                        .insert(task_id.clone(), WorkerState::Done(output));
                    runtime.publish_board("worker.done", Some(&task_id), "completed");
                }
                Err(err) => {
                    let msg = err.to_string();
                    outcomes
                        .lock()
                        .unwrap()
                        .insert(task_id.clone(), WorkerState::Failed(msg.clone()));
                    runtime.publish_board("worker.failed", Some(&task_id), msg);
                }
            }
        });

        ToolResult::ok(format!(
            "spawned in-place worker `{msg_task_id}` (model={}, read_only={read_only}); call Swarm(action=\"wait\") to collect output",
            model_label
        ))
    }

    fn spawn_worktree(
        &self,
        parent: &ToolContext,
        permit: tokio::sync::OwnedSemaphorePermit,
        task_id: String,
        prompt: String,
        role: Option<String>,
        slot: ModelSlot,
        sandbox: Option<SandboxPolicy>,
        confine_reads: bool,
        max_rounds: Option<usize>,
        timeout_secs: u64,
    ) -> ToolResult {
        {
            let mut graph = self.runtime.graph();
            if graph.get(&task_id).is_none() {
                graph.add(
                    &task_id,
                    prompt.chars().take(60).collect::<String>(),
                    vec![],
                );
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

        let parent = parent.clone();
        let spawn_res =
            self.runtime
                .spawn_worker(&task_id, &branch, Some("lead"), move |ctx| async move {
                    let _permit = permit;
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
                    options.max_tool_rounds = max_rounds;
                    options.max_repeated_tool_calls = WORKER_MAX_REPEATED_CALLS;
                    options.max_consecutive_error_rounds = WORKER_MAX_CONSECUTIVE_ERRORS;
                    options.turn_timeout = Some(Duration::from_secs(timeout_secs));
                    options.reasoning_effort = slot.reasoning_effort;
                    let context_limit = slot.context_limit;

                    // Inherit the lead's sandbox policy (see build_worker_agent).
                    let mut worker_ctx =
                        ToolContext::new(&ctx.worktree.path).with_confined_reads(confine_reads);
                    if let Some(sandbox) = sandbox {
                        worker_ctx = worker_ctx.with_sandbox(sandbox);
                    }
                    let mut agent =
                        Agent::new(slot.provider, ToolRegistry::core(), worker_ctx, options);
                    agent.inherit_worker_policy(&parent);
                    agent.set_effort_levels(slot.effort_levels);
                    agent.set_context_limit(context_limit);
                    let result =
                        std::panic::AssertUnwindSafe(AgentWorker::new(agent).run(ctx, prompt))
                            .catch_unwind()
                            .await
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("worker task panicked")));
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
                });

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
        let effort_levels = "a level advertised for that model in the live catalog (names or numbers, e.g. low/high/max, 1/2/3)";
        ToolSpec {
            name: "Swarm".into(),
            description: "For competing approaches, spawn separate worktrees, check each without merging, compare reports, then verify only the chosen winner. Coordinate parallel swarm workers (`task_add`, `spawn`, `status`, `wait`, `steer`, `verify`, `kill`). In Plan mode, `spawn` is restricted to read-only scouts and `verify` is disabled.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["task_add", "spawn", "status", "wait", "steer", "check", "compare", "verify", "kill"],
                        "description": "Swarm operation to perform."
                    },
                    "task_id": { "type": "string", "description": "Task / worker identifier." },
                    "candidates":{"type":"array","items":{"type":"string"},"minItems":2,"maxItems":4,"description":"Finished worktree task IDs for compare. Checks integration without publishing."},
                    "title": { "type": "string", "description": "Short task title (for task_add)." },
                    "deps": { "type": "array", "items": { "type": "string" }, "description": "Dependency task IDs (for task_add)." },
                    "prompt": { "type": "string", "description": "Worker assignment prompt (for spawn)." },
                    "role": { "type": "string", "enum": ["architect", "coder", "cyber", "verifier"], "description": "Optional worker profile." },
                    "model": { "type": "string", "description": "Optional model id, optionally cross-provider as 'provider/model'. Pair with reasoning_effort for thinking depth." },
                    "reasoning_effort": { "type": "string", "description": format!("Optional reasoning effort ({effort_levels}); levels the target model does not advertise are dropped.") },
                    "worktree": { "type": "boolean", "description": "Use isolated git worktree (forced false in Plan mode)." },
                    "instruction": { "type": "string", "description": "Steering instruction (for steer)." },
                    "target": { "type": "string", "description": "Target git branch for verify+merge (default main)." },
                    "timeout_secs": { "type": "integer", "description": "Wait timeout in seconds (default 120)." },
                    "max_rounds": { "type": "integer", "description": "Optional per-turn worker tool-round cap (omit for unlimited, guarded by doom-loop, stagnation, and timeout).", "minimum": 1, "maximum": 500 },
                    "worker_timeout_secs": { "type": "integer", "description": "Optional worker wall-clock timeout in seconds for spawn (30-7200, default 1200).", "minimum": 30, "maximum": 7200 }
                },
                "required": ["action"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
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
                let role = input
                    .get("role")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let model = input
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let effort = input
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let requested_wt = input
                    .get("worktree")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let max_rounds = input
                    .get("max_rounds")
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0)
                    .map(|n| n.clamp(1, 500) as usize);
                let timeout_secs = input
                    .get("worker_timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WORKER_TIMEOUT_SECS)
                    .clamp(30, 7200);

                let slot = match self.resolve_worker_slot(model.as_deref(), effort.as_deref()) {
                    Ok(slot) => slot,
                    Err(err) => return ToolResult::error(err.to_string()),
                };

                // Hard Plan-mode guardrail: force read-only in-place scouts.
                let use_worktree = !in_plan_mode && requested_wt && self.is_git_repo();
                let sandbox = ctx.sandbox().cloned();
                let confine_reads = ctx.reads_confined();
                let Ok(permit) = ctx.budget.worker() else {
                    return ToolResult::error("shared worker limit reached");
                };
                if use_worktree {
                    self.spawn_worktree(
                        ctx,
                        permit,
                        task_id.to_string(),
                        prompt.to_string(),
                        role,
                        slot,
                        sandbox,
                        confine_reads,
                        max_rounds,
                        timeout_secs,
                    )
                } else {
                    self.spawn_in_place(
                        ctx,
                        permit,
                        task_id.to_string(),
                        prompt.to_string(),
                        role,
                        slot,
                        in_plan_mode,
                        sandbox,
                        confine_reads,
                        max_rounds,
                        timeout_secs,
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
                report.insert("board".into(), json!(self.runtime.board_delta(0)));
                ToolResult::ok(
                    serde_json::to_string_pretty(&Value::Object(report)).unwrap_or_default(),
                )
            }
            "wait" => {
                let target = input
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(id) = target.as_deref()
                    && !self.outcomes.lock().unwrap().contains_key(id)
                {
                    return ToolResult::error(format!("unknown swarm worker `{id}`"));
                }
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
                                WorkerState::Done(text) => {
                                    json!({ "state": "done", "output": text })
                                }
                                WorkerState::Failed(err) => {
                                    json!({ "state": "failed", "error": err })
                                }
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
                        self.runtime.publish_board(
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
            "compare" => {
                if in_plan_mode {
                    return ToolResult::error("comparison requires Execute mode");
                }
                let Some(ids) = input["candidates"].as_array() else {
                    return ToolResult::error("expected candidates");
                };
                let tasks: std::collections::BTreeSet<_> =
                    ids.iter().filter_map(Value::as_str).collect();
                if !(2..=4).contains(&ids.len())
                    || tasks.len() != ids.len()
                    || !tasks.iter().all(|id| {
                        matches!(
                            self.outcomes.lock().unwrap().get(*id),
                            Some(WorkerState::Done(_))
                        )
                    })
                {
                    return ToolResult::error("expected 2-4 distinct finished worktree workers");
                }
                let target = input["target"].as_str().unwrap_or("main");
                let mut reports = vec![];
                for id in tasks {
                    let report = match self.runtime.check(id, target, false).await {
                        Ok(r) => {
                            json!({"id":id,"passed":r.passed(),"diff_stat":r.diff_stat,"checks":r.checks})
                        }
                        Err(e) => json!({"id":id,"passed":false,"error":e.to_string()}),
                    };
                    reports.push(report);
                }
                reports.sort_by_key(|r| r["passed"] != true);
                ToolResult::ok(json!({"published":false,"candidates":reports}).to_string())
            }
            "check" | "verify" => {
                if in_plan_mode {
                    return ToolResult::error(
                        "`Swarm(action=\"verify\")` is disabled in Plan mode; call `exit_plan_mode` first",
                    );
                }
                let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
                    return ToolResult::error("`verify` requires `task_id`");
                };
                // Never verify-merge a worker that is still writing: its
                // in-flight edits would be committed unverified (or written
                // into a just-released worktree). Require a finished outcome
                // and pause the worker as a belt-and-braces stop.
                match self.outcomes.lock().unwrap().get(task_id).cloned() {
                    Some(WorkerState::Done(_)) => {}
                    Some(WorkerState::Running) => {
                        return ToolResult::error(format!(
                            "worker `{task_id}` is still running; wait for it to finish before verify"
                        ));
                    }
                    _ => {
                        return ToolResult::error(format!(
                            "no finished worker `{task_id}` to verify"
                        ));
                    }
                }
                let _ = self.runtime.pause(task_id);
                let target = input
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                match self
                    .runtime
                    .check(task_id, target, action == "verify")
                    .await
                {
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
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "scout findings".into(),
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
        assert!(
            spawn_res.content.contains("`scout-1`"),
            "{}",
            spawn_res.content
        );
        assert!(spawn_res.content.contains("read_only=true"));

        let wait_res = tool
            .run(
                &ctx,
                json!({ "action": "wait", "task_id": "scout-1", "timeout_secs": 5 }),
            )
            .await;
        assert!(!wait_res.is_error);
        assert!(wait_res.content.contains("scout findings"));

        let reqs = provider.requests.lock().unwrap();
        let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
        // Tool schemas stay identical across scouts and full workers to share KV cache.
        assert!(tool_names.contains(&"Edit"));
        assert!(tool_names.contains(&"Bash"));
        assert!(tool_names.contains(&"Read"));
        let tail = format!("{:?}", reqs[0].messages.last().unwrap());
        assert!(tail.contains("read-only scout"), "{tail}");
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
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "from A".into(),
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
        let worker_b = Arc::new(Scripted {
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::TextDelta {
                        text: "from B".into(),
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
        let wa = worker_a.clone();
        let wb = worker_b.clone();
        let resolver: WorkerModelResolver = Arc::new(move |spec: &ModelSpec| {
            let prov: Arc<dyn Provider> = match spec.provider.as_deref() {
                Some("deepseek") => wa.clone(),
                _ => wb.clone(),
            };
            Ok(ModelSlot::new(prov, spec.model.clone())
                .with_effort(spec.reasoning_effort.clone())
                .with_provider_name(spec.provider.clone()))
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
                    "model": "deepseek/deepseek-reasoner",
                    "reasoning_effort": "high"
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
                    "model": "opencode-go/deepseek-v4.1-flash",
                    // Effort travels as its own field, never in the model string.
                    "reasoning_effort": "xhigh"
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
        assert_eq!(req_b[0].reasoning_effort.as_deref(), Some("xhigh"));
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
    async fn omitted_model_explicit_effort_passes_through_resolver_clamp() {
        let dir = tempfile::tempdir().unwrap();
        let worker = Arc::new(Scripted {
            scripts: Mutex::new(
                vec![
                    vec![
                        StreamEvent::TextDelta { text: "one".into() },
                        StreamEvent::Done {
                            stop_reason: myriad_wire::StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                    vec![
                        StreamEvent::TextDelta { text: "two".into() },
                        StreamEvent::Done {
                            stop_reason: myriad_wire::StopReason::EndTurn,
                            usage: Usage::default(),
                        },
                    ],
                ]
                .into(),
            ),
            requests: Mutex::new(Vec::new()),
        });
        let w = worker.clone();
        let resolver: WorkerModelResolver = Arc::new(move |spec: &ModelSpec| {
            let prov: Arc<dyn Provider> = w.clone();
            // Simulated catalog clamp: only `high` is advertised.
            let effort = spec.reasoning_effort.clone().filter(|e| e == "high");
            Ok(ModelSlot::new(prov, spec.model.clone()).with_effort(effort))
        });
        let plan_flag = Arc::new(AtomicBool::new(true));
        let tool = SwarmTool::new(dir.path(), worker.clone(), "lead-m", vec![], plan_flag)
            .unwrap()
            .with_model_resolver(resolver);
        let ctx = ToolContext::new(dir.path());

        let r1 = tool
            .run(
                &ctx,
                json!({
                    "action": "spawn",
                    "task_id": "w1",
                    "prompt": "x",
                    "reasoning_effort": "max"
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
                    "prompt": "y",
                    "reasoning_effort": "high"
                }),
            )
            .await;
        assert!(!r2.is_error, "{}", r2.content);

        let wait = tool
            .run(&ctx, json!({ "action": "wait", "timeout_secs": 5 }))
            .await;
        assert!(!wait.is_error, "{}", wait.content);

        let reqs = worker.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].model, "lead-m");
        assert_eq!(reqs[0].reasoning_effort, None, "unsupported effort dropped");
        assert_eq!(reqs[1].reasoning_effort.as_deref(), Some("high"));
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

    #[test]
    fn worker_agent_has_deterministic_round_error_doom_loop_and_timeout_guards() {
        let dir = tempfile::tempdir().unwrap();
        let prov: Arc<dyn Provider> = Arc::new(Scripted {
            scripts: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        });
        let tool = SwarmTool::new(
            dir.path(),
            Arc::clone(&prov),
            "deepseek-chat",
            vec![],
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let slot = ModelSlot::new(prov, "deepseek-chat");
        let agent = tool.build_worker_agent(
            dir.path(),
            None,
            &slot,
            false,
            None,
            false,
            None,
            DEFAULT_WORKER_TIMEOUT_SECS,
        );
        assert_eq!(agent.options().max_tool_rounds, None);
        assert_eq!(agent.options().max_repeated_tool_calls, 3);
        assert_eq!(agent.options().max_consecutive_error_rounds, 5);
        assert_eq!(
            agent.options().turn_timeout,
            Some(Duration::from_secs(1200))
        );
    }
}
