//! UI-facing turn protocol shared by every Myriad frontend.
//!
//! Frontends never consume [`AgentEvent`] directly. They consume [`TurnEvent`],
//! which adds what a UI actually needs — a one-line tool summary, a bounded
//! result preview, an inline diff for edits — plus the lifecycle events owned
//! by the driver (mode switch, usage, completion, error). The TUI and the Web
//! hub render the same stream, so both stay in sync with the kernel by
//! construction.

use serde::Serialize;
use serde_json::Value;

use crate::agent::AgentEvent;

/// Maximum number of result lines kept in a tool preview.
pub const PREVIEW_LINES: usize = 8;
/// Maximum number of characters kept in a tool preview.
pub const PREVIEW_CHARS: usize = 600;
/// Maximum number of diff lines synthesised from tool arguments.
pub const DIFF_LINES: usize = 240;

/// One incremental event of a turn, ready to be rendered or serialised.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    Thinking {
        text: String,
    },
    Text {
        text: String,
    },
    ToolStarted {
        id: String,
        name: String,
        summary: String,
        arguments: Value,
    },
    ToolFinished {
        id: String,
        name: String,
        summary: String,
        is_error: bool,
        preview: String,
        diff: Option<String>,
        bytes: usize,
    },
    Mode {
        mode: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    Done {
        stop_reason: String,
    },
    Error {
        message: String,
    },
}

impl TurnEvent {
    /// Derive the UI event for one kernel event.
    pub fn from_agent(event: AgentEvent) -> Self {
        match event {
            AgentEvent::TextDelta(text) => Self::Text { text },
            AgentEvent::ThinkingDelta(text) => Self::Thinking { text },
            AgentEvent::ToolCallStarted {
                id,
                name,
                arguments,
            } => Self::ToolStarted {
                summary: tool_summary(&name, &arguments),
                id,
                name,
                arguments,
            },
            AgentEvent::ToolCallFinished {
                id,
                name,
                arguments,
                result,
            } => Self::ToolFinished {
                summary: tool_summary(&name, &arguments),
                diff: tool_diff(&name, &arguments),
                preview: result_preview(&result.content),
                bytes: result.content.len(),
                is_error: result.is_error,
                id,
                name,
            },
        }
    }
}

/// Human label for a stop reason.
pub fn stop_reason_label(reason: &myriad_wire::StopReason) -> String {
    match reason {
        myriad_wire::StopReason::EndTurn => "end_turn".into(),
        myriad_wire::StopReason::ToolUse => "tool_use".into(),
        myriad_wire::StopReason::MaxTokens => "max_tokens".into(),
        myriad_wire::StopReason::Other(other) => other.clone(),
    }
}

/// One-line description of a tool call, e.g. `Edit(src/lib.rs) +2 −1`.
pub fn tool_summary(name: &str, arguments: &Value) -> String {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    match name {
        "Read" | "Edit" | "Write" => {
            let path = text("path").unwrap_or("?");
            match name {
                "Edit" => {
                    let removed = count_lines(text("old_string").unwrap_or_default());
                    let added = count_lines(text("new_string").unwrap_or_default());
                    format!("Edit({path}) +{added} \u{2212}{removed}")
                }
                "Write" => {
                    let bytes = text("content").map(str::len).unwrap_or(0);
                    format!("Write({path}) {bytes}B")
                }
                _ => format!("Read({path})"),
            }
        }
        "Bash" => format!("Bash({})", truncate(text("command").unwrap_or("?"), 72)),
        "Grep" => format!(
            "Grep({}{})",
            truncate(text("pattern").unwrap_or("?"), 48),
            text("path").map(|p| format!(" in {p}")).unwrap_or_default()
        ),
        "Glob" => format!("Glob({})", truncate(text("pattern").unwrap_or("?"), 48)),
        "web_search" => format!("web_search({})", truncate(text("query").unwrap_or("?"), 60)),
        "web_fetch" => format!("web_fetch({})", truncate(text("url").unwrap_or("?"), 72)),
        "Subagent" => {
            let role = text("role").unwrap_or("agent");
            format!(
                "Subagent({role}: {})",
                truncate(text("task").unwrap_or("?"), 56)
            )
        }
        "apply_patch" => summarise_apply_patch(text("patch").or_else(|| text("input"))),
        other => format!("{other}({})", truncate(first_string(arguments).unwrap_or(""), 48)),
    }
}

