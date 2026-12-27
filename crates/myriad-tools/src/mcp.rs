//! Minimal MCP (Model Context Protocol) client over stdio.
//!
//! Servers speak newline-delimited JSON-RPC 2.0. The client supports the
//! lifecycle used by agents: `initialize`, `tools/list`, `tools/call`.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Tool advertised by an MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// A running MCP server process.
pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl McpClient {
    /// Spawn an MCP server, e.g. `("npx", &["-y", "@modelcontextprotocol/server-filesystem"])`.
    pub async fn spawn(command: &str, args: &[&str]) -> anyhow::Result<Self> {
        Self::spawn_with_env(command, args, &std::collections::BTreeMap::new()).await
    }

    /// Spawn an MCP server with extra environment variables.
    pub async fn spawn_with_env(
        command: &str,
        args: &[&str],
        env: &std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<Self> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning MCP server `{command}`"))?;
        let stdin = child.stdin.take().context("MCP server stdin")?;
        let stdout = child.stdout.take().context("MCP server stdout")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    /// Perform the MCP handshake.
    pub async fn initialize(&mut self) -> anyhow::Result<Value> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "myriad", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(result)
    }

    /// List the server's tools.
    pub async fn list_tools(&mut self) -> anyhow::Result<Vec<McpTool>> {
        let result = self.request("tools/list", json!({})).await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .map(|tool| McpTool {
                        name: tool
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        input_schema: tool
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({ "type": "object" })),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(tools)
    }

    /// Invoke one tool.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Send a JSON-RPC notification (no response expected).
    pub async fn notify(&mut self, method: &str, params: Value) -> anyhow::Result<()> {
        self.write(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    /// Send a request and wait for the matching response id.
    pub async fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let line = tokio::time::timeout(DEFAULT_TIMEOUT, self.stdout.next_line())
                .await
                .context("MCP request timed out")??
                .context("MCP server closed stdout")?;
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&line)?;
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // notification or unrelated response
            }
            if let Some(error) = value.get("error") {
                anyhow::bail!("MCP error: {error}");
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn write(&mut self, value: Value) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        self.stdin.write_all(&line).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    /// Close stdin and reap the server.
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        drop(self.stdin);
        let _ = self.child.wait().await;
        Ok(())
    }
}

/// Adapts one MCP tool into the native [`Tool`] interface.
pub struct McpToolAdapter {
    exposed_name: String,
    tool: McpTool,
    client: Arc<Mutex<McpClient>>,
}

impl McpToolAdapter {
    pub fn new(tool: McpTool, client: Arc<Mutex<McpClient>>) -> Self {
        Self {
            exposed_name: tool.name.clone(),
            tool,
            client,
        }
    }

    pub fn with_prefix(prefix: &str, tool: McpTool, client: Arc<Mutex<McpClient>>) -> Self {
        let exposed_name = if prefix.trim().is_empty() {
            tool.name.clone()
        } else {
            format!("{}__{}", prefix.trim(), tool.name)
        };
        Self {
            exposed_name,
            tool,
            client,
        }
    }
}

#[async_trait::async_trait]
impl Tool for McpToolAdapter {
    fn deferred(&self) -> bool {
        true
    }
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.exposed_name.clone(),
            description: self.tool.description.clone(),
            input_schema: self.tool.input_schema.clone(),
        }
    }

    async fn run(&self, _ctx: &ToolContext, input: Value) -> ToolResult {
        let mut client = self.client.lock().await;
        match client.call_tool(&self.tool.name, input).await {
            Ok(result) => {
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| result.to_string());
                ToolResult {
                    content: text,
                    is_error: result
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }
            }
            Err(error) => ToolResult::error(error.to_string()),
        }
    }
}

/// Register every tool advertised by an MCP server into `registry`.
pub async fn register_mcp_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: Arc<Mutex<McpClient>>,
) -> anyhow::Result<Vec<String>> {
    register_mcp_tools_prefixed(registry, "", client).await
}

/// Register every tool advertised by an MCP server into `registry` under
/// `<prefix>__<tool>` (or `<tool>` when `prefix` is empty).
pub async fn register_mcp_tools_prefixed(
    registry: &mut crate::registry::ToolRegistry,
    prefix: &str,
    client: Arc<Mutex<McpClient>>,
) -> anyhow::Result<Vec<String>> {
    let tools = client.lock().await.list_tools().await?;
    let mut names = Vec::with_capacity(tools.len());
    for tool in tools {
        let adapter = McpToolAdapter::with_prefix(prefix, tool, client.clone());
        names.push(adapter.spec().name);
        registry.insert_or_replace(Box::new(adapter));
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a tiny MCP server and return its path.
    fn mock_server(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("mock_mcp.py");
        std::fs::write(
            &path,
            r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {}, "serverInfo": {"name": "mock", "version": "0"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": msg["params"]["arguments"].get("text", "")}]}
    else:
        result = {}
    if mid is not None:
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)
"#,
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn speaks_mcp_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let script = mock_server(dir.path());
        let mut client = McpClient::spawn("python3", &[script.to_str().unwrap()])
            .await
            .unwrap();

        let info = client.initialize().await.unwrap();
        assert_eq!(info["serverInfo"]["name"], "mock");

        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].input_schema["type"], "object");

        let result = client
            .call_tool("echo", json!({"text": "hi"}))
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "hi");
        client.shutdown().await.unwrap();
    }
}
