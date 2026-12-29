//! UI-facing turn protocol shared by every Myriad frontend.
//!
//! Frontends never consume [`AgentEvent`] directly. They consume [`TurnEvent`],
//! which adds what a UI actually needs — a one-line tool summary, a bounded
//! result preview, an inline diff for edits — plus the lifecycle events owned
//! by the driver (mode switch, usage, completion, error). The TUI and the Web
//! hub render the same stream, so both stay in sync with the kernel by
//! construction.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::AgentEvent;

/// Maximum number of result lines kept in a tool preview.
pub const PREVIEW_LINES: usize = 8;
/// Maximum number of characters kept in a tool preview.
pub const PREVIEW_CHARS: usize = 600;
/// Maximum number of diff lines synthesised from tool arguments.
pub const DIFF_LINES: usize = 240;

/// One incremental event of a turn, ready to be rendered or serialised.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    Watchdog {
        report: crate::watchdog::Report,
    },
    Routing {
        route: crate::routing::RouteEvent,
    },
    Thinking {
        text: String,
    },
    ThinkingRedacted,
    Text {
        text: String,
    },
    ToolStarted {
        id: String,
        name: String,
        summary: String,
        arguments: Value,
    },
    /// Incremental live output chunk streamed while a tool (e.g. `Bash`) runs.
    ToolOutput {
        id: String,
        chunk: String,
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
    /// A nested event streamed by a child subagent, tagged with the child's
    /// session id and role so frontends can render it in its own group.
    Subagent {
        id: String,
        role: String,
        event: Box<TurnEvent>,
    },
    Mode {
        mode: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        cache_read_tokens: u64,
        #[serde(default)]
        cache_write_tokens: u64,
        #[serde(default)]
        reasoning_tokens: u64,
        /// Provider-stream duration, excluding tool execution, used to derive
        /// output tokens/sec.
        #[serde(default)]
        elapsed_ms: u64,
    },
    Done {
        stop_reason: String,
        /// Model that produced the answer; absent when the driver has no
        /// model to report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Reasoning effort active for the turn, when set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
    },
    Error {
        message: String,
    },
}

