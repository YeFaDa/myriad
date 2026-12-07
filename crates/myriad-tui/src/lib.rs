//! Terminal UI for Myriad.
//!
//! The TUI is a stateless view over two event sources: the async session
//! driver (streaming turn events) and `myriadd` (swarm board, worker streams
//! and worktree diffs). Keys become [`Effect`]s, events update [`App`], and
//! rendering is a pure function of that state, so every rule is unit-testable
//! without a terminal.

pub mod app;
pub mod client;
pub mod diff;
pub mod markdown;
pub mod render;
pub mod run;
pub mod theme;
pub mod wrap;

pub use app::{
    App, COMMANDS, Effect, FilePicker, Focus, Input, Item, LOGIN_PROVIDERS, Modal, NoticeLevel,
    Palette, Rail, ToolState, UiEvent, UiKey, WorkerStatus, WorkerView,
};
pub use client::{DaemonClient, WorkerLogUpdate};
pub use run::{Session, run};

pub const CRATE_NAME: &str = "myriad-tui";
