//! `apply_patch`: atomic multi-file patch tool using the Codex/GPT patch DSL.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
const END_PATCH_MARKER: &str = "*** End Patch";
const ENV_ID_MARKER: &str = "*** Environment ID: ";
const ADD_FILE_MARKER: &str = "*** Add File: ";
const DELETE_FILE_MARKER: &str = "*** Delete File: ";
const UPDATE_FILE_MARKER: &str = "*** Update File: ";
const MOVE_TO_MARKER: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const CHANGE_CONTEXT_MARKER: &str = "@@ ";
const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

pub struct ApplyPatch;

#[async_trait]
impl Tool for ApplyPatch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "Apply a multi-file patch in `apply_patch` format (`*** Begin Patch` ... `*** End Patch`). Supports `*** Add File: <path>`, `*** Update File: <path>` (with optional `*** Move to: <new_path>`, `@@` context anchors, `-`/`+`/` ` lines, and optional `*** End of File`), and `*** Delete File: <path>`. All paths are validated against the workspace root and checkpoints are saved first.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "string",
                        "description": "Patch text in apply_patch format (*** Begin Patch ... *** End Patch)."
                    }
                },
                "required": ["patch"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(patch) = input
            .get("patch")
            .or_else(|| input.get("input"))
            .and_then(Value::as_str)
        else {
            return ToolResult::error("missing `patch`");
        };

        let hunks = match parse_patch(patch) {
            Ok(hunks) => hunks,
            Err(err) => return ToolResult::error(err),
        };

        match apply_hunks(ctx, &hunks).await {
            Ok(summary) => ToolResult::ok(summary),
            Err(err) => ToolResult::error(err),
        }
    }
}

/// Extract destination paths written or modified by a patch (for post-edit LSP diagnostics).
pub(crate) fn extract_written_paths(patch: &str) -> Vec<String> {
    let Ok(hunks) = parse_patch(patch) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for hunk in hunks {
        let path = match hunk {
            Hunk::Add { path, .. } => Some(path),
            Hunk::Update {
                path, move_path, ..
            } => Some(move_path.unwrap_or(path)),
            Hunk::Delete { .. } => None,
        };
        if let Some(p) = path
            && seen.insert(p.clone())
        {
            paths.push(p);
        }
    }
    paths
}

#[derive(Debug, PartialEq, Clone)]
enum Hunk {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_path: Option<String>,
        chunks: Vec<UpdateChunk>,
    },
}

#[derive(Debug, Default, PartialEq, Clone)]
struct UpdateChunk {
    change_context: Option<String>,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    is_end_of_file: bool,
}

