//! Core single-agent runtime for Myriad.
//!
//! Provides the turn loop, branching JSONL session tree, compaction,
//! and role/profile loading.

pub mod agent;
pub mod artifacts;
pub mod compaction;
pub mod config;
pub mod control;
pub mod optimizer;
pub mod orchestrator;
pub mod prompt;
pub mod session;
pub mod stream;
pub mod subagent;
pub mod vault;

pub use agent::{Agent, AgentEvent, AgentOptions, RevertOutcome, TurnOutcome};
pub use artifacts::ArtifactStore;
pub use config::{AgentConfig, Config, LimitsConfig, ProviderConfig, ProviderKind};
pub use orchestrator::{Guardrails, Mode, Orchestrator, OrchestratorError};
pub use session::{SessionMeta, SessionStore, SessionSummary, SessionTree, TurnCheckpoint, TurnView};
pub use stream::{TranscriptItem, TurnEvent, history_to_transcript, result_preview, tool_diff, tool_summary};
pub use subagent::SubagentTool;
pub use vault::CredentialVault;

pub const CRATE_NAME: &str = "myriad-core";