/// Bounded preview of a tool result: first lines, each clipped, total clipped.
pub fn result_preview(content: &str) -> String {
    let mut out = String::new();
    let mut lines = 0;
    for line in content.lines() {
        if lines == PREVIEW_LINES || out.len() >= PREVIEW_CHARS {
            out.push_str("\n\u{2026}");
            break;
        }
        if line.trim().is_empty() && lines == 0 {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&truncate(line, 200));
        lines += 1;
    }
    out
}

/// Synthesise a unified diff from the arguments of an edit-style tool call.
///
/// `Edit` carries both sides of the change, so a real line diff can be shown
/// before the result is even read back; `Write` has no previous content and
/// renders as a pure addition.
pub fn tool_diff(name: &str, arguments: &Value) -> Option<String> {
    let path = arguments.get("path").and_then(Value::as_str).unwrap_or("?");
    match name {
        "Edit" => {
            let old = arguments.get("old_string").and_then(Value::as_str)?;
            let new = arguments.get("new_string").and_then(Value::as_str)?;
            Some(render_diff(path, &line_diff(old, new)))
        }
        "Write" => {
            let content = arguments.get("content").and_then(Value::as_str)?;
            let added: Vec<(char, String)> = content
                .lines()
                .map(|line| ('+', line.to_string()))
                .collect();
            Some(render_diff(path, &added))
        }
        "apply_patch" => {
            let patch = arguments
                .get("patch")
                .or_else(|| arguments.get("input"))
                .and_then(Value::as_str)?;
            render_apply_patch_diff(patch)
        }
        _ => None,
    }
}

fn render_diff(path: &str, changes: &[(char, String)]) -> String {
    let mut out = format!("--- a/{path}\n+++ b/{path}\n@@\n");
    let mut emitted = 0;
    let mut skipped = 0;
    for (marker, line) in changes {
        if emitted == DIFF_LINES {
            skipped += 1;
            continue;
        }
        out.push(*marker);
        out.push_str(line);
        out.push('\n');
        emitted += 1;
    }
    if skipped > 0 {
        out.push_str(&format!("\u{2026} {skipped} more diff lines\n"));
    }
    out
}

