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
use serde_json::Value;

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
    #[serde(default)]
    pub pinned: Vec<usize>,
    pub total_messages: usize,
    pub visible_messages: usize,
    pub active_folds: usize,
    pub raw_bytes: usize,
    pub projected_bytes: usize,
}

/// One search match across visible or folded history (`context action=search`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub message_index: usize,
    pub fold_id: Option<String>,
    pub snippet: String,
}

/// Tracks reversible folded ranges for one conversation branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionIndex {
    #[serde(default)]
    pins: std::collections::BTreeSet<usize>,
    folds: Vec<FoldedRange>,
    next_seq: u64,
    /// Projected byte watermark at the last soft-growth fold. This lets long
    /// windows compact incrementally instead of waiting for 80% of a 1M-token
    /// model window.
    #[serde(default)]
    nudge_floor_bytes: usize,
}

impl CompactionIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pin(&mut self, len: usize, index: usize, enabled: bool) -> anyhow::Result<()> {
        let raw = self
            .projected_to_raw(len, index)
            .ok_or_else(|| anyhow::anyhow!("invalid projected index"))?;
        anyhow::ensure!(
            !self.folds.iter().any(|f| f.active && f.start == raw),
            "unfold marker first"
        );
        if enabled {
            self.pins.insert(raw);
        } else {
            self.pins.remove(&raw);
        }
        Ok(())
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
        anyhow::ensure!(
            self.pins.range(start..=end).next().is_none(),
            "range contains pinned messages"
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
        self.nudge_floor_bytes = projected_bytes_of(&self.project(messages));
        Ok(id)
    }

