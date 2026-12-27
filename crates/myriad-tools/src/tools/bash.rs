//! `Bash`: sandboxed shell command execution with live streaming output,
//! timeout, and truncation.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::context::{ToolContext, ToolProgress};
use crate::registry::{Tool, ToolResult, ToolSpec};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_OUTPUT: usize = 30_000;
const CHUNK_BYTES: usize = 4096;

pub struct Bash;

fn push_bounded(buf: &mut Vec<u8>, truncated: &mut bool, data: &[u8]) {
    if buf.len() >= MAX_OUTPUT {
        *truncated = true;
        return;
    }
    let remaining = MAX_OUTPUT - buf.len();
    if data.len() > remaining {
        buf.extend_from_slice(&data[..remaining]);
        *truncated = true;
    } else {
        buf.extend_from_slice(data);
    }
}

fn emit_chunk(ctx: &ToolContext, data: &[u8]) {
    if data.is_empty() || ctx.progress().is_none() {
        return;
    }
    let chunk = String::from_utf8_lossy(data).into_owned();
    ctx.emit_progress(ToolProgress {
        tool: "Bash".into(),
        source: ctx.active_tool_id().unwrap_or_default().to_string(),
        label: "output".into(),
        event: json!({
            "type": "tool_output",
            "chunk": chunk,
        }),
    });
}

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
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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
        let mut child = match builder.spawn() {
            Ok(child) => child,
            Err(error) => return ToolResult::error(format!("failed to spawn command: {error}")),
        };
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut out_buf: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut out_tmp = [0u8; CHUNK_BYTES];
        let mut err_tmp = [0u8; CHUNK_BYTES];

        let run_future = async {
            let mut out_open = stdout.is_some();
            let mut err_open = stderr.is_some();
            while out_open || err_open {
                tokio::select! {
                    res = async { stdout.as_mut().unwrap().read(&mut out_tmp).await }, if out_open => {
                        match res {
                            Ok(0) | Err(_) => out_open = false,
                            Ok(n) => {
                                let slice = &out_tmp[..n];
                                push_bounded(&mut out_buf, &mut truncated, slice);
                                emit_chunk(ctx, slice);
                            }
                        }
                    }
                    res = async { stderr.as_mut().unwrap().read(&mut err_tmp).await }, if err_open => {
                        match res {
                            Ok(0) | Err(_) => err_open = false,
                            Ok(n) => {
                                let slice = &err_tmp[..n];
                                push_bounded(&mut out_buf, &mut truncated, slice);
                                emit_chunk(ctx, slice);
                            }
                        }
                    }
                }
            }
            child.wait().await
        };

        match tokio::time::timeout(timeout, run_future).await {
            Err(_) => {
                let _ = child.kill().await;
                ToolResult::error(format!("command timed out after {}ms", timeout.as_millis()))
            }
            Ok(Err(error)) => ToolResult::error(format!("failed to wait for command: {error}")),
            Ok(Ok(status)) => {
                let mut text = String::from_utf8_lossy(&out_buf).into_owned();
                if truncated {
                    text.push_str("\n\u{2026} output truncated");
                }
                let code = status.code().unwrap_or(-1);
                if !status.success() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bash_streams_live_output_progress_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let ctx = ToolContext::new(dir.path())
            .with_progress(tx)
            .with_active_tool_id("call-bash-1");

        let result = Bash
            .run(&ctx, json!({ "command": "echo first; echo second >&2" }))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("first"));
        assert!(result.content.contains("second"));

        let mut streamed = String::new();
        while let Ok(progress) = rx.try_recv() {
            assert_eq!(progress.tool, "Bash");
            assert_eq!(progress.source, "call-bash-1");
            if progress.event["type"] == "tool_output" {
                streamed.push_str(progress.event["chunk"].as_str().unwrap_or(""));
            }
        }
        assert!(streamed.contains("first"), "streamed={streamed:?}");
        assert!(streamed.contains("second"), "streamed={streamed:?}");
    }
}
