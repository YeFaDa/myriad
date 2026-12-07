//! Syntax-highlighted unified diff rendering.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Turn a unified diff into styled lines (green additions, red removals,
/// cyan hunks, dim headers).
pub fn highlight_diff(diff: &str) -> Vec<Line<'static>> {
    diff.lines()
        .map(|line| {
            let style = if line.starts_with("+++") || line.starts_with("---") {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if line.starts_with('+') {
                Style::default().fg(Color::Green)
            } else if line.starts_with('-') {
                Style::default().fg(Color::Red)
            } else if line.starts_with("@@") {
                Style::default().fg(Color::Cyan)
            } else if line.starts_with("diff ") || line.starts_with("index ") {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default()
            };
            Line::from(Span::styled(line.to_string(), style))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_additions_removals_and_hunks() {
        let lines = highlight_diff(
            "diff --git a/a.rs b/a.rs\n@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = 2;\n context",
        );
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::DarkGray));
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Cyan));
        assert_eq!(lines[2].spans[0].style.fg, Some(Color::Red));
        assert_eq!(lines[3].spans[0].style.fg, Some(Color::Green));
        assert_eq!(lines[4].spans[0].style.fg, None);
    }
}