    /// Reversibly restore a previously folded range (`history_unfold`).
    pub fn unfold(&mut self, fold_id: &str) -> anyhow::Result<()> {
        let Some(target) = self.folds.iter().find(|f| f.id == fold_id).cloned() else {
            anyhow::bail!("unknown fold `{fold_id}`");
        };
        if !target.active
            && let Some(cover) = self
                .folds
                .iter()
                .find(|f| f.active && f.start <= target.start && f.end >= target.end)
        {
            anyhow::bail!(
                "fold `{fold_id}` ({}) is already inactive and covered by active fold `{}` ({}..={}); unfold `{}` instead",
                format_args!("{}..={}", target.start, target.end),
                cover.id,
                cover.start,
                cover.end,
                cover.id
            );
        }
        let fold = self
            .folds
            .iter_mut()
            .find(|f| f.id == fold_id)
            .expect("fold checked above");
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

    /// Translate a projected index (what the model sees) to a raw history index.
    /// A fold marker maps to the first raw message it covers.
    pub fn projected_to_raw(&self, history_len: usize, projected_idx: usize) -> Option<usize> {
        projected_to_raw(&self.folds, history_len, projected_idx)
    }

    /// Translate a raw history index to its projected index. Raw messages
    /// hidden inside an active fold map to that fold's marker position.
    pub fn raw_to_projected(&self, history_len: usize, raw_idx: usize) -> Option<usize> {
        raw_to_projected(&self.folds, history_len, raw_idx)
    }

    /// Translate an inclusive projected `[start, end]` range to raw indices.
    /// A marker at `start` expands to its fold's first message and a marker
    /// at `end` expands to its fold's last message.
    pub fn projected_range_to_raw(
        &self,
        history_len: usize,
        start: usize,
        end: usize,
    ) -> Option<(usize, usize)> {
        projected_range_to_raw(&self.folds, history_len, start, end)
    }

    /// Fold the oldest messages when the conversation approaches `context_limit`
    /// tokens (estimated at four bytes per token).
    ///
    /// Returns the id of the newly created fold, if any. The most recent
    /// messages are always kept verbatim, and the fold boundary is moved back
    /// so a `tool_call` / `tool_result` pair is never split.
    ///
    /// The budget is measured against the *projected* history, not the raw one:
    /// folding never shrinks the raw history, so budgeting against it would
    /// re-fire on every tool round and mint a new fold id each time. Because
    /// [`Self::project`] emits the fold marker as the first message, that would
    /// mutate the request prefix and invalidate the provider prompt cache.
    pub fn auto_fold(
        &mut self,
        messages: &[Message],
        context_limit: Option<u64>,
    ) -> Option<String> {
        // No known context limit: auto-fold is disabled rather than guessing
        // a window size (model-driven folds remain available).
        let limit = context_limit? as usize;
        if limit == 0 {
            return None;
        }
        // Leave headroom for the system prompt and the model's reply, while
        // also nudging compaction after roughly 50K new tokens. Long-window
        // models otherwise do not compact until hundreds of thousands of
        // tokens, which makes the context-management UI appear inert.
        const NUDGE_GROWTH_TOKENS: usize = 50_000;
        let budget_bytes = limit.saturating_mul(4).saturating_mul(4) / 5;
        let nudge_bytes = NUDGE_GROWTH_TOKENS.saturating_mul(4);
        let trigger_bytes = budget_bytes.min(self.nudge_floor_bytes.saturating_add(nudge_bytes));
        // Project once and reuse: the projected bytes are tracked in this
        // single variable (refreshed only after a fold is created) instead of
        // re-projecting the whole history for every check.
        let mut projected_bytes = projected_bytes_of(&self.project(messages));
        if projected_bytes <= trigger_bytes {
            return None;
        }

        const KEEP_RECENT: usize = 8;
        const MIN_KEEP_RECENT: usize = 2;

        let mut created = None;
        let mut pass_fold_start: Option<usize> = None;
        let mut pass_fold_id: Option<String> = None;
        // A few very large tool results can exhaust a window before there are
        // eight messages. Try smaller tails, preserving at least the last pair.
        for keep in (MIN_KEEP_RECENT..=KEEP_RECENT).rev().step_by(2) {
            if messages.len() <= keep + 1 {
                continue;
            }
            let mut end = messages.len() - keep - 1;
            while end > 0
                && has_tool_call(&messages[end])
                && is_tool_result_turn(&messages[end + 1])
            {
                end -= 1;
            }
            if end == 0 {
                continue;
            }
            if !self.pins.is_empty() {
                // Select the largest unpinned gap, keeping tool pairs intact.
                let mut start = 0;
                let mut best = None;
                for stop in self
                    .pins
                    .range(..=end)
                    .copied()
                    .chain(std::iter::once(end + 1))
                {
                    let mut until = stop;
                    if start < until && is_tool_result_turn(&messages[start]) {
                        start += 1;
                    }
                    if start < until && has_tool_call(&messages[until - 1]) {
                        until -= 1;
                    }
                    if until > start + 1
                        && !self
                            .folds
                            .iter()
                            .any(|f| f.active && f.start <= start && f.end >= until - 1)
                    {
                        let size = range_projected_bytes(&self.folds, messages, start, until - 1);
                        best = best.max(Some((size, start, until - 1)));
                    }
                    start = stop + 1;
                }
                if let Some((size, a, b)) = best {
                    let summary: String =
                        summarize_range(messages, a, b).chars().take(3000).collect();
                    if summary.len() + 64 < size
                        && let Ok(id) = self.fold(messages, a, b, summary)
                    {
                        return Some(id);
                    }
                }
                continue;
            }
            // Append-only segmented compaction: freeze existing active fold
            // markers so the cached message prefix stays byte-for-byte intact.
            // Within a single `auto_fold()` call, extend the segment created
            // in this pass rather than splitting one pass into tiny fragments.
            // Only merge back to index 0 once more than 4 segments accumulate.
            const MAX_ACTIVE_SEGMENTS: usize = 4;
            let fold_start = if let Some(start) = pass_fold_start {
                start
            } else {
                let active_folds: Vec<&FoldedRange> =
                    self.folds.iter().filter(|f| f.active).collect();
                let covered_end = active_folds.iter().map(|f| f.end).max();
                if let Some(prev_end) = covered_end
                    && end > prev_end
                {
                    let growth = end - prev_end;
                    let threshold = (prev_end / 2).max(8);
                    // A single large result can outweigh many ordinary messages.
                    let hard_overflow = projected_bytes > budget_bytes.saturating_mul(2)
                        && projected_bytes_of(&messages[prev_end + 1..=end]) >= budget_bytes;
                    // Intermediate projections from this pass have not reached the
                    // provider, so there is no cached prefix to protect yet.
                    if growth < threshold && !hard_overflow {
                        return created;
                    }
                    if active_folds.len() < MAX_ACTIVE_SEGMENTS && prev_end + 1 <= end {
                        prev_end + 1
                    } else {
                        0
                    }
                } else {
                    0
                }
            };
            // Re-folding a range that is already covered would only mint a new
            // id and change the request prefix, so reach further in instead.
            if pass_fold_id.is_none()
                && self
                    .folds
                    .iter()
                    .any(|f| f.active && f.start <= end && f.end >= end)
            {
                continue;
            }
            let mut fold_start = fold_start;
            if fold_start > 0 {
                while fold_start < end && is_tool_result_turn(&messages[fold_start]) {
                    fold_start += 1;
                }
                if fold_start >= end {
                    continue;
                }
            }
            let summary = {
                let s = summarize_range(messages, fold_start, end);
                let n = s.chars().count();
                // A fold must be materially cheaper than the range it replaces.
                // Keep enough evidence for continuity without allowing rich
                // assistant/tool snippets to make the summary larger than the
                // tail it was meant to shield.
                if n > 3000 {
                    s.chars().take(3000).collect::<String>() + "…"
                } else {
                    s
                }
            };
            let Ok(id) = self.fold(messages, fold_start, end, summary) else {
                // Fall back to superseding from 0 only if segment boundaries cannot align.
                if fold_start == 0 {
                    break;
                }
                let fallback_summary = {
                    let s = summarize_range(messages, 0, end);
                    if s.chars().count() > 3000 {
                        s.chars().take(3000).collect::<String>() + "…"
                    } else {
                        s
                    }
                };
                let Ok(id) = self.fold(messages, 0, end, fallback_summary) else {
                    break;
                };
                pass_fold_start = Some(0);
                pass_fold_id = Some(id.clone());
                created = Some(id);
                projected_bytes = projected_bytes_of(&self.project(messages));
                if projected_bytes <= budget_bytes {
                    break;
                }
                continue;
            };
            pass_fold_start = Some(fold_start);
            pass_fold_id = Some(id.clone());
            created = Some(id);
            // Refresh the single projection after the fold changes it.
            projected_bytes = projected_bytes_of(&self.project(messages));
            if projected_bytes <= budget_bytes {
                break;
            }
        }
        created
    }

    /// Search across all original messages (including those hidden inside active
    /// folds), annotating hits with `fold_id` so the caller can `unfold` on demand.
    ///
    /// `message_index` is a *projected* index (the view the model sees):
    /// hits inside a fold report the marker position, so indices returned
    /// here can be fed straight back into `context action=fold`.
    pub fn search(&self, messages: &[Message], query: &str) -> Vec<SearchHit> {
        let needle = query.to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let entries = projected_entries(&self.folds, messages.len());
        let mut hits = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            let text = flatten_message(message);
            if text.to_lowercase().contains(&needle) {
                let fold_id = self
                    .folds
                    .iter()
                    .find(|f| f.active && index >= f.start && index <= f.end)
                    .map(|f| f.id.clone());
                let projected_idx = entries
                    .iter()
                    .position(|entry| match entry {
                        ProjectedEntry::Raw(raw) => *raw == index,
                        ProjectedEntry::Marker { start, end } => index >= *start && index <= *end,
                    })
                    .unwrap_or(index);
                hits.push(SearchHit {
                    message_index: projected_idx,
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
            pinned: self
                .pins
                .iter()
                .filter_map(|&raw| self.raw_to_projected(messages.len(), raw))
                .collect(),
            total_messages: messages.len(),
            visible_messages: projected.len(),
            active_folds,
            raw_bytes,
            projected_bytes,
        }
    }
}

/// One entry of the projected view: a verbatim raw message or a fold marker.
#[derive(Debug, Clone, Copy)]
enum ProjectedEntry {
    Raw(usize),
    Marker { start: usize, end: usize },
}

fn projected_entries(folds: &[FoldedRange], history_len: usize) -> Vec<ProjectedEntry> {
    let mut active: Vec<&FoldedRange> = folds.iter().filter(|f| f.active).collect();
    active.sort_by_key(|f| f.start);
    let mut entries = Vec::with_capacity(history_len);
    let mut cursor = 0usize;
    for fold in active {
        if fold.start >= history_len {
            break;
        }
        let end = fold.end.min(history_len - 1);
        if fold.start < cursor {
            continue;
        }
        entries.extend((cursor..fold.start).map(ProjectedEntry::Raw));
        entries.push(ProjectedEntry::Marker {
            start: fold.start,
            end,
        });
        cursor = end + 1;
    }
    entries.extend((cursor..history_len).map(ProjectedEntry::Raw));
    entries
}

/// Translate a projected index to a raw history index (marker → its first raw message).
pub fn projected_to_raw(
    folds: &[FoldedRange],
    history_len: usize,
    projected_idx: usize,
) -> Option<usize> {
    match projected_entries(folds, history_len).get(projected_idx)? {
        ProjectedEntry::Raw(raw) => Some(*raw),
        ProjectedEntry::Marker { start, .. } => Some(*start),
    }
}

/// Translate a raw history index to its projected index (folded raw → marker position).
pub fn raw_to_projected(
    folds: &[FoldedRange],
    history_len: usize,
    raw_idx: usize,
) -> Option<usize> {
    projected_entries(folds, history_len)
        .iter()
        .position(|entry| match entry {
            ProjectedEntry::Raw(raw) => *raw == raw_idx,
            ProjectedEntry::Marker { start, end } => raw_idx >= *start && raw_idx <= *end,
        })
}

/// Translate an inclusive projected range to raw indices, expanding markers at both ends.
pub fn projected_range_to_raw(
    folds: &[FoldedRange],
    history_len: usize,
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    if start > end {
        return None;
    }
    let entries = projected_entries(folds, history_len);
    let raw_start = match entries.get(start)? {
        ProjectedEntry::Raw(raw) => *raw,
        ProjectedEntry::Marker { start, .. } => *start,
    };
    let raw_end = match entries.get(end)? {
        ProjectedEntry::Raw(raw) => *raw,
        ProjectedEntry::Marker { end, .. } => *end,
    };
    (raw_start <= raw_end).then_some((raw_start, raw_end))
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

/// Build a compact, human-readable summary for an auto-folded range.
fn summarize_range(messages: &[Message], start: usize, end: usize) -> String {
    let slice = &messages[start..=end];
    let user_turns = slice.iter().filter(|m| m.role == Role::User).count();
    let mut tool_names: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut snippets: Vec<String> = Vec::new();
    for m in slice {
        for b in &m.content {
            match b {
                ContentBlock::Text(text) if !text.trim().is_empty() => {
                    if snippets.len() < 24 {
                        let role = match m.role {
                            Role::User => "user",
                            Role::Assistant => "assistant",
                            Role::Tool => "tool",
                            Role::System => "system",
                        };
                        snippets.push(format!("{role}: {}", clip(text, 200)));
                    }
                }
                ContentBlock::Image { media_type, .. } => {
                    if snippets.len() < 24 {
                        snippets.push(format!("user: [image: {media_type}]"));
                    }
                }
                ContentBlock::ToolCall(call) => {
                    if !tool_names.contains(&call.name) {
                        tool_names.push(call.name.clone());
                    }
                    for key in ["path", "file_path", "file"] {
                        if let Some(v) = call.arguments.get(key).and_then(Value::as_str)
                            && !paths.contains(&v.to_string())
                        {
                            paths.push(v.to_string());
                        }
                    }
                }
                ContentBlock::ToolResult(r) if snippets.len() < 24 => {
                    snippets.push(format!(
                        "{}: {}",
                        if r.is_error { "error" } else { "result" },
                        clip(&r.content, 160)
                    ));
                }
                _ => {}
            }
        }
    }
    let tool_calls: usize = slice
        .iter()
        .map(|m| {
            m.content
                .iter()
                .filter(|b| matches!(b, ContentBlock::ToolCall(_)))
                .count()
        })
        .sum();
    let mut summary = format!(
        "{} earlier messages compacted ({user_turns} user, {tool_calls} tool calls)",
        slice.len()
    );
    if !tool_names.is_empty() {
        summary.push_str(&format!("; tools: {}", tool_names.join(",")));
    }
    if !paths.is_empty() {
        summary.push_str(&format!("; files: {}", paths.join(", ")));
    }
    for s in &snippets {
        summary.push_str(&format!(
            "
- {s}"
        ));
    }
    summary
}

fn flatten_message(message: &Message) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::ThinkingSigned { text, signature } => {
                parts.push(format!("{text} {signature}"))
            }
            ContentBlock::Text(text) | ContentBlock::Thinking(text) => parts.push(text.clone()),
            ContentBlock::ToolCall(call) => {
                parts.push(format!("tool_call:{} {}", call.name, call.arguments));
            }
            ContentBlock::ToolResult(result) => parts.push(result.content.clone()),
            // Opaque payload: contributes to byte accounting via its data
            // length but has no searchable plaintext.
            ContentBlock::RedactedThinking { data } => parts.push(data.clone()),
            // Text and tool calls are already counted in the canonical blocks.
            ContentBlock::GeminiReplay { .. } => {}
            // Never index raw base64 image payloads in search snippets.
            ContentBlock::Image { media_type, .. } => {
                parts.push(format!("[image: {media_type}]"));
            }
        }
    }
    parts.join(" ")
}

fn message_bytes(message: &Message) -> usize {
    flatten_message(message).len()
}

/// Bytes the provider receives for an already-projected history.
fn projected_bytes_of(projected: &[Message]) -> usize {
    projected.iter().map(message_bytes).sum()
}

/// Currently-projected bytes contributed by raw range `start..=end`, counting
/// any active fold inside it at its marker size rather than raw original size.
fn range_projected_bytes(
    folds: &[FoldedRange],
    messages: &[Message],
    start: usize,
    end: usize,
) -> usize {
    let mut active: Vec<&FoldedRange> = folds
        .iter()
        .filter(|f| f.active && f.start >= start && f.end <= end)
        .collect();
    active.sort_by_key(|f| f.start);
    let mut total = 0usize;
    let mut cursor = start;
    for fold in active {
        if fold.start < cursor {
            continue;
        }
        total += projected_bytes_of(&messages[cursor..fold.start]);
        total += format!(
            "[folded:{} L{} msgs {}..={}] {}",
            fold.id, fold.level, fold.start, fold.end, fold.summary
        )
        .len();
        cursor = fold.end + 1;
    }
    if cursor <= end {
        total += projected_bytes_of(&messages[cursor..=end]);
    }
    total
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
        let id = index
            .fold(&msgs, 0, 3, "Inspected auth.rs; all good.")
            .unwrap();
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
        // The index is projected: the whole fold is the single marker at 0.
        let hits = index.search(&msgs, "secret_needle");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_index, 0);
        assert_eq!(hits[0].fold_id.as_deref(), Some(id.as_str()));