fn parse_patch(patch: &str) -> Result<Vec<Hunk>, String> {
    let raw_lines: Vec<&str> = patch.trim().lines().collect();
    let lines = strip_heredoc_if_present(&raw_lines);

    if lines.is_empty() {
        return Err("invalid patch: empty patch".into());
    }
    let first = lines[0].trim();
    if first != BEGIN_PATCH_MARKER {
        return Err(format!(
            "invalid patch: line 1 must be `{BEGIN_PATCH_MARKER}`, got `{first}`"
        ));
    }
    if lines.len() < 2 || lines[lines.len() - 1].trim() != END_PATCH_MARKER {
        return Err(format!(
            "invalid patch: last line must be `{END_PATCH_MARKER}`"
        ));
    }

    let mut idx = 1;
    let end = lines.len() - 1;
    if idx < end && lines[idx].trim_start().starts_with(ENV_ID_MARKER) {
        idx += 1;
    }

    let mut hunks = Vec::new();
    while idx < end {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }
        let line_no = idx + 1;
        if let Some(path) = trimmed.strip_prefix(ADD_FILE_MARKER) {
            let path = path.trim();
            if path.is_empty() {
                return Err(format!(
                    "invalid hunk at line {line_no}: empty path in `{ADD_FILE_MARKER}`"
                ));
            }
            idx += 1;
            let mut added_lines = Vec::new();
            while idx < end {
                let body = lines[idx];
                if let Some(rest) = body.strip_prefix('+') {
                    added_lines.push(rest);
                    idx += 1;
                } else {
                    break;
                }
            }
            let contents = if added_lines.is_empty() {
                String::new()
            } else {
                let mut s = added_lines.join("\n");
                s.push('\n');
                s
            };
            hunks.push(Hunk::Add {
                path: path.to_string(),
                contents,
            });
        } else if let Some(path) = trimmed.strip_prefix(DELETE_FILE_MARKER) {
            let path = path.trim();
            if path.is_empty() {
                return Err(format!(
                    "invalid hunk at line {line_no}: empty path in `{DELETE_FILE_MARKER}`"
                ));
            }
            idx += 1;
            hunks.push(Hunk::Delete {
                path: path.to_string(),
            });
        } else if let Some(path) = trimmed.strip_prefix(UPDATE_FILE_MARKER) {
            let path = path.trim();
            if path.is_empty() {
                return Err(format!(
                    "invalid hunk at line {line_no}: empty path in `{UPDATE_FILE_MARKER}`"
                ));
            }
            idx += 1;
            let mut move_path = None;
            if idx < end
                && let Some(dest) = lines[idx].trim().strip_prefix(MOVE_TO_MARKER)
            {
                let dest = dest.trim();
                if dest.is_empty() {
                    return Err(format!(
                        "invalid hunk at line {}: empty path in `{MOVE_TO_MARKER}`",
                        idx + 1
                    ));
                }
                move_path = Some(dest.to_string());
                idx += 1;
            }

            let mut chunks = Vec::new();
            let mut current: Option<UpdateChunk> = None;

            while idx < end {
                let body = lines[idx];
                let body_trimmed = body.trim();

                if body_trimmed.starts_with(ADD_FILE_MARKER)
                    || body_trimmed.starts_with(DELETE_FILE_MARKER)
                    || body_trimmed.starts_with(UPDATE_FILE_MARKER)
                {
                    break;
                }

                if body_trimmed == EOF_MARKER {
                    if let Some(mut chunk) = current.take() {
                        chunk.is_end_of_file = true;
                        chunks.push(chunk);
                    } else {
                        return Err(format!(
                            "invalid hunk at line {}: unexpected `{EOF_MARKER}` outside chunk",
                            idx + 1
                        ));
                    }
                    idx += 1;
                    continue;
                }

                if let Some(ctx) = body_trimmed.strip_prefix(CHANGE_CONTEXT_MARKER) {
                    if let Some(chunk) = current.take() {
                        chunks.push(chunk);
                    }
                    current = Some(UpdateChunk {
                        change_context: Some(ctx.to_string()),
                        ..Default::default()
                    });
                    idx += 1;
                    continue;
                }

                if body_trimmed == EMPTY_CHANGE_CONTEXT_MARKER {
                    if let Some(chunk) = current.take() {
                        chunks.push(chunk);
                    }
                    current = Some(UpdateChunk::default());
                    idx += 1;
                    continue;
                }

                if body.is_empty() {
                    // Models frequently drop the trailing space on blank context lines.
                    let chunk = current.get_or_insert_with(UpdateChunk::default);
                    chunk.old_lines.push(String::new());
                    chunk.new_lines.push(String::new());
                    idx += 1;
                    continue;
                }

                let mut chars = body.chars();
                match chars.next() {
                    Some(' ') => {
                        let rest = chars.as_str().to_string();
                        let chunk = current.get_or_insert_with(UpdateChunk::default);
                        chunk.old_lines.push(rest.clone());
                        chunk.new_lines.push(rest);
                        idx += 1;
                    }
                    Some('-') => {
                        let rest = chars.as_str().to_string();
                        let chunk = current.get_or_insert_with(UpdateChunk::default);
                        chunk.old_lines.push(rest);
                        idx += 1;
                    }
                    Some('+') => {
                        let rest = chars.as_str().to_string();
                        let chunk = current.get_or_insert_with(UpdateChunk::default);
                        chunk.new_lines.push(rest);
                        idx += 1;
                    }
                    _ => {
                        return Err(format!(
                            "invalid hunk at line {}: expected ` `, `-`, `+`, or `@@`, got `{body}`",
                            idx + 1
                        ));
                    }
                }
            }

            if let Some(chunk) = current.take() {
                chunks.push(chunk);
            }

            if chunks.is_empty() && move_path.is_none() {
                return Err(format!(
                    "invalid hunk at line {line_no}: update for `{path}` has no chunks"
                ));
            }

            hunks.push(Hunk::Update {
                path: path.to_string(),
                move_path,
                chunks,
            });
        } else {
            return Err(format!(
                "invalid hunk at line {line_no}: unexpected line `{trimmed}`"
            ));
        }
    }

    if hunks.is_empty() {
        return Err("invalid patch: no file hunks found".into());
    }

    Ok(hunks)
}

