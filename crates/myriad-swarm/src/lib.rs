//! Swarm runtime for Myriad.
//!
//! Kernel primitives: task DAG, reactive mailbox with single-point steer,
//! git worktree pool and outcome-based verifier gate.

pub mod agent_worker;
pub mod board;
pub mod mailbox;
pub mod runtime;
pub mod task;
pub mod verifier;
pub mod worktree;

pub use agent_worker::AgentWorker;
pub use board::{Board, BoardEvent};
pub use mailbox::{Envelope, Mailbox, MessageKind};
pub use runtime::{SwarmRuntime, WorkerContext};
pub use task::{Task, TaskGraph, TaskId, TaskStatus};
pub use verifier::{CheckResult, CheckSpec, VerificationReport, Verifier};
pub use worktree::{Worktree, WorktreePool};

pub const CRATE_NAME: &str = "myriad-swarm";
