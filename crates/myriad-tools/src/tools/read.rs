//! `Read`: read a file range with line numbers and truncation.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const DEFAULT_LIMIT: usize = 2000;
const MAX_LINE_LEN: usize = 2000;

pub struct Read;

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Read".into(),
            description:
                "Read a text file with line numbers. Supports offset/limit for large files.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path relative to the workspace root." },
                    "offset": { "type": "integer", "description": "1-based first line to return." },
                    "limit": { "type": "integer", "description": "Maximum lines to return (default 2000)." }
                },
                "required": ["path"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(path) = input.get("path").and_then(Value::as_str) else {
            return ToolResult::error("missing `path`");
        };
        let path = match ctx.resolve(path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return ToolResult::error(format!("cannot read `{}`: {error}", ctx.display(&path)));
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let offset = input
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let lines: Vec<&str> = text.lines().collect();
        if offset > lines.len() {
            return ToolResult::ok(format!(
                "`{}` has {} lines; offset {offset} is past the end",
                ctx.display(&path),
                lines.len()
            ));
        }
        let end = (offset - 1 + limit).min(lines.len());
        let mut out = String::new();
        for (index, line) in lines[offset - 1..end].iter().enumerate() {
            let number = offset + index;
            if line.len() > MAX_LINE_LEN {
                out.push_str(&format!("{number:>6}\t{}\u{2026}\n", &line[..MAX_LINE_LEN]));
            } else {
                out.push_str(&format!("{number:>6}\t{line}\n"));
            }
        }
        if end < lines.len() {
            out.push_str(&format!(
                "\u{2026} {} more lines (use offset={} to continue)\n",
                lines.len() - end,
                end + 1
            ));
        }
        ToolResult::ok(out)
    }
}