fn strip_heredoc_if_present<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    if lines.len() >= 4 {
        let first = lines[0].trim();
        let last = lines[lines.len() - 1].trim();
        if matches!(first, "<<EOF" | "<<'EOF'" | "<<\"EOF\"") && last.ends_with("EOF") {
            return &lines[1..lines.len() - 1];
        }
    }
    lines
}

#[derive(Clone)]
enum StagedState {
    Present(String),
    Deleted,
}

async fn load_staged<'a>(
    ctx: &ToolContext,
    staged: &'a mut BTreeMap<PathBuf, StagedState>,
    path: &PathBuf,
) -> Result<&'a StagedState, String> {
    if !staged.contains_key(path) {
        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(|err| format!("cannot read `{}`: {err}", ctx.display(path)))?;
        staged.insert(path.clone(), StagedState::Present(content));
    }
    Ok(staged.get(path).expect("inserted above"))
}

async fn apply_hunks(ctx: &ToolContext, hunks: &[Hunk]) -> Result<String, String> {
    // Phase 1: Validate all paths, read inputs, and compute all edits in memory.
    let mut staged: BTreeMap<PathBuf, StagedState> = BTreeMap::new();
    let mut existing_on_disk: BTreeSet<PathBuf> = BTreeSet::new();
    let mut operations: Vec<String> = Vec::new();

    for hunk in hunks {
        match hunk {
            Hunk::Add { path, contents } => {
                let resolved = ctx.resolve(path).map_err(|e| e.to_string())?;
                if tokio::fs::try_exists(&resolved).await.unwrap_or(false) {
                    existing_on_disk.insert(resolved.clone());
                }
                staged.insert(resolved.clone(), StagedState::Present(contents.clone()));
                operations.push(format!("A {}", ctx.display(&resolved)));
            }
            Hunk::Delete { path } => {
                let resolved = ctx.resolve(path).map_err(|e| e.to_string())?;
                if !staged.contains_key(&resolved) {
                    let meta = tokio::fs::metadata(&resolved).await.map_err(|err| {
                        format!("cannot delete `{}`: {err}", ctx.display(&resolved))
                    })?;
                    if !meta.is_file() {
                        return Err(format!(
                            "cannot delete `{}`: not a regular file",
                            ctx.display(&resolved)
                        ));
                    }
                    existing_on_disk.insert(resolved.clone());
                } else if matches!(staged.get(&resolved), Some(StagedState::Deleted)) {
                    return Err(format!(
                        "cannot delete `{}`: already deleted in this patch",
                        ctx.display(&resolved)
                    ));
                }
                staged.insert(resolved.clone(), StagedState::Deleted);
                operations.push(format!("D {}", ctx.display(&resolved)));
            }
            Hunk::Update {
                path,
                move_path,
                chunks,
            } => {
                let src = ctx.resolve(path).map_err(|e| e.to_string())?;
                let dest = match move_path {
                    Some(m) => ctx.resolve(m).map_err(|e| e.to_string())?,
                    None => src.clone(),
                };

                if !staged.contains_key(&src) {
                    existing_on_disk.insert(src.clone());
                }
                if dest != src && tokio::fs::try_exists(&dest).await.unwrap_or(false) {
                    existing_on_disk.insert(dest.clone());
                }

                let current_text = match load_staged(ctx, &mut staged, &src).await? {
                    StagedState::Present(text) => text.clone(),
                    StagedState::Deleted => {
                        return Err(format!(
                            "cannot update `{}`: deleted earlier in this patch",
                            ctx.display(&src)
                        ));
                    }
                };

                let updated_text = if chunks.is_empty() {
                    current_text
                } else {
                    apply_chunks(&current_text, &ctx.display(&src), chunks)?
                };

                if dest != src {
                    staged.insert(src.clone(), StagedState::Deleted);
                    staged.insert(dest.clone(), StagedState::Present(updated_text));
                    operations.push(format!("R {} -> {}", ctx.display(&src), ctx.display(&dest)));
                } else {
                    staged.insert(src.clone(), StagedState::Present(updated_text));
                    operations.push(format!("M {}", ctx.display(&src)));
                }
            }
        }
    }

    // Phase 2: Save checkpoints for all pre-existing affected files, then
    // commit atomically: write every payload to a temp file beside its
    // target first (any failure leaves the workspace untouched), rename
    // all into place, and only then delete. A mid-rename failure rolls the
    // already-renamed files back from their checkpoints.
    let mut checkpoint_count = 0usize;
    let mut backups: BTreeMap<PathBuf, Option<PathBuf>> = BTreeMap::new();
    for path in &existing_on_disk {
        if let Some(StagedState::Present(_) | StagedState::Deleted) = staged.get(path) {
            match ctx.checkpoints().save(path) {
                Ok(saved) => {
                    if saved.is_some() {
                        checkpoint_count += 1;
                    }
                    backups.insert(path.clone(), saved);
                }
                Err(err) => {
                    return Err(format!(
                        "checkpoint failed for `{}`: {err}",
                        ctx.display(path)
                    ));
                }
            }
        }
    }

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let mut temps: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (path, state) in &staged {
        if let StagedState::Present(contents) = state {
            if let Some(parent) = path.parent() {
                if let Err(err) = tokio::fs::create_dir_all(parent).await {
                    for (_, temp) in &temps {
                        let _ = tokio::fs::remove_file(temp).await;
                    }
                    return Err(format!("cannot create `{}`: {err}", parent.display()));
                }
            }
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp = path.with_extension(format!("myriad-tmp-{}-{seq}", std::process::id()));
            if let Err(err) = tokio::fs::write(&temp, contents).await {
                for (_, temp) in &temps {
                    let _ = tokio::fs::remove_file(temp).await;
                }
                return Err(format!("cannot write `{}`: {err}", ctx.display(path)));
            }
            if let Ok(metadata) = tokio::fs::metadata(path).await
                && let Err(err) = tokio::fs::set_permissions(&temp, metadata.permissions()).await
            {
                let _ = tokio::fs::remove_file(&temp).await;
                for (_, temp) in &temps {
                    let _ = tokio::fs::remove_file(temp).await;
                }
                return Err(format!(
                    "cannot preserve permissions for `{}`: {err}",
                    ctx.display(path)
                ));
            }
            temps.push((path.clone(), temp));
        }
    }

    let mut renamed: Vec<PathBuf> = Vec::new();
    for (target, temp) in &temps {
        if let Err(err) = tokio::fs::rename(temp, target).await {
            // Roll back targets already renamed in this batch.
            for done in &renamed {
                match backups.get(done) {
                    Some(Some(backup)) => {
                        let _ = tokio::fs::copy(backup, done).await;
                    }
                    _ => {
                        let _ = tokio::fs::remove_file(done).await;
                    }
                }
            }
            for (_, temp) in &temps {
                let _ = tokio::fs::remove_file(temp).await;
            }
            return Err(format!(
                "cannot write `{}`: {err} (rolled back {})",
                ctx.display(target),
                renamed.len()
            ));
        }
        renamed.push(target.clone());
    }

    let mut deleted: Vec<PathBuf> = Vec::new();
    for (path, state) in &staged {
        if matches!(state, StagedState::Deleted)
            && tokio::fs::try_exists(path).await.unwrap_or(false)
        {
            if let Err(err) = tokio::fs::remove_file(path).await {
                // Renames have already committed at this point. Restore both
                // renamed targets and deletes completed earlier in this pass.
                for done in renamed.iter().chain(deleted.iter()) {
                    match backups.get(done) {
                        Some(Some(backup)) => {
                            let _ = tokio::fs::copy(backup, done).await;
                        }
                        _ => {
                            let _ = tokio::fs::remove_file(done).await;
                        }
                    }
                }
                return Err(format!(
                    "cannot delete `{}`: {err} (rolled back {} renamed, {} deleted files)",
                    ctx.display(path),
                    renamed.len(),
                    deleted.len()
                ));
            }
            deleted.push(path.clone());
        }
    }

    let mut out = format!(
        "Success. Updated the following files:\n{}",
        operations.join("\n")
    );
    if checkpoint_count > 0 {
        out.push_str(&format!("\n({checkpoint_count} checkpoint(s) saved)"));
    }
    Ok(out)
}

