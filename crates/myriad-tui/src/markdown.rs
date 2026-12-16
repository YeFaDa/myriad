//! Minimal markdown rendering for assistant output.
//!
//! Deliberately small: headings, lists, quotes, fenced code and inline
//! emphasis are what an agent transcript actually contains. Anything else
//! falls through as plain text rather than being dropped.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

/// Render markdown `text` into styled lines (unwrapped).
pub fn render(text: &str) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = text.lines().collect();
    let mut lines = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut idx = 0usize;

    while idx < raw_lines.len() {
        let raw = raw_lines[idx];
        let trimmed = raw.trim_start();

        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_code {
                lines.push(Line::from(Span::styled(
                    "  \u{2570}\u{2500}\u{2500}\u{2500}".to_string(),
                    theme::dim(),
                )));
                in_code = false;
                code_lang.clear();
            } else {
                in_code = true;
                code_lang = rest.trim().to_string();
                lines.push(Line::from(vec![
                    Span::styled("  \u{256d}\u{2500} ".to_string(), theme::dim()),
                    Span::styled(
                        if code_lang.is_empty() {
                            "code".to_string()
                        } else {
                            code_lang.clone()
                        },
                        theme::bold(theme::muted()),
                    ),
                ]));
            }
            idx += 1;
            continue;
        }

        if in_code {
            lines.push(Line::from(vec![
                Span::styled("  \u{2502} ".to_string(), theme::dim()),
                Span::styled(raw.to_string(), theme::text()),
            ]));
            idx += 1;
            continue;
        }

        if trimmed.is_empty() {
            lines.push(Line::from(""));
            idx += 1;
            continue;
        }

        if raw.contains('|')
            && idx + 1 < raw_lines.len()
            && let Some(aligns) = parse_table_separator(raw_lines[idx + 1])
        {
            let headers = split_table_cells(raw);
            let mut body_rows = Vec::new();
            idx += 2;
            while idx < raw_lines.len() {
                let row = raw_lines[idx];
                let rtrim = row.trim_start();
                if rtrim.is_empty() || !row.contains('|') || rtrim.starts_with("```") {
                    break;
                }
                body_rows.push(split_table_cells(row));
                idx += 1;
            }
            render_table(&headers, &aligns, &body_rows, &mut lines);
            continue;
        }

        if trimmed.starts_with("---") || trimmed.starts_with("***") {
            lines.push(Line::from(Span::styled(
                "\u{2500}".repeat(24),
                theme::dim(),
            )));
            idx += 1;
            continue;
        }

        if let Some(level) = heading_level(trimmed) {
            let body = trimmed[level..].trim();
            let base = match level {
                2 => theme::bold(theme::accent()),
                3 => theme::bold(theme::text()),
                _ => theme::bold(theme::muted()),
            };
            lines.push(Line::from(inline(body, base)));
            idx += 1;
            continue;
        }

        if let Some(body) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            if let Some(task_body) = body.strip_prefix("[x] ").or_else(|| body.strip_prefix("[X] "))
            {
                let mut spans = vec![Span::styled("  \u{2611} ".to_string(), theme::accent())];
                spans.extend(inline(task_body, theme::text()));
                lines.push(Line::from(spans));
            } else if let Some(task_body) = body.strip_prefix("[ ] ") {
                let mut spans = vec![Span::styled("  \u{2610} ".to_string(), theme::dim())];
                spans.extend(inline(task_body, theme::text()));
                lines.push(Line::from(spans));
            } else {
                let mut spans = vec![Span::styled("  \u{2022} ".to_string(), theme::accent())];
                spans.extend(inline(body, theme::text()));
                lines.push(Line::from(spans));
            }
            idx += 1;
            continue;
        }

        if let Some(body) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span::styled("  \u{2502} ".to_string(), theme::dim())];
            spans.extend(inline(body, theme::italic(theme::muted())));
            lines.push(Line::from(spans));
            idx += 1;
            continue;
        }

        if let Some((marker, body)) = ordered_marker(trimmed) {
            let mut spans = vec![Span::styled(format!("  {marker} "), theme::accent())];
            spans.extend(inline(body, theme::text()));
            lines.push(Line::from(spans));
            idx += 1;
            continue;
        }

        lines.push(Line::from(inline(raw, theme::text())));
        idx += 1;
    }

    if in_code {
        lines.push(Line::from(Span::styled(
            "  \u{2570}\u{2500}\u{2500}\u{2500}".to_string(),
            theme::dim(),
        )));
    }
    lines
}

