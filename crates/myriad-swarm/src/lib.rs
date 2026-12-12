//! Swarm runtime for Myriad.
//!
//! Kernel primitives: task DAG, reactive mailbox with single-point steer,
//! git worktree pool and outcome-based verifier gate.

pub mod agent_worker;
pub mod board;
pub mod cyber;
pub mod mailbox;
pub mod playbook;
pub mod runtime;
pub mod scheduler;
pub mod task;
pub mod tool;
pub mod verifier;
pub mod worktree;

pub use agent_worker::AgentWorker;
pub use board::{Board, BoardEvent};
pub use cyber::{
    Finding, Refutation, Severity, Verification, build_audit_graph, surviving_findings,
};
pub use mailbox::{Envelope, Mailbox, MessageKind};
pub use playbook::{PlaybookEntry, PlaybookStore, TrajectoryRecord};
pub use runtime::{SwarmRuntime, WorkerContext};
pub use scheduler::{SchedulePolicy, ScheduleReport, Scheduler};
pub use task::{Task, TaskGraph, TaskId, TaskStatus};
pub use tool::{
    SwarmMode, SwarmMonitor, SwarmSnapshot, SwarmTool, SwarmWorkerSnapshot, WorkerModelResolver,
    build_swarm_directive,
};
pub use verifier::{CheckResult, CheckSpec, VerificationReport, Verifier};
pub use worktree::{Worktree, WorktreePool};

pub const CRATE_NAME: &str = "myriad-swarm";
