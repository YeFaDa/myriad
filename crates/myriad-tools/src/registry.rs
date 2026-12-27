//! Tool trait, registry and result types.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::context::ToolContext;
use crate::hooks::HookDecision;
use crate::lsp::LspClient;

/// Description of a tool exposed to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Outcome of a tool invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// A callable tool.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Discovery changes schema visibility only. Dispatch policy remains separate.
    fn deferred(&self) -> bool {
        false
    }
    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult;
}

/// Fixed set of tools available to an agent.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Registered>,
    diagnostics: Vec<DiagnosticsConfig>,
}

struct Registered {
    spec: ToolSpec,
    tool: Box<dyn Tool>,
}
impl Registered {
    fn new(tool: Box<dyn Tool>) -> Self {
        Self {
            spec: tool.spec(),
            tool,
        }
    }
}

/// Post-edit LSP diagnostics configuration.
struct DiagnosticsConfig {
    client: Arc<Mutex<LspClient>>,
    language_id: String,
    extensions: Vec<String>,
}

impl DiagnosticsConfig {
    fn matches_path(&self, path: &std::path::Path) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        let ext = ext.to_ascii_lowercase();
        self.extensions
            .iter()
            .any(|candidate| candidate.trim_start_matches('.').eq_ignore_ascii_case(&ext))
    }
}

impl ToolRegistry {
    /// Registry containing the core tools.
    pub fn core() -> Self {
        Self {
            tools: crate::tools::core_tools()
                .into_iter()
                .map(Registered::new)
                .collect(),
            diagnostics: Vec::new(),
        }
    }

    /// Run LSP diagnostics after successful Edit/Write calls and append the
    /// result to the tool output.
    pub fn with_lsp_diagnostics(
        mut self,
        client: Arc<Mutex<LspClient>>,
        language_id: impl Into<String>,
    ) -> Self {
        self.add_lsp_diagnostics(client, language_id, Vec::new());
        self
    }

    /// Attach an LSP diagnostics provider filtered to `extensions` (empty = all files).
    pub fn add_lsp_diagnostics(
        &mut self,
        client: Arc<Mutex<LspClient>>,
        language_id: impl Into<String>,
        extensions: Vec<String>,
    ) {
        self.diagnostics.push(DiagnosticsConfig {
            client,
            language_id: language_id.into(),
            extensions,
        });
    }

    pub fn push(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(Registered::new(tool));
    }

    /// Insert `tool`, replacing any existing tool with the same name.
    pub fn insert_or_replace(&mut self, tool: Box<dyn Tool>) {
        let tool = Registered::new(tool);
        if let Some(slot) = self
            .tools
            .iter_mut()
            .find(|t| t.spec.name == tool.spec.name)
        {
            *slot = tool;
        } else {
            self.tools.push(tool);
        }
    }

    pub fn catalog(&self) -> impl Iterator<Item = (&ToolSpec, bool)> {
        self.tools
            .iter()
            .map(|entry| (&entry.spec, entry.tool.deferred()))
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|entry| entry.spec.clone()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools
            .iter()
            .map(|entry| entry.spec.name.clone())
            .collect()
    }

