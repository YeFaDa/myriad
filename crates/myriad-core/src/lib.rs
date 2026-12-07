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

pub use agent::{Agent, AgentEvent, AgentOptions, TurnOutcome};
pub use artifacts::ArtifactStore;
pub use config::{AgentConfig, Config, LimitsConfig, ProviderConfig, ProviderKind};
pub use orchestrator::{Guardrails, Mode, Orchestrator, OrchestratorError};
pub use session::SessionTree;

pub const CRATE_NAME: &str = "myriad-core";
