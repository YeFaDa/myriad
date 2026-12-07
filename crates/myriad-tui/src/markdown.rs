//! Minimal markdown rendering for assistant output.
//!
//! Deliberately small: headings, lists, quotes, fenced code and inline
//! emphasis are what an agent transcript actually contains. Anything else
//! falls through as plain text rather than being dropped.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

/// Render markdown `text` into styled lines (unwrapped).
pub fn render(text: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();

    for raw in text.lines() {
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
            continue;
        }

        if in_code {
            lines.push(Line::from(vec![
                Span::styled("  \u{2502} ".to_string(), theme::dim()),
                Span::styled(raw.to_string(), theme::text()),
            ]));
            continue;
        }

        if trimmed.is_empty() {
            lines.push(Line::from(""));
            continue;
        }

        if trimmed.starts_with("---") || trimmed.starts_with("***") {
            lines.push(Line::from(Span::styled(
                "\u{2500}".repeat(24),
                theme::dim(),
            )));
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
            continue;
        }

        if let Some(body) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let mut spans = vec![Span::styled("  \u{2022} ".to_string(), theme::accent())];
            spans.extend(inline(body, theme::text()));
            lines.push(Line::from(spans));
            continue;
        }

        if let Some(body) = trimmed.strip_prefix("> ") {
            let mut spans = vec![Span::styled("  \u{2502} ".to_string(), theme::dim())];
            spans.extend(inline(body, theme::italic(theme::muted())));
            lines.push(Line::from(spans));
            continue;
        }

        if let Some((marker, body)) = ordered_marker(trimmed) {
            let mut spans = vec![Span::styled(format!("  {marker} "), theme::accent())];
            spans.extend(inline(body, theme::text()));
            lines.push(Line::from(spans));
            continue;
        }

        lines.push(Line::from(inline(raw, theme::text())));
    }

    if in_code {
        lines.push(Line::from(Span::styled(
            "  \u{2570}\u{2500}\u{2500}\u{2500}".to_string(),
            theme::dim(),
        )));
    }
    lines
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
}
