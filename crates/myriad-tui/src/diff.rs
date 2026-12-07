//! Syntax-highlighted unified diff rendering.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

/// Turn a unified diff into styled lines (green additions, red removals,
/// accent hunks, dim file headers).
pub fn highlight_diff(diff: &str) -> Vec<Line<'static>> {
    diff.lines()
        .map(|line| {
            let style = if line.starts_with("+++") || line.starts_with("---") {
                theme::bold(theme::muted())
            } else if line.starts_with('+') {
                Style::default().fg(theme::DIFF_ADD).bg(theme::DIFF_ADD_BG)
            } else if line.starts_with('-') {
                Style::default().fg(theme::DIFF_DEL).bg(theme::DIFF_DEL_BG)
            } else if line.starts_with("@@") {
                Style::default().fg(theme::DIFF_HUNK)
            } else if line.starts_with("diff ") || line.starts_with("index ") {
                theme::dim()
            } else if line.starts_with('\u{2026}') {
                theme::italic(theme::dim())
            } else {
                theme::muted()
            };
            Line::from(Span::styled(line.to_string(), style))
        })
        .collect()
}

/// True when the diff contains at least one changed line.
pub fn has_changes(diff: &str) -> bool {
    diff.lines().any(|line| {
        (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_additions_removals_and_hunks() {
        let lines = highlight_diff(
            "diff --git a/a.rs b/a.rs\n@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = 2;\n context",
        );
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::DIM));
        assert_eq!(lines[1].spans[0].style.fg, Some(theme::DIFF_HUNK));
        assert_eq!(lines[2].spans[0].style.fg, Some(theme::DIFF_DEL));
        assert_eq!(lines[3].spans[0].style.fg, Some(theme::DIFF_ADD));
        assert_eq!(lines[4].spans[0].style.fg, Some(theme::MUTED));
    }

    #[test]
    fn detects_real_changes() {
        assert!(has_changes("--- a\n+++ b\n+x"));
        assert!(!has_changes("--- a\n+++ b\n context"));
    }
}
