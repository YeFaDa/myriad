//! Minimal on-demand LSP client: spawn a language server, open a document
//! and collect its diagnostics. Uses `Content-Length` framing.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

/// One diagnostic reported by a language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: u32,
    pub character: u32,
    pub severity: Option<u8>,
    pub message: String,
}

/// A running language server.
pub struct LspClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl LspClient {
    /// Spawn a server, e.g. `("rust-analyzer", &[])`.
    pub async fn spawn(command: &str, args: &[&str]) -> anyhow::Result<Self> {
        let mut child = tokio::process::Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning LSP server `{command}`"))?;
        let stdin = child.stdin.take().context("LSP stdin")?;
        let stdout = child.stdout.take().context("LSP stdout")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        })
    }

    /// `initialize` handshake + `initialized` notification.
    pub async fn initialize(&mut self, root: &Path) -> anyhow::Result<Value> {
        let result = self
            .request(
                "initialize",
                json!({
                    "processId": null,
                    "rootUri": uri(root),
                    "capabilities": { "textDocument": { "publishDiagnostics": {} } },
                }),
            )
            .await?;
        self.notify("initialized", json!({})).await?;
        Ok(result)
    }

    /// Open a document in memory.
    pub async fn open(&mut self, path: &Path, text: &str, language_id: &str) -> anyhow::Result<()> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri(path),
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                },
            }),
        )
        .await
    }

    /// Wait for `publishDiagnostics` for `path`.
    pub async fn diagnostics(
        &mut self,
        path: &Path,
        timeout: Duration,
    ) -> anyhow::Result<Vec<Diagnostic>> {
        let wanted = uri(path);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for diagnostics");
            }
            let message = tokio::time::timeout(remaining, self.read_message())
                .await
                .context("LSP diagnostics timed out")??;
            if message.get("method").and_then(Value::as_str)
                != Some("textDocument/publishDiagnostics")
            {
                continue;
            }
            let params = &message["params"];
            if params.get("uri").and_then(Value::as_str) != Some(wanted.as_str()) {
                continue;
            }
            let diagnostics = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| Diagnostic {
                            line: item["range"]["start"]["line"].as_u64().unwrap_or(0) as u32,
                            character: item["range"]["start"]["character"].as_u64().unwrap_or(0)
                                as u32,
                            severity: item["severity"].as_u64().map(|value| value as u8),
                            message: item["message"].as_str().unwrap_or_default().to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Ok(diagnostics);
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let message = self.read_message().await?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                bail!("LSP error: {error}");
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    pub async fn notify(&mut self, method: &str, params: Value) -> anyhow::Result<()> {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn write(&mut self, value: &Value) -> anyhow::Result<()> {
        let body = serde_json::to_vec(value)?;
        self.stdin
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        self.stdin.write_all(&body).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn read_message(&mut self) -> anyhow::Result<Value> {
        let mut content_length = None;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).await?;
            if read == 0 {
                bail!("LSP server closed stdout");
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length:") {
                content_length = Some(value.trim().parse::<usize>()?);
            }
        }
        let length = content_length.context("missing Content-Length header")?;
        let mut body = vec![0u8; length];
        self.stdout.read_exact(&mut body).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// Graceful shutdown and reap.
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        let _ = self.request("shutdown", Value::Null).await;
        let _ = self.notify("exit", Value::Null).await;
        drop(self.stdin);
        let _ = self.child.wait().await;
        Ok(())
    }
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// Convenience: a Rust file's diagnostics with rust-analyzer.
pub async fn rust_diagnostics(
    root: &Path,
    file: &Path,
    text: &str,
) -> anyhow::Result<Vec<Diagnostic>> {
    let mut client = LspClient::spawn("rust-analyzer", &[]).await?;
    client.initialize(root).await?;
    client.open(file, text, "rust").await?;
    let diagnostics = client
        .diagnostics(file, Duration::from_secs(30))
        .await
        .unwrap_or_default();
    client.shutdown().await?;
    Ok(diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_server(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("mock_lsp.py");
        std::fs::write(
            &path,
            r#"
import sys, json
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        line = line.strip()
        if not line: break
        k, v = line.split(b":", 1)
        headers[k.strip().lower()] = v.strip()
    return json.loads(sys.stdin.buffer.read(int(headers[b"content-length"])))
def send(msg):
    data = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(data) + data)
    sys.stdout.buffer.flush()
for msg in iter(read_msg, None):
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"capabilities":{"textDocumentSync":1}}})
    elif method == "textDocument/didOpen":
        uri = msg["params"]["textDocument"]["uri"]
        send({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":uri,"diagnostics":[{"range":{"start":{"line":1,"character":2},"end":{"line":1,"character":5}},"severity":1,"message":"mock diagnostic"}]}})
    elif method == "shutdown":
        send({"jsonrpc":"2.0","id":mid,"result":None})
    elif method == "exit":
        break
"#,
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn collects_diagnostics_from_server() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let script = mock_server(dir.path());
        let mut client = LspClient::spawn("python3", &[script.to_str().unwrap()])
            .await
            .unwrap();
        client.initialize(dir.path()).await.unwrap();
        client.open(&file, "fn main() {}\n", "rust").await.unwrap();
        let diagnostics = client
            .diagnostics(&file, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "mock diagnostic");
        assert_eq!(diagnostics[0].line, 1);
        assert_eq!(diagnostics[0].severity, Some(1));
        client.shutdown().await.unwrap();
    }
}
