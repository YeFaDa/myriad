//! Terminal UI for Myriad.
//!
//! The TUI is a stateless client view: a worker board on the left, the
//! selected worker's live stream on the right, the swarm board and an input
//! line below. State handling and rendering are separated so they can be
//! unit-tested without a terminal.

pub mod app;
pub mod client;
pub mod diff;
pub mod render;
pub mod run;

pub use app::{App, AppAction, UiKey, WorkerStatus, WorkerView};
pub use client::DaemonClient;
pub use run::run;

pub const CRATE_NAME: &str = "myriad-tui";
