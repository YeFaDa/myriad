//! Core tool layer for Myriad.
//!
//! Provides the core tools (Read, Edit, Write, apply_patch, Bash, Grep, Glob,
//! web_search, web_fetch), file checkpoints, sandbox integration, MCP, and
//! on-demand LSP support.

pub mod approval;
pub mod budget;
pub mod checkpoint;
pub mod context;
pub mod hooks;
pub mod lsp;
pub mod mcp;
pub mod registry;
pub mod sandbox;
pub mod tools;

pub use approval::{
    ApprovalDecision, ApprovalHandler, ApprovalMode, ApprovalPolicy, ApprovalRequest,
};
pub use checkpoint::{CheckpointStore, FileBackup, RestoreReport};
pub use context::ToolContext;
pub use hooks::{HookDecision, Hooks};
pub use lsp::{Diagnostic, LspClient};
pub use mcp::{
    McpClient, McpTool, McpToolAdapter, register_mcp_tools, register_mcp_tools_prefixed,
};
pub use registry::{ToolRegistry, ToolResult, ToolSpec};
pub use sandbox::{SandboxMode, SandboxPolicy};

pub const CRATE_NAME: &str = "myriad-tools";
