//! Core single-agent runtime for Myriad.
//!
//! Provides the turn loop, branching JSONL session tree, compaction,
//! and role/profile loading.

pub mod agent;
pub mod artifacts;
pub mod compaction;
pub mod config;
pub mod control;
pub mod memory;
mod memory_runtime;
pub mod optimizer;
pub mod orchestrator;
pub mod project;
pub mod prompt;
pub mod routing;
pub mod session;
pub mod session_builder;
pub mod skills;
pub mod stream;
pub mod subagent;
pub mod vault;
pub mod watchdog;

pub use agent::{Agent, AgentEvent, AgentOptions, RevertOutcome, TurnOutcome};
pub use artifacts::ArtifactStore;
pub use config::{AgentConfig, Config, LimitsConfig, ProviderConfig, ProviderKind};
pub use myriad_wire::{
    ModelInfo, normalize_reasoning_effort, normalize_reasoning_efforts,
    validate_effort_against_levels, validate_reasoning_effort,
};
pub use orchestrator::{Guardrails, Mode, Orchestrator, OrchestratorError};
pub use project::{ProjectEntry, ProjectStore, project_id_for};
pub use session::{
    SessionMeta, SessionStore, SessionSummary, SessionTree, TurnCheckpoint, TurnView,
};
pub use session_builder::{attach_configured_extensions, build_tool_context, render_system_prompt};
pub use skills::{SkillSummary, discover_skills, format_skills_index};
pub use stream::{
    TranscriptItem, TurnEvent, history_to_transcript, result_preview, tool_diff, tool_summary,
};
pub use subagent::SubagentTool;
pub use vault::CredentialVault;

pub const CRATE_NAME: &str = "myriad-core";
