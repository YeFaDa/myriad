//! `Edit`: precise context-based replacement.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

pub struct Edit;

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Edit".into(),
            description: "Replace an exact snippet in a file. `old_string` must match exactly once unless `replace_all` is true. A checkpoint is saved first.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" },
                    "replace_all": { "type": "boolean", "default": false }
                },
                "required": ["path", "old_string", "new_string"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let (Some(path), Some(old), Some(new)) = (
            input.get("path").and_then(Value::as_str),
            input.get("old_string").and_then(Value::as_str),
            input.get("new_string").and_then(Value::as_str),
        ) else {
            return ToolResult::error("missing `path`, `old_string` or `new_string`");
        };
        let replace_all = input
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if old.is_empty() {
            return ToolResult::error("`old_string` must not be empty");
        }
        let path = match ctx.resolve(path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(error) => {
                return ToolResult::error(format!("cannot read `{}`: {error}", ctx.display(&path)));
            }
        };
        let matches = text.matches(old).count();
        if matches == 0 {
            return ToolResult::error(format!(
                "`old_string` not found in `{}`",
                ctx.display(&path)
            ));
        }
        if matches > 1 && !replace_all {
            return ToolResult::error(format!(
                "`old_string` matches {matches} times in `{}`; provide more context or set replace_all",
                ctx.display(&path)
            ));
        }
        let checkpoint = match ctx.checkpoints().save(&path) {
            Ok(checkpoint) => checkpoint,
            Err(error) => return ToolResult::error(format!("checkpoint failed: {error}")),
        };
        let updated = if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        if let Err(error) = tokio::fs::write(&path, updated).await {
            return ToolResult::error(format!("cannot write `{}`: {error}", ctx.display(&path)));
        }
        let mut message = format!(
            "Replaced {} occurrence(s) in `{}`",
            if replace_all { matches } else { 1 },
            ctx.display(&path)
        );
        if let Some(checkpoint) = checkpoint {
            message.push_str(&format!(" (checkpoint: {})", checkpoint.display()));
        }
        ToolResult::ok(message)
    }
}