impl TurnEvent {
    pub fn usage(usage: &myriad_wire::Usage, elapsed_ms: u64) -> Self {
        Self::Usage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            elapsed_ms,
        }
    }

    /// Derive the UI event for one kernel event.
    pub fn from_agent(event: AgentEvent) -> Self {
        match event {
            AgentEvent::Watchdog(report) => Self::Watchdog { report },
            AgentEvent::Routing(route) => Self::Routing { route },
            AgentEvent::TextDelta(text) => Self::Text { text },
            AgentEvent::ThinkingDelta(text) => Self::Thinking { text },
            AgentEvent::ThinkingRedacted => Self::ThinkingRedacted,
            AgentEvent::RoundUsage { usage, elapsed_ms } => Self::usage(&usage, elapsed_ms),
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
            AgentEvent::ToolOutput { id, chunk } => Self::ToolOutput { id, chunk },
            AgentEvent::ToolCallFinished {
                id,
                name,
                arguments,
                result,
            } => {
                let (preview, is_error) = tool_outcome(&name, &result.content, result.is_error);
                Self::ToolFinished {
                    summary: tool_summary(&name, &arguments),
                    diff: tool_diff(&name, &arguments),
                    preview,
                    bytes: result.content.len(),
                    is_error,
                    id,
                    name,
                }
            }
            AgentEvent::Subagent { id, role, event } => Self::Subagent { id, role, event },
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
        "Symbols" => format!(
            "Symbols({} {})",
            text("action").unwrap_or("map"),
            truncate(text("symbol").unwrap_or(""), 48)
        ),
        "ToolSearch" => format!("ToolSearch({})", truncate(text("query").unwrap_or(""), 60)),
        "Grep" => format!(
            "Grep({}{})",
            truncate(text("pattern").unwrap_or("?"), 48),
            text("path").map(|p| format!(" in {p}")).unwrap_or_default()
        ),
        "Glob" => format!("Glob({})", truncate(text("pattern").unwrap_or("?"), 48)),
        "web_search" => format!("web_search({})", truncate(text("query").unwrap_or("?"), 60)),
        "web_fetch" => format!("web_fetch({})", truncate(text("url").unwrap_or("?"), 72)),
        "Swarm" => {
            let action = text("action").unwrap_or("?");
            let target = if action == "compare" {
                arguments["candidates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(4)
                    .filter_map(Value::as_str)
                    .map(|id| truncate(id, 16))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                truncate(text("task_id").or_else(|| text("role")).unwrap_or(""), 48)
            };
            format!(
                "Swarm({})",
                format!("{} {target}", truncate(action, 20)).trim_end()
            )
        }
        "Subagent" => {
            let role = text("role").unwrap_or("agent");
            format!(
                "Subagent({role}: {})",
                truncate(text("task").unwrap_or("?"), 56)
            )
        }
        "apply_patch" => summarise_apply_patch(text("patch").or_else(|| text("input"))),
        other => format!(
            "{other}({})",
            truncate(first_string(arguments).unwrap_or(""), 48)
        ),
    }
}

/// An RPC can succeed with a failing verification report. Use the same
/// outcome for live events and replay, retaining the original tool payload.
fn tool_outcome(name: &str, content: &str, error: bool) -> (String, bool) {
    if name == "Swarm"
        && let Ok(report) = serde_json::from_str::<Value>(content)
    {
        if let Some(rows) = report["candidates"].as_array().filter(|r| !r.is_empty()) {
            let passed = rows.iter().filter(|r| r["passed"] == true).count();
            let mut lines = vec![format!("{passed}/{} passed", rows.len())];
            for row in rows.iter().take(4) {
                let status = if row["passed"] == true {
                    "PASS"
                } else {
                    "FAIL"
                };
                lines.push(format!(
                    "{status}  {}  {}",
                    row["id"].as_str().unwrap_or("?"),
                    row["error"]
                        .as_str()
                        .or_else(|| row["diff_stat"].as_str())
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                ));
            }
            return (result_preview(&lines.join("\n")), error || passed == 0);
        }
        if let Some(passed) = report["passed"].as_bool() {
            let status = if passed {
                "Checks passed"
            } else {
                "Checks failed"
            };
            return (
                result_preview(&format!("{status}\n{content}")),
                error || !passed,
            );
        }
    }
    (result_preview(content), error)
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

/// Unified diff between two texts, for session-wide change review.
pub fn text_diff(path: &str, old: &str, new: &str) -> String {
    render_diff(path, &line_diff(old, new))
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
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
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
        if matches!(
            trimmed,
            "*** Begin Patch" | "*** End Patch" | "<<EOF" | "<<'EOF'" | "<<\"EOF\"" | "EOF"
        ) || trimmed.starts_with("*** Environment ID: ")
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
    value.as_object()?.values().find_map(|value| value.as_str())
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
    Notification {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        redacted: bool,
    },
    Assistant {
        text: String,
    },
    /// Dim metadata rendered beneath a persisted answer (model, tok/s, cache).
    TurnFooter {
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
    /// A persisted child subagent session, nested under the parent turn that
    /// spawned it (reconstructed from the global session store on load).
    Subagent {
        id: String,
        role: String,
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        items: Vec<TranscriptItem>,
    },
}

/// Convert persisted `Message` history into UI-ready [`TranscriptItem`]s.
pub fn history_to_transcript(messages: &[myriad_wire::Message]) -> Vec<TranscriptItem> {
    use myriad_wire::{ContentBlock, Role};
    use std::collections::HashMap;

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
                        ContentBlock::Image { media_type, .. } => {
                            if !user_text.is_empty() {
                                user_text.push('\n');
                            }
                            user_text.push_str(&format!("[image: {media_type}]"));
                        }
                        ContentBlock::ToolResult(res) => {
                            if let Some(&idx) = tool_index.get(&res.tool_call_id)
                                && let Some(TranscriptItem::Tool {
                                    name,
                                    is_error,
                                    preview,
                                    bytes,
                                    ..
                                }) = items.get_mut(idx)
                            {
                                (*preview, *is_error) =
                                    tool_outcome(name, &res.content, res.is_error);
                                *bytes = res.content.len();
                            }
                        }
                        _ => {}
                    }
                }
                if !user_text.trim().is_empty()
                    && !user_text
                        .trim_start()
                        .starts_with("<background_subagent_result")
                {
                    items.push(TranscriptItem::User { text: user_text });
                }
            }
            Role::Assistant => {
                for block in &message.content {
                    match block {
                        ContentBlock::ThinkingSigned { text, .. } if !text.trim().is_empty() => {
                            items.push(TranscriptItem::Thinking {
                                text: text.clone(),
                                redacted: false,
                            });
                        }
                        ContentBlock::Thinking(text) if !text.trim().is_empty() => {
                            items.push(TranscriptItem::Thinking {
                                text: text.clone(),
                                redacted: false,
                            });
                        }
                        ContentBlock::RedactedThinking { .. } => {
                            items.push(TranscriptItem::Thinking {
                                text: String::new(),
                                redacted: true,
                            });
                        }
                        ContentBlock::ThinkingSigned { text, signature }
                            if text.trim().is_empty() && !signature.is_empty() =>
                        {
                            items.push(TranscriptItem::Thinking {
                                text: String::new(),
                                redacted: true,
                            });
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
                            name,
                            is_error,
                            preview,
                            bytes,
                            ..
                        }) = items.get_mut(idx)
                    {
                        (*preview, *is_error) = tool_outcome(name, &res.content, res.is_error);
                        *bytes = res.content.len();
                    }
                }
            }
            Role::System => {}
        }
    }
    items
}

