//! `Glob`: fast file discovery by pattern.

use async_trait::async_trait;
use ignore::WalkBuilder;
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const MAX_RESULTS: usize = 200;

pub struct Glob;

#[async_trait]
impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Glob".into(),
            description: "Find files by glob pattern (e.g. `**/*.rs`), respecting .gitignore."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string", "description": "Directory to search (relative to workspace, or an absolute/~ path; default: workspace root)." }
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(pattern) = input.get("pattern").and_then(Value::as_str) else {
            return ToolResult::error("missing `pattern`");
        };
        let matcher = match globset::Glob::new(pattern) {
            Ok(glob) => glob.compile_matcher(),
            Err(error) => return ToolResult::error(format!("invalid glob: {error}")),
        };
        let base = match input.get("path").and_then(Value::as_str) {
            Some(path) => match ctx.resolve_read(path) {
                Ok(path) => path,
                Err(error) => return ToolResult::error(error.to_string()),
            },
            None => ctx.root().to_path_buf(),
        };
        if base.is_dir() {
            ctx.record_read_dir(&base);
        } else if base.is_file() {
            ctx.record_read_file(&base);
        }

        let mut matches: Vec<String> = Vec::new();
        for entry in WalkBuilder::new(&base).build().flatten() {
            if entry.file_type().is_some_and(|kind| kind.is_file())
                && (entry
                    .path()
                    .strip_prefix(&base)
                    .is_ok_and(|rel| matcher.is_match(rel))
                    || matcher.is_match(entry.path()))
            {
                matches.push(ctx.display(entry.path()));
                if matches.len() >= MAX_RESULTS {
                    break;
                }
            }
        }
        if matches.is_empty() {
            return ToolResult::ok("no files matched");
        }
        matches.sort();
        ToolResult::ok(matches.join("\n"))
    }
}