        // A visible hit after the fold is also projected (raw 4 -> projected 1).
        let hits = index.search(&msgs, "billing");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_index, 1);
        assert_eq!(hits[0].fold_id, None);

        // Unfolding restores the exact original history.
        index.unfold(&id).unwrap();
        assert_eq!(index.project(&msgs), msgs);
        assert_eq!(index.status(&msgs).active_folds, 0);
    }

    #[test]
    fn auto_fold_shrinks_old_context_without_splitting_tool_pairs() {
        let mut msgs = Vec::new();
        for i in 0..12 {
            msgs.push(Message::user(format!("question {i} {}", "x".repeat(120))));
            if i % 3 == 0 {
                let id = format!("c{i}");
                msgs.push(Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                    id: id.clone(),
                    name: "Read".into(),
                    arguments: json!({"path": "a.rs"}),
                })]));
                msgs.push(Message::new(
                    Role::Tool,
                    vec![ContentBlock::ToolResult(ToolResult {
                        tool_call_id: id,
                        content: "file body".into(),
                        is_error: false,
                    })],
                ));
            } else {
                msgs.push(Message::assistant(vec![ContentBlock::text(
                    "answer ".repeat(40),
                )]));
            }
        }

        let mut index = CompactionIndex::new();
        // Unknown context limit disables auto-fold entirely (no guessed window),
        // even for a history far beyond any plausible budget.
        let mut oversized = msgs.clone();
        oversized.push(Message::user("x".repeat(500_000)));
        assert_eq!(index.auto_fold(&oversized, None), None);
        assert!(index.folds().is_empty());
        assert_eq!(index.auto_fold(&msgs, None), None);
        assert_eq!(index.auto_fold(&msgs, Some(10_000)), None);

        let id = index.auto_fold(&msgs, Some(200)).expect("auto fold");
        let fold = index
            .folds()
            .iter()
            .find(|f| f.id == id && f.active)
            .expect("active fold");
        // The cut never separates a tool call from its result.
        if has_tool_call(&msgs[fold.end]) {
            assert!(!is_tool_result_turn(&msgs[fold.end + 1]));
        }
        // Projection is what the provider receives: it must actually shrink.
        let projected = index.project(&msgs);
        assert!(projected.len() < msgs.len());
        assert_eq!(index.status(&msgs).active_folds, 1);
    }

    #[test]
    fn auto_fold_is_idempotent_so_the_request_prefix_stays_cacheable() {
        let mut msgs = Vec::new();
        for i in 0..12 {
            msgs.push(Message::user(format!("question {i} {}", "x".repeat(120))));
            msgs.push(Message::assistant(vec![ContentBlock::text(
                "answer ".repeat(40),
            )]));
        }

        let mut index = CompactionIndex::new();
        let first = index.auto_fold(&msgs, Some(200)).expect("auto fold");
        let prefix = index.project(&msgs);
        let folds_after_first = index.folds().len();

        // A later tool round with the same history must not re-fold: a new fold
        // id would change the first projected message and bust the prompt cache.
        assert_eq!(index.auto_fold(&msgs, Some(200)), None);
        assert_eq!(index.folds().len(), folds_after_first);
        assert_eq!(index.project(&msgs), prefix);

        let marker = prefix.first().expect("fold marker leads the request");
        assert!(
            flatten_message(marker).contains(&first),
            "fold marker must stay the same id: {}",
            flatten_message(marker)
        );
    }

    #[test]
    fn auto_fold_does_not_rewrite_prefix_for_small_growth() {
        let mut msgs = Vec::new();
        for i in 0..12 {
            msgs.push(Message::user(format!("question {i} {}", "x".repeat(120))));
            msgs.push(Message::assistant(vec![ContentBlock::text(
                "answer ".repeat(40),
            )]));
        }

        let mut index = CompactionIndex::new();
        let first = index.auto_fold(&msgs, Some(200)).expect("auto fold");
        let covered = index
            .folds()
            .iter()
            .find(|f| f.id == first && f.active)
            .expect("active fold")
            .end;
        let prefix = index.project(&msgs);

        // One more tool round (+2 messages): the candidate fold would grow
        // by 2, far below the amortization threshold — prefix must not move.
        msgs.push(Message::user(format!("question 12 {}", "x".repeat(120))));
        msgs.push(Message::assistant(vec![ContentBlock::text(
            "answer ".repeat(40),
        )]));
        assert_eq!(index.auto_fold(&msgs, Some(200)), None);
        assert_eq!(index.project(&msgs).first(), prefix.first());

        // Substantial growth (>= covered/2, min 8) does extend the fold.
        for i in 13..21 {
            msgs.push(Message::user(format!("question {i} {}", "x".repeat(120))));
            msgs.push(Message::assistant(vec![ContentBlock::text(
                "answer ".repeat(40),
            )]));
        }
        let _ = covered;
        assert!(
            index.auto_fold(&msgs, Some(200)).is_some() || {
                // Hard-overflow path may also have fired earlier; either way an
                // active fold starting at 0 must cover the deeper range now.
                index
                    .folds()
                    .iter()
                    .any(|f| f.active && f.start == 0 && f.end > covered)
            }
        );
    }

    #[test]
    fn short_oversized_history_folds_and_can_be_restored() {
        let mut msgs = sample_conversation();
        msgs[0] = Message::user("long question".repeat(1000));
        msgs.push(Message::user("latest"));
        msgs.push(Message::assistant(vec![ContentBlock::text("answer")]));
        let mut index = CompactionIndex::new();
        let id = index.auto_fold(&msgs, Some(1000)).expect("short history");
        let projected = index.project(&msgs);
        assert!(projected_bytes_of(&projected) < 4000);
        assert!(projected.ends_with(&msgs[msgs.len() - 2..]));
        index.unfold(&id).unwrap();
        assert_eq!(index.project(&msgs), msgs);
    }

    #[test]
    fn auto_fold_appends_segments_without_rewriting_existing_fold_marker() {
        let mut msgs = Vec::new();
        for i in 0..12 {
            msgs.push(Message::user(format!("question {i} {}", "x".repeat(120))));
            msgs.push(Message::assistant(vec![ContentBlock::text(
                "answer ".repeat(40),
            )]));
        }

        let mut index = CompactionIndex::new();
        let first_id = index.auto_fold(&msgs, Some(200)).expect("first fold");
        let first_marker = index.project(&msgs)[0].clone();

        for i in 12..30 {
            msgs.push(Message::user(format!("question {i} {}", "x".repeat(120))));
            msgs.push(Message::assistant(vec![ContentBlock::text(
                "answer ".repeat(40),
            )]));
        }
        let second_id = index.auto_fold(&msgs, Some(200)).expect("second fold");
        assert_ne!(first_id, second_id);

        let projected = index.project(&msgs);
        assert_eq!(
            projected[0], first_marker,
            "first fold marker must remain byte-for-byte frozen to preserve prompt cache"
        );
        let active: Vec<&FoldedRange> = index.folds().iter().filter(|f| f.active).collect();
        assert_eq!(active.len(), 2, "{active:?}");
        assert!(active[1].start > active[0].end, "{active:?}");
    }

    #[test]
    fn auto_fold_reaches_beyond_an_existing_marker() {
        let mut msgs = vec![Message::user("x"); 14];
        msgs[9] = Message::user("y".repeat(20_000));
        let mut index = CompactionIndex::new();
        index.fold(&msgs, 0, 8, "previous").unwrap();
        let id = index.auto_fold(&msgs, Some(1000)).unwrap();
        assert!(index.folds().iter().any(|f| f.id == id && f.end >= 9));
        assert!(index.status(&msgs).projected_bytes < 4000);
    }

    #[test]
    fn auto_fold_reaches_past_the_keep_recent_floor_for_an_oversized_tail() {
        // Tail alone blows the budget: the first pass keeps 8 recent messages
        // and stays over, so folding must continue deeper rather than resending.
        let mut msgs = Vec::new();
        for i in 0..14 {
            msgs.push(Message::user(format!("q{i} {}", "x".repeat(400))));
            msgs.push(Message::assistant(vec![ContentBlock::text(
                "a".repeat(400),
            )]));
        }

        let mut index = CompactionIndex::new();
        index.auto_fold(&msgs, Some(300)).expect("auto fold");
        let status = index.status(&msgs);
        assert!(
            status.projected_bytes < status.raw_bytes / 2,
            "projection must shrink substantially: {status:?}"
        );
    }

    #[test]
    fn projected_indices_translate_to_raw_spans() {
        let msgs: Vec<Message> = (0..6).map(|i| Message::user(format!("m{i}"))).collect();
        let mut index = CompactionIndex::new();
        let inner = index.fold(&msgs, 1, 2, "b-c").unwrap();

        // Projected view: [m0, marker(1..=2), m3, m4, m5]
        assert_eq!(index.project(&msgs).len(), 5);
        assert_eq!(index.raw_to_projected(6, 0), Some(0));
        assert_eq!(index.raw_to_projected(6, 1), Some(1));
        assert_eq!(index.raw_to_projected(6, 2), Some(1));
        assert_eq!(index.raw_to_projected(6, 3), Some(2));
        assert_eq!(index.raw_to_projected(6, 5), Some(4));
        assert_eq!(index.projected_to_raw(6, 0), Some(0));
        assert_eq!(index.projected_to_raw(6, 1), Some(1));
        assert_eq!(index.projected_to_raw(6, 2), Some(3));
        assert_eq!(index.projected_to_raw(6, 5), None);

        // Folding projected 1..=3 (marker..m4) must expand to raw 1..=4,
        // superseding the inner fold.
        assert_eq!(index.projected_range_to_raw(6, 1, 3), Some((1, 4)));
        assert_eq!(index.projected_range_to_raw(6, 1, 1), Some((1, 2)));
        let (_, raw_start, raw_end) = {
            let (s, e) = index.projected_range_to_raw(6, 1, 3).unwrap();
            ((), s, e)
        };
        let outer = index.fold(&msgs, raw_start, raw_end, "b-e").unwrap();
        let outer_fold = index.folds().iter().find(|f| f.id == outer).unwrap();
        assert_eq!((outer_fold.start, outer_fold.end), (1, 4));
        assert_eq!(outer_fold.level, 2);
        assert!(!index.folds().iter().find(|f| f.id == inner).unwrap().active);
    }

    #[test]
    fn unfold_of_superseded_fold_errors_as_covered() {
        let msgs = sample_conversation();
        let mut index = CompactionIndex::new();
        let inner = index.fold(&msgs, 0, 2, "Read auth.rs").unwrap();
        let outer = index.fold(&msgs, 0, 3, "Full auth review").unwrap();

        let error = index.unfold(&inner).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("covered"), "{text}");
        assert!(text.contains(&outer), "{text}");

        index.unfold(&outer).unwrap();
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

#[test]
fn pinned_survives_pressure_and_reload() {
    let history = vec![Message::user("x".repeat(4000)); 15];
    let mut index = CompactionIndex::new();
    index.pin(history.len(), 0, true).unwrap();
    let mut index: CompactionIndex =
        serde_json::from_str(&serde_json::to_string(&index).unwrap()).unwrap();
    assert!(index.auto_fold(&history, Some(1000)).is_some());
    assert_eq!(index.project(&history)[0], history[0]);
    assert!(index.fold(&history, 0, 0, "hidden").is_err());
    index.pin(history.len(), 0, false).unwrap();
    index.fold(&history, 0, 0, "hidden").unwrap();
}