/// Convert a persisted active branch into UI items, attaching one historical
/// footer to each completed user turn that produced an assistant answer.
pub fn session_to_transcript(session: &crate::session::SessionTree) -> Vec<TranscriptItem> {
    let ids = session.active_node_ids();
    let nodes: Vec<&crate::session::Node> = ids.iter().filter_map(|id| session.node(id)).collect();
    let user_positions: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| (node.message.role == myriad_wire::Role::User).then_some(index))
        .collect();
    let mut out = Vec::new();
    let prefix_end = user_positions.first().copied().unwrap_or(nodes.len());
    out.extend(history_to_transcript(
        &nodes[..prefix_end]
            .iter()
            .map(|node| node.message.clone())
            .collect::<Vec<_>>(),
    ));

    for (turn_index, start) in user_positions.iter().copied().enumerate() {
        let end = user_positions
            .get(turn_index + 1)
            .copied()
            .unwrap_or(nodes.len());
        let segment = &nodes[start..end];
        let mut items = history_to_transcript(
            &segment
                .iter()
                .map(|node| node.message.clone())
                .collect::<Vec<_>>(),
        );
        let has_answer = items
            .iter()
            .any(|item| matches!(item, TranscriptItem::Assistant { .. }));
        if has_answer {
            let model = segment
                .iter()
                .rev()
                .find_map(|node| node.model.as_ref())
                .map(|spec| match &spec.reasoning_effort {
                    Some(effort) => format!("{} ({effort})", spec.label()),
                    None => spec.label(),
                });
            let checkpoint = session.checkpoint_for(&nodes[start].id);
            let usage = checkpoint.and_then(|checkpoint| checkpoint.usage.as_ref());
            let elapsed_ms = checkpoint
                .map(|checkpoint| checkpoint.elapsed_ms)
                .unwrap_or(0);
            let mut parts = Vec::new();
            if let Some(model) = model {
                parts.push(model);
            }
            if let Some(usage) = usage {
                if elapsed_ms > 0 && usage.output_tokens > 0 {
                    parts.push(format!(
                        "{:.1} tok/s",
                        usage.output_tokens as f64 / (elapsed_ms as f64 / 1000.0)
                    ));
                }
                if let Some(rate) = usage.cache_hit_rate() {
                    parts.push(format!("cache {:.0}%", rate * 100.0));
                }
                if usage.reasoning_tokens > 0 {
                    parts.push(format!("{} think", usage.reasoning_tokens));
                }
            }
            if !parts.is_empty() {
                items.push(TranscriptItem::TurnFooter {
                    text: parts.join(" \u{00b7} "),
                });
            }
        }
        out.extend(items);
    }
    out
}