/// Longest-common-subsequence line diff; falls back to replace-all when the
/// inputs are too large for the quadratic table.
fn line_diff(old: &str, new: &str) -> Vec<(char, String)> {
    const MAX_CELLS: usize = 400 * 400;
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    if old_lines.len() * new_lines.len() > MAX_CELLS {
        let mut out: Vec<(char, String)> = old_lines
            .iter()
            .map(|line| ('-', (*line).to_string()))
            .collect();
        out.extend(new_lines.iter().map(|line| ('+', (*line).to_string())));
        return out;
    }

    let (rows, cols) = (old_lines.len() + 1, new_lines.len() + 1);
    let mut table = vec![0u32; rows * cols];
    for i in (0..old_lines.len()).rev() {
        for j in (0..new_lines.len()).rev() {
            table[i * cols + j] = if old_lines[i] == new_lines[j] {
                table[(i + 1) * cols + j + 1] + 1
            } else {
                table[(i + 1) * cols + j].max(table[i * cols + j + 1])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old_lines.len() && j < new_lines.len() {
        if old_lines[i] == new_lines[j] {
            out.push((' ', old_lines[i].to_string()));
            i += 1;
            j += 1;
        } else if table[(i + 1) * cols + j] >= table[i * cols + j + 1] {
            out.push(('-', old_lines[i].to_string()));
            i += 1;
        } else {
            out.push(('+', new_lines[j].to_string()));
            j += 1;
        }
    }
    out.extend(old_lines[i..].iter().map(|line| ('-', (*line).to_string())));
    out.extend(new_lines[j..].iter().map(|line| ('+', (*line).to_string())));
    out
}

fn count_lines(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.lines().count() }
}

fn summarise_apply_patch(patch: Option<&str>) -> String {
    let Some(patch) = patch else {
        return "apply_patch(...)".into();
    };
    let mut files: Vec<&str> = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in patch.lines() {
        let trimmed = line.trim();
        if let Some(p) = trimmed
            .strip_prefix("*** Add File: ")
            .or_else(|| trimmed.strip_prefix("*** Update File: "))
            .or_else(|| trimmed.strip_prefix("*** Delete File: "))
        {
            let p = p.trim();
            if !p.is_empty() && !files.contains(&p) {
                files.push(p);
            }
        } else if !trimmed.starts_with("*** ") && !trimmed.starts_with("@@") {
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
    }
    match files.as_slice() {
        [] => "apply_patch(...)".into(),
        [only] => format!("apply_patch({only}) +{added} \u{2212}{removed}"),
        [first, ..] => format!(
            "apply_patch({} files: {first}, \u{2026}) +{added} \u{2212}{removed}",
            files.len()
        ),
    }
}

fn render_apply_patch_diff(patch: &str) -> Option<String> {
    let mut out = String::new();
    let mut emitted = 0usize;
    let mut skipped = 0usize;
    let mut push_line = |line: &str| {
        if emitted >= DIFF_LINES {
            skipped += 1;
        } else {
            out.push_str(line);
            out.push('\n');
            emitted += 1;
        }
    };

    for line in patch.lines() {
        let trimmed = line.trim();
        if matches!(trimmed, "*** Begin Patch" | "*** End Patch" | "<<EOF" | "<<'EOF'" | "<<\"EOF\"" | "EOF")
            || trimmed.starts_with("*** Environment ID: ")
        {
            continue;
        }
        if let Some(path) = trimmed.strip_prefix("*** Add File: ") {
            let p = path.trim();
            push_line("--- /dev/null");
            push_line(&format!("+++ b/{p}"));
            push_line("@@");
        } else if let Some(path) = trimmed.strip_prefix("*** Delete File: ") {
            let p = path.trim();
            push_line(&format!("--- a/{p}"));
            push_line("+++ /dev/null");
        } else if let Some(path) = trimmed.strip_prefix("*** Update File: ") {
            let p = path.trim();
            push_line(&format!("--- a/{p}"));
            push_line(&format!("+++ b/{p}"));
        } else if let Some(dest) = trimmed.strip_prefix("*** Move to: ") {
            push_line(&format!("+++ b/{}", dest.trim()));
        } else if trimmed == "*** End of File" {
            continue;
        } else if trimmed.starts_with("@@") {
            push_line(trimmed);
        } else if line.starts_with(['+', '-', ' ']) {
            push_line(line);
        }
    }

    if out.is_empty() {
        return None;
    }
    if skipped > 0 {
        out.push_str(&format!("\u{2026} {skipped} more diff lines\n"));
    }
    Some(out)
}

fn first_string(value: &Value) -> Option<&str> {
    value
        .as_object()?
        .values()
        .find_map(|value| value.as_str())
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}\u{2026}")
}

/// Replayable UI transcript item reconstructed from persisted session messages.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptItem {
    User {
        text: String,
    },
    Thinking {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        arguments: Value,
        is_error: bool,
        preview: String,
        diff: Option<String>,
        bytes: usize,
    },
}

/// Convert persisted `Message` history into UI-ready [`TranscriptItem`]s.
pub fn history_to_transcript(messages: &[myriad_wire::Message]) -> Vec<TranscriptItem> {
    use std::collections::HashMap;
    use myriad_wire::{ContentBlock, Role};

    let mut items: Vec<TranscriptItem> = Vec::new();
    let mut tool_index: HashMap<String, usize> = HashMap::new();

    for message in messages {
        match message.role {
            Role::User => {
                let mut user_text = String::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text(chunk) if !chunk.trim().is_empty() => {
                            if !user_text.is_empty() {
                                user_text.push('\n');
                            }
                            user_text.push_str(chunk);
                        }
                        ContentBlock::ToolResult(res) => {
                            if let Some(&idx) = tool_index.get(&res.tool_call_id)
                                && let Some(TranscriptItem::Tool {
                                    is_error,
                                    preview,
                                    bytes,
                                    ..
                                }) = items.get_mut(idx)
                            {
                                *is_error = res.is_error;
                                *preview = result_preview(&res.content);
                                *bytes = res.content.len();
                            }
                        }
                        _ => {}
                    }
                }
                if !user_text.trim().is_empty() {
                    items.push(TranscriptItem::User { text: user_text });
                }
            }
            Role::Assistant => {
                for block in &message.content {
                    match block {
                        ContentBlock::Thinking(text) if !text.trim().is_empty() => {
                            items.push(TranscriptItem::Thinking { text: text.clone() });
                        }
                        ContentBlock::Text(text) if !text.trim().is_empty() => {
                            items.push(TranscriptItem::Assistant { text: text.clone() });
                        }
                        ContentBlock::ToolCall(call) => {
                            let idx = items.len();
                            tool_index.insert(call.id.clone(), idx);
                            items.push(TranscriptItem::Tool {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                summary: tool_summary(&call.name, &call.arguments),
                                arguments: call.arguments.clone(),
                                is_error: false,
                                preview: String::new(),
                                diff: tool_diff(&call.name, &call.arguments),
                                bytes: 0,
                            });
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => {
                for block in &message.content {
                    if let ContentBlock::ToolResult(res) = block
                        && let Some(&idx) = tool_index.get(&res.tool_call_id)
                        && let Some(TranscriptItem::Tool {
                            is_error,
                            preview,
                            bytes,
                            ..
                        }) = items.get_mut(idx)
                    {
                        *is_error = res.is_error;
                        *preview = result_preview(&res.content);
                        *bytes = res.content.len();
                    }
                }
            }
            Role::System => {}
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use myriad_tools::registry::ToolResult;
    use serde_json::json;

    #[test]
    fn summarises_core_tool_calls() {
        assert_eq!(tool_summary("Read", &json!({"path": "a.rs"})), "Read(a.rs)");
        assert_eq!(
            tool_summary("Edit", &json!({"path": "a.rs", "old_string": "x\ny", "new_string": "z"})),
            "Edit(a.rs) +1 \u{2212}2"
        );
        assert_eq!(
            tool_summary("Bash", &json!({"command": "cargo test"})),
            "Bash(cargo test)"
        );
        assert!(tool_summary("Grep", &json!({"pattern": "fn main", "path": "src"})).contains("in src"));
        assert_eq!(
            tool_summary("web_search", &json!({"query": "rust reqwest"})),
            "web_search(rust reqwest)"
        );
        assert_eq!(
            tool_summary("web_fetch", &json!({"url": "https://docs.rs/reqwest"})),
            "web_fetch(https://docs.rs/reqwest)"
        );
    }

    #[test]
    fn previews_are_bounded() {
        let long = (0..50).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let preview = result_preview(&long);
        assert_eq!(preview.lines().count(), PREVIEW_LINES + 1);
        assert!(preview.ends_with('\u{2026}'));
        assert_eq!(result_preview(""), "");
    }

    #[test]
    fn edit_arguments_produce_a_real_diff() {
        let diff = tool_diff(
            "Edit",
            &json!({
                "path": "a.rs",
                "old_string": "fn a() {\n    1\n}\n",
                "new_string": "fn a() {\n    2\n}\n",
            }),
        )
        .unwrap();
        assert!(diff.starts_with("--- a/a.rs\n+++ b/a.rs\n"), "{diff}");
        assert!(diff.contains("-    1"), "{diff}");
        assert!(diff.contains("+    2"), "{diff}");
        assert!(diff.contains(" fn a() {"), "context is kept: {diff}");
    }

    #[test]
    fn write_arguments_render_as_additions_and_are_capped() {
        let content = (0..DIFF_LINES + 10).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        let diff = tool_diff("Write", &json!({"path": "b.rs", "content": content})).unwrap();
        assert!(diff.contains("+0"));
        assert!(diff.contains("more diff lines"));
        assert!(tool_diff("Bash", &json!({"command": "ls"})).is_none());
    }

    #[test]
    fn converts_kernel_events() {
        let event = TurnEvent::from_agent(AgentEvent::ToolCallFinished {
            id: "c1".into(),
            name: "Edit".into(),
            arguments: json!({"path": "a.rs", "old_string": "a", "new_string": "b"}),
            result: ToolResult::error("boom"),
        });
        match event {
            TurnEvent::ToolFinished {
                summary,
                is_error,
                preview,
                diff,
                bytes,
                ..
            } => {
                assert_eq!(summary, "Edit(a.rs) +1 \u{2212}1");
                assert!(is_error);
                assert_eq!(preview, "boom");
                assert_eq!(bytes, 4);
                assert!(diff.is_some());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn serialises_with_a_type_tag() {
        let value = serde_json::to_value(TurnEvent::Text { text: "hi".into() }).unwrap();
        assert_eq!(value["type"], "text");
        assert_eq!(value["text"], "hi");
    }

    #[test]
    fn apply_patch_produces_summary_and_unified_diff() {
        let single = "\
*** Begin Patch
*** Update File: src/lib.rs
@@ fn foo()
-let a = 1;
+let a = 2;
+let b = 3;
*** End Patch";
        assert_eq!(
            tool_summary("apply_patch", &json!({ "patch": single })),
            "apply_patch(src/lib.rs) +2 \u{2212}1"
        );
        let diff = tool_diff("apply_patch", &json!({ "patch": single })).unwrap();
        assert!(diff.contains("--- a/src/lib.rs\n+++ b/src/lib.rs\n"), "{diff}");
        assert!(diff.contains("-let a = 1;\n+let a = 2;\n+let b = 3;"), "{diff}");

        let multi = "\
*** Begin Patch
*** Add File: a.rs
+fn a() {}
*** Delete File: b.rs
*** End Patch";
        assert_eq!(
            tool_summary("apply_patch", &json!({ "patch": multi })),
            "apply_patch(2 files: a.rs, \u{2026}) +1 \u{2212}0"
        );
    }

    #[test]
    fn history_to_transcript_pairs_tool_calls_and_results() {
        use myriad_wire::{ContentBlock, Message, ToolCall, ToolResult as WireToolResult};

        let messages = vec![
            Message::user("check lib.rs"),
            Message::assistant(vec![
                ContentBlock::Thinking("let me read".into()),
                ContentBlock::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "Read".into(),
                    arguments: json!({ "path": "src/lib.rs" }),
                }),
            ]),
            Message::new(
                myriad_wire::Role::User,
                vec![ContentBlock::ToolResult(WireToolResult {
                    tool_call_id: "call_1".into(),
                    content: "fn main() {}".into(),
                    is_error: false,
                })],
            ),
            Message::assistant(vec![ContentBlock::Text("Looks good.".into())]),
        ];

        let items = history_to_transcript(&messages);
        assert_eq!(items.len(), 4);
        assert!(matches!(&items[0], TranscriptItem::User { text } if text == "check lib.rs"));
        assert!(matches!(&items[1], TranscriptItem::Thinking { text } if text == "let me read"));
        assert!(matches!(
            &items[2],
            TranscriptItem::Tool { id, summary, preview, bytes, is_error, .. }
            if id == "call_1" && summary == "Read(src/lib.rs)" && preview == "fn main() {}" && *bytes == 12 && !*is_error
        ));
        assert!(matches!(&items[3], TranscriptItem::Assistant { text } if text == "Looks good."));
    }
}
