//! Core single-agent runtime for Myriad.
//!
//! Provides the turn loop, branching JSONL session tree, compaction,
//! and role/profile loading.

pub mod agent;
pub mod config;
pub mod prompt;

pub use agent::{Agent, AgentEvent, AgentOptions, TurnOutcome};
pub use config::{AgentConfig, Config, ProviderConfig, ProviderKind};

pub const CRATE_NAME: &str = "myriad-core";