/// Keep `Subagent` tool rows compact in the main human-AI transcript (never
/// dumping child turns inline), enriching the tool summary with role, model,
/// and child session id so users can inspect children in the dedicated Agents
/// pane or TUI rail.
pub fn attach_subagent_transcripts(
    items: &mut [TranscriptItem],
    store: &crate::session::SessionStore,
    parent_id: &str,
) {
    fn parse_subagent_id(text: &str) -> Option<String> {
        let idx = text.find("subagent id=")?;
        let rest = &text[idx + "subagent id=".len()..];
        rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
    for item in items.iter_mut() {
        let preview = match item {
            TranscriptItem::Tool { name, preview, .. } if name == "Subagent" => preview.clone(),
            _ => continue,
        };
        let Some(id) = parse_subagent_id(&preview) else {
            continue;
        };
        let Ok(tree) = store.open_readonly(&id) else {
            continue;
        };
        if tree.meta().parent.as_deref() != Some(parent_id) {
            continue;
        }
        let role = tree
            .meta()
            .agent
            .as_deref()
            .and_then(|a| a.strip_prefix("subagent:"))
            .unwrap_or("general")
            .to_string();
        let model = tree.meta().model.as_ref().map(|m| m.label());
        if let TranscriptItem::Tool { summary, .. } = item {
            *summary = match model {
                Some(model) => format!("Subagent({role} \u{00b7} {model} \u{00b7} {id})"),
                None => format!("Subagent({role} \u{00b7} {id})"),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use myriad_tools::registry::ToolResult;
    use serde_json::json;

    #[test]
    fn swarm_reports_distinguish_check_failure_from_rpc_success() {
        assert_eq!(
            tool_summary("Swarm", &json!({"action":"compare","candidates":["a","b"]})),
            "Swarm(compare a, b)"
        );
        let (preview, error) = tool_outcome(
            "Swarm",
            r#"{"candidates":[{"id":"a","passed":false},{"id":"b","passed":true}]}"#,
            false,
        );
        assert!(!error && preview.contains("1/2 passed") && preview.contains("FAIL  a"));
        assert!(tool_outcome("Swarm", r#"{"passed":false}"#, false).1);
        assert!(!tool_outcome("Read", r#"{"passed":false}"#, false).1);
    }

    #[test]
    fn summarises_core_tool_calls() {
        assert_eq!(tool_summary("Read", &json!({"path": "a.rs"})), "Read(a.rs)");
        assert_eq!(
            tool_summary(
                "Edit",
                &json!({"path": "a.rs", "old_string": "x\ny", "new_string": "z"})
            ),
            "Edit(a.rs) +1 \u{2212}2"
        );
        assert_eq!(
            tool_summary("Bash", &json!({"command": "cargo test"})),
            "Bash(cargo test)"
        );
        assert!(
            tool_summary("Grep", &json!({"pattern": "fn main", "path": "src"})).contains("in src")
        );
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
        let long = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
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
        let content = (0..DIFF_LINES + 10)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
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
    fn usage_and_done_carry_observability_fields() {
        let value = serde_json::to_value(TurnEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 6,
            cache_write_tokens: 2,
            reasoning_tokens: 0,
            elapsed_ms: 1500,
        })
        .unwrap();
        assert_eq!(value["type"], "usage");
        assert_eq!(value["cache_read_tokens"], 6);
        assert_eq!(value["cache_write_tokens"], 2);
        assert_eq!(value["elapsed_ms"], 1500);

        let value = serde_json::to_value(TurnEvent::Done {
            stop_reason: "end_turn".into(),
            model: Some("deepseek-chat".into()),
            reasoning_effort: Some("high".into()),
        })
        .unwrap();
        assert_eq!(value["model"], "deepseek-chat");
        assert_eq!(value["reasoning_effort"], "high");

        // An absent model / effort is omitted rather than serialised as null.
        let value = serde_json::to_value(TurnEvent::Done {
            stop_reason: "end_turn".into(),
            model: None,
            reasoning_effort: None,
        })
        .unwrap();
        assert!(value.get("model").is_none());
        assert!(value.get("reasoning_effort").is_none());
    }

    #[test]
    fn session_transcript_replays_model_and_usage_footer() {
        use crate::orchestrator::ModelSpec;
        use crate::session::{SessionTree, TurnCheckpoint};
        use myriad_wire::Usage;

        let mut tree = SessionTree::in_memory();
        let user = tree.append(myriad_wire::Message::user("question")).unwrap();
        tree.append_with_model(
            myriad_wire::Message::assistant(vec![myriad_wire::ContentBlock::text("answer")]),
            Some(ModelSpec::new("model-a").with_effort(Some("high".into()))),
        )
        .unwrap();
        tree.record_checkpoint(TurnCheckpoint {
            user_node_id: user,
            usage: Some(Usage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 60,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            elapsed_ms: 2_000,
            ..TurnCheckpoint::default()
        })
        .unwrap();

        let items = session_to_transcript(&tree);
        let footer = items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnFooter { text } => Some(text),
                _ => None,
            })
            .expect("historical footer");
        assert!(footer.contains("model-a (high)"), "{footer}");
        assert!(footer.contains("10.0 tok/s"), "{footer}");
        assert!(footer.contains("cache 60%"), "{footer}");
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
        assert!(
            diff.contains("--- a/src/lib.rs\n+++ b/src/lib.rs\n"),
            "{diff}"
        );
        assert!(
            diff.contains("-let a = 1;\n+let a = 2;\n+let b = 3;"),
            "{diff}"
        );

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
        assert!(
            matches!(&items[1], TranscriptItem::Thinking { text, redacted: false } if text == "let me read")
        );
        assert!(matches!(
            &items[2],
            TranscriptItem::Tool { id, summary, preview, bytes, is_error, .. }
            if id == "call_1" && summary == "Read(src/lib.rs)" && preview == "fn main() {}" && *bytes == 12 && !*is_error
        ));
        assert!(matches!(&items[3], TranscriptItem::Assistant { text } if text == "Looks good."));
    }
}