fn apply_chunks(
    original: &str,
    display_path: &str,
    chunks: &[UpdateChunk],
) -> Result<String, String> {
    let uses_crlf = original.contains("\r\n");
    let had_trailing_newline = original.ends_with('\n');

    let mut lines: Vec<String> = original
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if had_trailing_newline {
        lines.pop();
    }

    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut line_index: usize = 0;

    for chunk in chunks {
        if let Some(ctx_line) = &chunk.change_context {
            if let Some(idx) =
                seek_sequence(&lines, std::slice::from_ref(ctx_line), line_index, false)
            {
                line_index = idx + 1;
            } else {
                return Err(format!(
                    "failed to find context `{ctx_line}` in `{display_path}`"
                ));
            }
        }

        if chunk.old_lines.is_empty() {
            // Pure-insertion chunk: land at the chunk cursor (right after
            // `change_context` when given), NOT silently at EOF. Only an
            // explicit end-of-file chunk appends.
            let at = if chunk.is_end_of_file {
                lines.len()
            } else {
                line_index.min(lines.len())
            };
            replacements.push((at, 0, chunk.new_lines.clone()));
            continue;
        }

        let mut pattern: &[String] = &chunk.old_lines;
        let mut new_slice: &[String] = &chunk.new_lines;
        let mut found = seek_sequence(&lines, pattern, line_index, chunk.is_end_of_file);

        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            found = seek_sequence(&lines, pattern, line_index, chunk.is_end_of_file);
        }

        let Some(start_idx) = found else {
            return Err(format!(
                "failed to find expected lines in `{display_path}`:\n{}",
                chunk.old_lines.join("\n")
            ));
        };

        replacements.push((start_idx, pattern.len(), new_slice.to_vec()));
        line_index = start_idx + pattern.len();
    }

    // Apply in reverse order so earlier splice indices remain valid.
    replacements.sort_by_key(|(idx, _, _)| *idx);
    for (start_idx, old_len, new_lines) in replacements.into_iter().rev() {
        lines.splice(start_idx..start_idx + old_len, new_lines);
    }

    let line_ending = if uses_crlf { "\r\n" } else { "\n" };
    let mut result = lines.join(line_ending);
    if !lines.is_empty() && (had_trailing_newline || !original.is_empty()) {
        // Keep trailing newline if original had one (or if file became non-empty from empty).
        if had_trailing_newline || original.is_empty() {
            result.push_str(line_ending);
        }
    }
    Ok(result)
}

