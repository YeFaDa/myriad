//! `Grep`: regex search across workspace files.

use async_trait::async_trait;
use ignore::WalkBuilder;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const DEFAULT_MAX_RESULTS: usize = 100;

pub struct Grep;

#[async_trait]
impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Grep".into(),
            description: "Search file contents with a regular expression, respecting .gitignore."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string", "description": "Directory or file to search (relative to workspace, or an absolute/~ path; default: workspace root)." },
                    "glob": { "type": "string", "description": "Only search files matching this glob, e.g. `*.rs`." },
                    "case_sensitive": { "type": "boolean", "default": true },
                    "max_results": { "type": "integer", "default": 100 }
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(pattern) = input.get("pattern").and_then(Value::as_str) else {
            return ToolResult::error("missing `pattern`");
        };
        let case_sensitive = input
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_results = input
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_RESULTS as u64) as usize;

        let regex = match RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()
        {
            Ok(regex) => regex,
            Err(error) => return ToolResult::error(format!("invalid regex: {error}")),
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
        let file_glob = match input.get("glob").and_then(Value::as_str) {
            Some(glob) => match globset::Glob::new(glob) {
                Ok(glob) => Some(glob.compile_matcher()),
                Err(error) => return ToolResult::error(format!("invalid glob: {error}")),
            },
            None => None,
        };

        let mut out = String::new();
        let mut hits = 0;
        'files: for entry in WalkBuilder::new(&base).build().flatten() {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let path = entry.path();
            if let Some(matcher) = &file_glob
                && !matcher.is_match(path)
            {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                if regex.is_match(line) {
                    out.push_str(&format!(
                        "{}:{}: {}\n",
                        ctx.display(path),
                        index + 1,
                        truncate(line, 300)
                    ));
                    hits += 1;
                    if hits >= max_results {
                        out.push_str(&format!("\u{2026} stopped after {max_results} matches\n"));
                        break 'files;
                    }
                }
            }
        }
        if hits == 0 {
            return ToolResult::ok("no matches");
        }
        ToolResult::ok(out)
    }
}

fn truncate(line: &str, max: usize) -> &str {
    if line.len() <= max {
        return line;
    }
    let mut end = max;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

/// Convenience for tests and callers that need a compiled regex.
pub fn compile(pattern: &str) -> Result<Regex, regex::Error> {
    Regex::new(pattern)
}
