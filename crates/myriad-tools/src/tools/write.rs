//! `Write`: create or fully overwrite a file.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

pub struct Write;

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Write".into(),
            description:
                "Create a new file or fully overwrite an existing one. A checkpoint is saved first."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let (Some(path), Some(content)) = (
            input.get("path").and_then(Value::as_str),
            input.get("content").and_then(Value::as_str),
        ) else {
            return ToolResult::error("missing `path` or `content`");
        };
        let path = match ctx.resolve(path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        let checkpoint = match ctx.checkpoints().save(&path) {
            Ok(checkpoint) => checkpoint,
            Err(error) => return ToolResult::error(format!("checkpoint failed: {error}")),
        };
        if let Some(parent) = path.parent()
            && let Err(error) = tokio::fs::create_dir_all(parent).await
        {
            return ToolResult::error(format!("cannot create `{}`: {error}", parent.display()));
        }
        if let Err(error) = tokio::fs::write(&path, content).await {
            return ToolResult::error(format!("cannot write `{}`: {error}", ctx.display(&path)));
        }
        let mut message = format!("Wrote {} bytes to `{}`", content.len(), ctx.display(&path));
        if let Some(checkpoint) = checkpoint {
            message.push_str(&format!(" (checkpoint: {})", checkpoint.display()));
        }
        ToolResult::ok(message)
    }
}