/// Attempt to locate `pattern` within `lines` starting at or after `start`,
/// using 4-pass decreasing strictness (exact -> rstrip -> trim -> unicode-normalised).
fn seek_sequence(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    if pattern.len() > lines.len() {
        return None;
    }

    let eof_start = if eof && lines.len() >= pattern.len() {
        (lines.len() - pattern.len()).max(start)
    } else {
        start
    };

    if let Some(pos) = seek_from(lines, pattern, eof_start) {
        return Some(pos);
    }
    if eof && eof_start > start {
        return seek_from(lines, pattern, start);
    }
    None
}

fn seek_from(lines: &[String], pattern: &[String], search_start: usize) -> Option<usize> {
    let last_start = lines.len().saturating_sub(pattern.len());
    if search_start > last_start {
        return None;
    }

    // 1. Exact match
    for i in search_start..=last_start {
        if lines[i..i + pattern.len()] == *pattern {
            return Some(i);
        }
    }

    // Passes 2-4 are deliberately fuzzy: a short pattern (`}`) matches
    // everywhere under trimming. Only accept a fuzzy hit when it is unique
    // in the search window — an ambiguous fuzzy match is reported as not
    // found rather than silently editing the first look-alike region.
    let unique_match = |matches_line: &dyn Fn(&str, &str) -> bool| -> Option<usize> {
        let mut found: Option<usize> = None;
        for i in search_start..=last_start {
            if pattern
                .iter()
                .enumerate()
                .all(|(p, pat)| matches_line(&lines[i + p], pat))
            {
                if found.is_some() {
                    return None;
                }
                found = Some(i);
            }
        }
        found
    };

    // 2. Trailing whitespace trimmed
    if let Some(pos) = unique_match(&|line: &str, pat: &str| line.trim_end() == pat.trim_end()) {
        return Some(pos);
    }

    // 3. Both sides trimmed
    if let Some(pos) = unique_match(&|line: &str, pat: &str| line.trim() == pat.trim()) {
        return Some(pos);
    }

    // 4. Unicode punctuation normalised + trimmed
    if let Some(pos) =
        unique_match(&|line: &str, pat: &str| normalise_unicode(line) == normalise_unicode(pat))
    {
        return Some(pos);
    }

    None
}