fn split_table_cells(row: &str) -> Vec<String> {
    let mut s = row.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if s.ends_with('|') && !s.ends_with("\\|") {
        s = &s[..s.len() - 1];
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    let mut in_code = false;
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
            continue;
        }
        if ch == '`' {
            in_code = !in_code;
            cur.push(ch);
            continue;
        }
        if ch == '|' && !in_code {
            cells.push(cur.trim().to_string());
            cur.clear();
            continue;
        }
        cur.push(ch);
    }
    cells.push(cur.trim().to_string());
    cells
}

fn parse_table_separator(row: &str) -> Option<Vec<Align>> {
    if !row.contains('|') {
        return None;
    }
    let cells = split_table_cells(row);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        let t = cell.trim();
        let left = t.starts_with(':');
        let right = t.ends_with(':');
        let core = t.trim_start_matches(':').trim_end_matches(':');
        if core.len() < 3 || !core.chars().all(|c| c == '-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        });
    }
    Some(aligns)
}

fn display_width_of_inline(text: &str, base: Style) -> usize {
    inline(text, base)
        .iter()
        .map(|s| s.content.as_ref().width())
        .sum()
}

fn render_table(
    headers: &[String],
    aligns: &[Align],
    rows: &[Vec<String>],
    out: &mut Vec<Line<'static>>,
) {
    let cols = headers.len().max(aligns.len()).max(1);
    let mut widths = vec![1usize; cols];
    for c in 0..cols {
        if let Some(h) = headers.get(c) {
            widths[c] = widths[c].max(display_width_of_inline(h, theme::bold(theme::accent())));
        }
        for row in rows {
            if let Some(cell) = row.get(c) {
                widths[c] = widths[c].max(display_width_of_inline(cell, theme::text()));
            }
        }
    }

    let border_line = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let mut s = String::from("  ");
        s.push_str(left);
        for (c, &w) in widths.iter().enumerate() {
            s.push_str(&"\u{2500}".repeat(w + 2));
            if c + 1 < cols {
                s.push_str(mid);
            }
        }
        s.push_str(right);
        Line::from(Span::styled(s, theme::dim()))
    };

    let render_row = |cells: &[String], base: Style| -> Line<'static> {
        let mut spans = vec![Span::styled("  \u{2502} ".to_string(), theme::dim())];
        for (c, &w) in widths.iter().enumerate() {
            let raw = cells.get(c).map(String::as_str).unwrap_or("");
            let cell_w = display_width_of_inline(raw, base);
            let pad = w.saturating_sub(cell_w);
            let align = aligns.get(c).copied().unwrap_or(Align::Left);
            let (left_pad, right_pad) = match align {
                Align::Left => (0, pad),
                Align::Right => (pad, 0),
                Align::Center => (pad / 2, pad - pad / 2),
            };
            if left_pad > 0 {
                spans.push(Span::raw(" ".repeat(left_pad)));
            }
            spans.extend(inline(raw, base));
            if right_pad > 0 {
                spans.push(Span::raw(" ".repeat(right_pad)));
            }
            spans.push(Span::styled(
                if c + 1 < cols {
                    " \u{2502} ".to_string()
                } else {
                    " \u{2502}".to_string()
                },
                theme::dim(),
            ));
        }
        Line::from(spans)
    };

    out.push(border_line("\u{250c}", "\u{252c}", "\u{2510}"));
    out.push(render_row(headers, theme::bold(theme::accent())));
    out.push(border_line("\u{251c}", "\u{253c}", "\u{2524}"));
    for row in rows {
        out.push(render_row(row, theme::text()));
    }
    out.push(border_line("\u{2514}", "\u{2534}", "\u{2518}"));
}

fn heading_level(line: &str) -> Option<usize> {
    let hashes = line.chars().take_while(|ch| *ch == '#').count();
    (hashes > 0 && hashes <= 6 && line[hashes..].starts_with(' ')).then_some(hashes + 1)
}

fn ordered_marker(line: &str) -> Option<(String, &str)> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &line[digits..];
    let rest = rest.strip_prefix(". ")?;
    Some((format!("{}.", &line[..digits]), rest))
}