    /// Execute `name` with `input`, returning an error result when unknown.
    pub async fn execute(&self, ctx: &ToolContext, name: &str, input: Value) -> ToolResult {
        if let HookDecision::Deny(reason) = ctx.hooks().run_pre_tool_use(name, &input) {
            return ToolResult::error(format!("blocked by PreToolUse hook: {reason}"));
        }
        if let Some(approval) = ctx.approval()
            && let Err(reason) = approval.check(name, &input).await
        {
            return ToolResult::error(reason);
        }
        let result = match self.tools.iter().find(|entry| entry.spec.name == name) {
            Some(entry) => entry.tool.run(ctx, input.clone()).await,
            None => return ToolResult::error(format!("unknown tool `{name}`")),
        };
        if result.is_error || self.diagnostics.is_empty() {
            return result;
        }
        let target_paths: Vec<String> = match name {
            "Edit" | "Write" => input
                .get("path")
                .and_then(Value::as_str)
                .map(|p| vec![p.to_string()])
                .unwrap_or_default(),
            "apply_patch" => input
                .get("patch")
                .or_else(|| input.get("input"))
                .and_then(Value::as_str)
                .map(crate::tools::apply_patch::extract_written_paths)
                .unwrap_or_default(),
            _ => return result,
        };
        if target_paths.is_empty() {
            return result;
        }
        let mut collected = Vec::new();
        for raw_path in target_paths {
            let Ok(path) = ctx.resolve(&raw_path) else {
                continue;
            };
            let Ok(text) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            for config in &self.diagnostics {
                if !config.matches_path(&path) {
                    continue;
                }
                let mut client = config.client.lock().await;
                if client
                    .open(&path, &text, &config.language_id)
                    .await
                    .is_err()
                {
                    continue;
                }
                if let Ok(diagnostics) = client.diagnostics(&path, Duration::from_secs(10)).await {
                    for diagnostic in diagnostics {
                        collected.push(format!(
                            "{}:{}:{} severity {:?}: {}\n",
                            ctx.display(&path),
                            diagnostic.line + 1,
                            diagnostic.character + 1,
                            diagnostic.severity,
                            diagnostic.message
                        ));
                    }
                }
            }
        }
        if !collected.is_empty() {
            let mut content = result.content;
            content.push_str("\n\n[LSP diagnostics]\n");
            for line in collected {
                content.push_str(&line);
            }
            ToolResult {
                content,
                is_error: false,
            }
        } else {
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mock_lsp(dir: &std::path::Path) -> std::path::PathBuf {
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
        send({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":uri,"diagnostics":[{"range":{"start":{"line":0,"character":4},"end":{"line":0,"character":8}},"severity":2,"message":"mock diagnostic"}]}})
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
    async fn appends_lsp_diagnostics_after_write() {
        let dir = tempfile::tempdir().unwrap();
        let script = mock_lsp(dir.path());
        let mut client = LspClient::spawn("python3", &[script.to_str().unwrap()])
            .await
            .unwrap();
        client.initialize(dir.path()).await.unwrap();
        let client = Arc::new(Mutex::new(client));
        let registry = ToolRegistry::core().with_lsp_diagnostics(client.clone(), "rust");
        let ctx = ToolContext::new(dir.path());

        let result = registry
            .execute(
                &ctx,
                "Write",
                json!({"path": "a.rs", "content": "fn main() {}\n"}),
            )
            .await;
        assert!(!result.is_error);
        assert!(
            result.content.contains("[LSP diagnostics]"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("mock diagnostic"),
            "{}",
            result.content
        );

        drop(registry);
        let Ok(client) = Arc::try_unwrap(client) else {
            panic!("registry still holds the LSP client");
        };
        client.into_inner().shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn lsp_diagnostics_respect_extension_filter() {
        let dir = tempfile::tempdir().unwrap();
        let script = mock_lsp(dir.path());
        let mut client = LspClient::spawn("python3", &[script.to_str().unwrap()])
            .await
            .unwrap();
        client.initialize(dir.path()).await.unwrap();
        let client = Arc::new(Mutex::new(client));
        let mut registry = ToolRegistry::core();
        registry.add_lsp_diagnostics(client.clone(), "rust", vec![".rs".into()]);
        let ctx = ToolContext::new(dir.path());

        let md = registry
            .execute(
                &ctx,
                "Write",
                json!({"path": "README.md", "content": "# hi\n"}),
            )
            .await;
        assert!(!md.is_error);
        assert!(!md.content.contains("[LSP diagnostics]"), "{}", md.content);

        let rs = registry
            .execute(
                &ctx,
                "Write",
                json!({"path": "lib.rs", "content": "pub fn x() {}\n"}),
            )
            .await;
        assert!(!rs.is_error);
        assert!(rs.content.contains("[LSP diagnostics]"), "{}", rs.content);

        drop(registry);
        let Ok(client) = Arc::try_unwrap(client) else {
            panic!("registry still holds the LSP client");
        };
        client.into_inner().shutdown().await.unwrap();
    }
}
