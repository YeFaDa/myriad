//! Reversible hierarchical context compaction (ACP-inspired).
//!
//! Operates non-destructively over a conversation history (e.g. `SessionTree::active_history`):
//! - Ranges are folded into compact summaries (`fold` / compress) without mutating
//!   the underlying append-only session log.
//! - Any folded range can be restored on demand (`unfold` / decompress).
//! - `tool_call` / `tool_result` atomic pairs are never split across fold boundaries.
//! - `search` inspects both visible messages, folded summaries, and hidden originals,
//!   returning the `fold_id` when a match lives inside a folded range.

use myriad_wire::{ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};

/// One folded message interval `[start, end]` (inclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldedRange {
    pub id: String,
    /// LSM-like compaction level (1 = raw messages, 2+ = covers prior folds).
    pub level: u8,
    pub start: usize,
    pub end: usize,
    pub summary: String,
    pub active: bool,
}

/// Summary of current context compaction state (`acp_status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionStatus {
    pub total_messages: usize,
    pub visible_messages: usize,
    pub active_folds: usize,
    pub raw_bytes: usize,
    pub projected_bytes: usize,
}

/// One search match across visible or folded history (`history_search`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub message_index: usize,
    pub fold_id: Option<String>,
    pub snippet: String,
}

/// Tracks reversible folded ranges for one conversation branch.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionIndex {
    folds: Vec<FoldedRange>,
    next_seq: u64,
}

impl CompactionIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn folds(&self) -> &[FoldedRange] {
        &self.folds
    }

    /// Fold `messages[start..=end]` into `summary`.
    ///
    /// Enforces:
    /// - valid bounds (`start <= end < messages.len()`),
    /// - no partial overlap with existing active folds (nested superseding folds
    ///   are allowed and bump the LSM level),
    /// - atomic `tool_call` / `tool_result` boundaries are never split.
    pub fn fold(
        &mut self,
        messages: &[Message],
        start: usize,
        end: usize,
        summary: impl Into<String>,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            !messages.is_empty() && start <= end && end < messages.len(),
            "invalid fold range {start}..={end} for {} messages",
            messages.len()
        );
        validate_atomic_tool_pairs(messages, start, end)?;

        let mut max_covered_level = 0u8;
        for existing in self.folds.iter().filter(|f| f.active) {
            let disjoint = end < existing.start || start > existing.end;
            let supersedes = start <= existing.start && end >= existing.end;
            if !disjoint && !supersedes {
                anyhow::bail!(
                    "fold range {start}..={end} partially overlaps active fold `{}` ({}..={})",
                    existing.id,
                    existing.start,
                    existing.end
                );
            }
            if supersedes {
                max_covered_level = max_covered_level.max(existing.level);
            }
        }

        // Deactivate superseded inner folds (kept in log for auditability).
        for existing in &mut self.folds {
            if existing.active && start <= existing.start && end >= existing.end {
                existing.active = false;
            }
        }

        self.next_seq += 1;
        let id = format!("f{:04}", self.next_seq);
        self.folds.push(FoldedRange {
            id: id.clone(),
            level: max_covered_level.saturating_add(1),
            start,
            end,
            summary: summary.into(),
            active: true,
        });
        Ok(id)
    }

    /// Reversibly restore a previously folded range (`history_unfold`).
    pub fn unfold(&mut self, fold_id: &str) -> anyhow::Result<()> {
        let fold = self
            .folds
            .iter_mut()
            .find(|f| f.id == fold_id)
            .ok_or_else(|| anyhow::anyhow!("unknown fold `{fold_id}`"))?;
        fold.active = false;
        Ok(())
    }

    /// Project `messages` into the compacted view sent to the model.
    pub fn project(&self, messages: &[Message]) -> Vec<Message> {
        let mut active: Vec<&FoldedRange> = self.folds.iter().filter(|f| f.active).collect();
        active.sort_by_key(|f| f.start);

        let mut out = Vec::with_capacity(messages.len());
        let mut cursor = 0usize;
        for fold in active {
            if fold.start >= messages.len() {
                break;
            }
            let end = fold.end.min(messages.len() - 1);
            if fold.start < cursor {
                continue;
            }
            out.extend_from_slice(&messages[cursor..fold.start]);
            out.push(Message::new(
                Role::User,
                vec![ContentBlock::text(format!(
                    "[folded:{} L{} msgs {}..={}] {}",
                    fold.id, fold.level, fold.start, end, fold.summary
                ))],
            ));
            cursor = end + 1;
        }
        if cursor < messages.len() {
            out.extend_from_slice(&messages[cursor..]);
        }
        out
    }

    /// Search across all original messages (including those hidden inside active
    /// folds), annotating hits with `fold_id` so the caller can `unfold` on demand.
    pub fn search(&self, messages: &[Message], query: &str) -> Vec<SearchHit> {
        let needle = query.to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            let text = flatten_message(message);
            if text.to_lowercase().contains(&needle) {
                let fold_id = self
                    .folds
                    .iter()
                    .find(|f| f.active && index >= f.start && index <= f.end)
                    .map(|f| f.id.clone());
                hits.push(SearchHit {
                    message_index: index,
                    fold_id,
                    snippet: clip(&text, 160),
                });
            }
        }
        hits
    }

    /// Compute compaction statistics (`acp_status`).
    pub fn status(&self, messages: &[Message]) -> CompactionStatus {
        let projected = self.project(messages);
        let raw_bytes: usize = messages.iter().map(message_bytes).sum();
        let projected_bytes: usize = projected.iter().map(message_bytes).sum();
        let active_folds = self.folds.iter().filter(|f| f.active).count();
        CompactionStatus {
            total_messages: messages.len(),
            visible_messages: projected.len(),
            active_folds,
            raw_bytes,
            projected_bytes,
        }
    }
}

