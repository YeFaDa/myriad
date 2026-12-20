//! `Bash`: sandboxed shell command execution with timeout and truncation.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_OUTPUT: usize = 30_000;

pub struct Bash;

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Bash".into(),
            description: "Run a shell command in the workspace root. Returns combined stdout/stderr and the exit code.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "Timeout in milliseconds (default 120000)." }
                },
                "required": ["command"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(command) = input.get("command").and_then(Value::as_str) else {
            return ToolResult::error("missing `command`");
        };
        let timeout = Duration::from_millis(
            input
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TIMEOUT_MS),
        );

        let mut builder = Command::new("bash");
        builder
            .arg("-c")
            .arg(command)
            .current_dir(ctx.root())
            .kill_on_drop(true);
        if let Some(scratch) = ctx.scratch_dir() {
            let _ = std::fs::create_dir_all(scratch);
            builder.env("MYRIAD_SCRATCH_DIR", scratch);
        }
        if let Some(sandbox) = ctx.sandbox() {
            let mut effective = sandbox.clone();
            if effective.mode == crate::sandbox::SandboxMode::WorkspaceWrite {
                if let Some(scratch) = ctx.scratch_dir()
                    && !effective.writable_roots.iter().any(|r| r == scratch)
                {
                    effective.writable_roots.push(scratch.to_path_buf());
                }
                for path in ctx.read_write_roots() {
                    if !effective.writable_roots.iter().any(|r| r == &path) {
                        effective.writable_roots.push(path);
                    }
                }
            }
            if let Err(error) = effective.apply_to(builder.as_std_mut()) {
                return ToolResult::error(format!("sandbox setup failed: {error}"));
            }
        }
        let child = builder.output();

        match tokio::time::timeout(timeout, child).await {
            Err(_) => {
                ToolResult::error(format!("command timed out after {}ms", timeout.as_millis()))
            }
            Ok(Err(error)) => ToolResult::error(format!("failed to spawn command: {error}")),
            Ok(Ok(output)) => {
                let mut text = String::new();
                text.push_str(&String::from_utf8_lossy(&output.stdout));
                text.push_str(&String::from_utf8_lossy(&output.stderr));
                if text.len() > MAX_OUTPUT {
                    let mut end = MAX_OUTPUT;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    text.push_str("\n\u{2026} output truncated");
                }
                let code = output.status.code().unwrap_or(-1);
                if !output.status.success() {
                    return ToolResult {
                        content: format!("exit code {code}\n{text}"),
                        is_error: true,
                    };
                }
                ToolResult::ok(format!("exit code 0\n{text}"))
            }
        }
    }
}