/// Parse inline emphasis into spans. Unterminated markers stay literal.
pub fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;

    while index < chars.len() {
        let ch = chars[index];
        if ch == '`' {
            if let Some(end) = find(&chars, index + 1, '`') {
                flush(&mut plain, base, &mut spans);
                spans.push(Span::styled(
                    chars[index + 1..end].iter().collect::<String>(),
                    theme::accent(),
                ));
                index = end + 1;
                continue;
            }
        } else if ch == '~' && chars.get(index + 1) == Some(&'~') {
            if let Some(end) = (index + 2..chars.len().saturating_sub(1))
                .find(|&i| chars[i] == '~' && chars[i + 1] == '~')
            {
                flush(&mut plain, base, &mut spans);
                let inner: String = chars[index + 2..end].iter().collect();
                spans.extend(inline(&inner, base.add_modifier(Modifier::CROSSED_OUT)));
                index = end + 2;
                continue;
            }
        } else if ch == '[' {
            if let Some(close_bracket) = find(&chars, index + 1, ']')
                && chars.get(close_bracket + 1) == Some(&'(')
                && let Some(close_paren) = find(&chars, close_bracket + 2, ')')
            {
                flush(&mut plain, base, &mut spans);
                let label: String = chars[index + 1..close_bracket].iter().collect();
                spans.extend(inline(&label, theme::accent().add_modifier(Modifier::UNDERLINED)));
                index = close_paren + 1;
                continue;
            }
        } else if ch == '*' && chars.get(index + 1) == Some(&'*') {
            if let Some(end) = find(&chars, index + 2, '*') {
                flush(&mut plain, base, &mut spans);
                let inner: String = chars[index + 2..end].iter().collect();
                spans.extend(inline(&inner, theme::bold(base)));
                index = end + 2;
                continue;
            }
        } else if ch == '*' {
            if let Some(end) = find(&chars, index + 1, '*') {
                flush(&mut plain, base, &mut spans);
                let inner: String = chars[index + 1..end].iter().collect();
                spans.extend(inline(&inner, theme::italic(base)));
                index = end + 1;
                continue;
            }
        }
        plain.push(ch);
        index += 1;
    }
    flush(&mut plain, base, &mut spans);
    spans
}

fn find(chars: &[char], from: usize, needle: char) -> Option<usize> {
    (from..chars.len()).find(|index| chars[*index] == needle)
}

fn flush(plain: &mut String, style: Style, spans: &mut Vec<Span<'static>>) {
    if !plain.is_empty() {
        spans.push(Span::styled(std::mem::take(plain), style));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_headings_lists_and_code() {
        let rendered = render("# Title\n\n- one\n- two\n\n```rust\nfn main() {}\n```");
        let text = text_of(&rendered);
        assert!(text.contains("Title"));
        assert!(text.contains("\u{2022} one"));
        assert!(text.contains("rust"));
        assert!(text.contains("fn main() {}"));
    }

    #[test]
    fn inline_emphasis_and_unterminated_markers() {
        let spans = inline("a `code` **bold** *soft* and **unclosed", theme::text());
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "a code bold soft and **unclosed");
        assert_eq!(spans.len(), 7);
    }

    #[test]
    fn ordered_lists_and_quotes_keep_their_marker() {
        let rendered = render("1. first\n2. second\n> quoted");
        let text = text_of(&rendered);
        assert!(text.contains("1. first"));
        assert!(text.contains("2. second"));
        assert!(text.contains("quoted"));
    }

    #[test]
    fn renders_gfm_tables_with_cjk_code_and_alignments() {
        let md = "| 名称 | 状态 | 备注 |\n| :--- | :---: | ---: |\n| `a | b` | **OK** | 42 |\n| 测试 | ~~old~~ | [doc](https://example.com) |";
        let rendered = render(md);
        let text = text_of(&rendered);
        assert!(text.contains("\u{250c}"), "{text}");
        assert!(text.contains("\u{2514}"), "{text}");
        assert!(text.contains("a | b"), "{text}");
        assert!(text.contains("OK"), "{text}");
        assert!(text.contains("doc"), "{text}");
        // All box rows share identical display width.
        let widths: Vec<usize> = rendered
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref().width()).sum())
            .collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]), "{widths:?}\n{text}");
    }

    #[test]
    fn renders_task_lists() {
        let rendered = render("- [x] done\n- [ ] todo");
        let text = text_of(&rendered);
        assert!(text.contains("\u{2611} done"));
        assert!(text.contains("\u{2610} todo"));
    }
}