fn has_tool_call(message: &Message) -> bool {
    message.role == Role::Assistant
        && message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolCall(_)))
}

fn is_tool_result_turn(message: &Message) -> bool {
    message.role == Role::Tool
        || message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult(_)))
}

/// Reject fold boundaries that separate an assistant `ToolCall` from its
/// immediately following `ToolResult` turn.
fn validate_atomic_tool_pairs(
    messages: &[Message],
    start: usize,
    end: usize,
) -> anyhow::Result<()> {
    if start > 0 && is_tool_result_turn(&messages[start]) && has_tool_call(&messages[start - 1]) {
        anyhow::bail!(
            "fold start {start} would split tool_result from its preceding tool_call at {}",
            start - 1
        );
    }
    if end + 1 < messages.len()
        && has_tool_call(&messages[end])
        && is_tool_result_turn(&messages[end + 1])
    {
        anyhow::bail!(
            "fold end {end} would split tool_call from its following tool_result at {}",
            end + 1
        );
    }
    Ok(())
}

fn flatten_message(message: &Message) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text(text) | ContentBlock::Thinking(text) => parts.push(text.clone()),
            ContentBlock::ToolCall(call) => {
                parts.push(format!("tool_call:{} {}", call.name, call.arguments));
            }
            ContentBlock::ToolResult(result) => parts.push(result.content.clone()),
        }
    }
    parts.join(" ")
}

fn message_bytes(message: &Message) -> usize {
    flatten_message(message).len()
}

fn clip(text: &str, max_chars: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let prefix: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

#[cfg(test)]
mod tests {
    use myriad_wire::{ToolCall, ToolResult};
    use serde_json::json;

    use super::*;

    fn sample_conversation() -> Vec<Message> {
        vec![
            Message::user("inspect auth.rs"),
            Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                id: "c1".into(),
                name: "Read".into(),
                arguments: json!({"path": "auth.rs"}),
            })]),
            Message::new(
                Role::Tool,
                vec![ContentBlock::ToolResult(ToolResult {
                    tool_call_id: "c1".into(),
                    content: "fn verify_token() { /* secret_needle */ }".into(),
                    is_error: false,
                })],
            ),
            Message::assistant(vec![ContentBlock::text("Auth looks good.")]),
            Message::user("now check billing.rs"),
        ]
    }

    #[test]
    fn protects_atomic_tool_call_and_result_pairs() {
        let msgs = sample_conversation();
        let mut index = CompactionIndex::new();
        // Ending on assistant ToolCall (index 1) without its ToolResult (index 2) must fail.
        assert!(index.fold(&msgs, 0, 1, "bad").is_err());
        // Starting on ToolResult (index 2) without its ToolCall (index 1) must fail.
        assert!(index.fold(&msgs, 2, 3, "bad").is_err());
        // Folding the whole atomic pair (0..=3) succeeds.
        let id = index.fold(&msgs, 0, 3, "Inspected auth.rs; all good.").unwrap();
        assert_eq!(id, "f0001");
    }

    #[test]
    fn fold_search_and_reversible_unfold_roundtrip() {
        let msgs = sample_conversation();
        let mut index = CompactionIndex::new();
        let id = index
            .fold(&msgs, 0, 3, "Checked auth.rs and confirmed verify_token.")
            .unwrap();

        let projected = index.project(&msgs);
        assert_eq!(projected.len(), 2);
        let status = index.status(&msgs);
        assert_eq!(status.total_messages, 5);
        assert_eq!(status.visible_messages, 2);
        assert_eq!(status.active_folds, 1);

        // Search finds hidden needle inside the folded range and reports fold_id.
        let hits = index.search(&msgs, "secret_needle");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_index, 2);
        assert_eq!(hits[0].fold_id.as_deref(), Some(id.as_str()));

        // Unfolding restores the exact original history.
        index.unfold(&id).unwrap();
        assert_eq!(index.project(&msgs), msgs);
        assert_eq!(index.status(&msgs).active_folds, 0);
    }

    #[test]
    fn hierarchical_lsm_fold_supersedes_inner_fold() {
        let msgs = sample_conversation();
        let mut index = CompactionIndex::new();
        let inner = index.fold(&msgs, 0, 2, "Read auth.rs").unwrap();
        let outer = index.fold(&msgs, 0, 3, "Full auth review").unwrap();
        assert_ne!(inner, outer);
        let outer_fold = index.folds().iter().find(|f| f.id == outer).unwrap();
        assert_eq!(outer_fold.level, 2);
        assert_eq!(index.status(&msgs).active_folds, 1);
    }
}