fn normalise_unicode(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
            | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
            | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_vec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn seek_sequence_handles_exact_ws_unicode_and_eof() {
        let lines = to_vec(&["alpha", "  beta  ", "gamma — delta", "tail"]);
        assert_eq!(
            seek_sequence(&lines, &to_vec(&["alpha"]), 0, false),
            Some(0)
        );
        assert_eq!(seek_sequence(&lines, &to_vec(&["beta"]), 0, false), Some(1));
        assert_eq!(
            seek_sequence(&lines, &to_vec(&["gamma - delta"]), 0, false),
            Some(2)
        );
        assert_eq!(seek_sequence(&lines, &to_vec(&["tail"]), 0, true), Some(3));
        assert_eq!(
            seek_sequence(&lines, &to_vec(&["a", "b", "c", "d", "e"]), 0, false),
            None
        );
    }

    #[test]
    fn insert_only_chunk_lands_after_its_context_not_eof() {
        let chunks = vec![UpdateChunk {
            change_context: Some("alpha".into()),
            old_lines: vec![],
            new_lines: vec!["inserted".into()],
            is_end_of_file: false,
        }];
        let out = apply_chunks("alpha\nbeta\ngamma\n", "f.txt", &chunks).unwrap();
        assert_eq!(out, "alpha\ninserted\nbeta\ngamma\n");

        // Explicit EOF chunks still append.
        let chunks = vec![UpdateChunk {
            change_context: None,
            old_lines: vec![],
            new_lines: vec!["tail".into()],
            is_end_of_file: true,
        }];
        let out = apply_chunks("alpha\nbeta\n", "f.txt", &chunks).unwrap();
        assert_eq!(out, "alpha\nbeta\ntail\n");
    }

    #[test]
    fn fuzzy_match_rejects_ambiguous_single_line_pattern() {
        // Trimmed '}' matches two regions: fuzzy passes must not pick one.
        let lines = to_vec(&["fn a() {", "}", "fn b() {", "}"]);
        assert_eq!(seek_sequence(&lines, &to_vec(&[" } "]), 0, false), None);
        // Exact match still resolves to the first occurrence.
        assert_eq!(seek_sequence(&lines, &to_vec(&["}"]), 0, false), Some(1));
    }

    #[test]
    fn parser_supports_heredoc_empty_context_and_all_hunk_types() {
        let patch = "\
<<'EOF'
*** Begin Patch
*** Add File: new.txt
+hello
+world
*** Update File: old.txt
*** Move to: renamed.txt
@@ fn main
 line1

-old
+new
*** End of File
*** Delete File: dead.txt
*** End Patch
EOF";
        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 3);
        assert!(matches!(
            &hunks[0],
            Hunk::Add { path, contents } if path == "new.txt" && contents == "hello\nworld\n"
        ));
        assert!(matches!(
            &hunks[1],
            Hunk::Update { path, move_path: Some(m), chunks }
                if path == "old.txt" && m == "renamed.txt" && chunks.len() == 1 && chunks[0].is_end_of_file
        ));
        assert!(matches!(&hunks[2], Hunk::Delete { path } if path == "dead.txt"));
    }

    #[test]
    fn parser_rejects_missing_markers() {
        assert!(parse_patch("*** Add File: a.txt\n+x\n*** End Patch").is_err());
        assert!(parse_patch("*** Begin Patch\n*** Add File: a.txt\n+x").is_err());
        assert!(parse_patch("*** Begin Patch\n*** End Patch").is_err());
    }
}
