//! Width-aware wrapping for styled lines.
//!
//! Terminal text is not ASCII: CJK and emoji occupy two cells and contain no
//! spaces, so wrapping has to measure display width and hard-break runs that
//! cannot fit on a line of their own.

use std::borrow::Cow;

use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Display width of a string in terminal cells.
pub fn width_of(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Push a line, dropping spaces left at its end by the wrap.
fn push_trimmed(out: &mut Vec<Line<'static>>, mut spans: Vec<Span<'static>>) {
    while let Some(last) = spans.last_mut() {
        let trimmed = last.content.trim_end_matches(' ');
        if trimmed.len() == last.content.len() {
            break;
        }
        if trimmed.is_empty() {
            spans.pop();
        } else {
            last.content = Cow::Owned(trimmed.to_string());
            break;
        }
    }
    out.push(Line::from(spans));
}

enum Token {
    Word(String),
    Space(String),
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_space = false;
    for ch in text.chars() {
        let is_space = ch == ' ';
        if !current.is_empty() && is_space != in_space {
            tokens.push(take(&mut current, in_space));
        }
        in_space = is_space;
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(take(&mut current, in_space));
    }
    tokens
}

fn take(buffer: &mut String, in_space: bool) -> Token {
    let text = std::mem::take(buffer);
    if in_space {
        Token::Space(text)
    } else {
        Token::Word(text)
    }
}

/// Split `text` so the head fits in `width` cells, never splitting a char.
fn split_at_width(text: &str, width: usize) -> (&str, &str) {
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width > width {
            return text.split_at(index);
        }
        used += ch_width;
    }
    (text, "")
}

/// Wrap one styled line to `width` cells, preserving span styles.
pub fn wrap_line(line: &Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![line.clone()];
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    // True only right after a wrap, where a leading space is an artefact.
    let mut continuation = false;

    for span in &line.spans {
        let style = span.style;
        for token in tokenize(&span.content) {
            match token {
                Token::Space(space) => {
                    if used == 0 && continuation {
                        continue;
                    }
                    let space_width = width_of(&space);
                    if used + space_width > width {
                        push_trimmed(&mut out, std::mem::take(&mut current));
                        used = 0;
                        continuation = true;
                        continue;
                    }
                    current.push(Span::styled(space, style));
                    used += space_width;
                    continuation = false;
                }
                Token::Word(word) => {
                    let mut rest = word.as_str();
                    loop {
                        let room = width.saturating_sub(used);
                        let word_width = width_of(rest);
                        if word_width <= room {
                            current.push(Span::styled(rest.to_string(), style));
                            used += word_width;
                            continuation = false;
                            break;
                        }
                        if used > 0 {
                            push_trimmed(&mut out, std::mem::take(&mut current));
                            used = 0;
                            continuation = true;
                            continue;
                        }
                        let (head, tail) = split_at_width(rest, width);
                        if head.is_empty() {
                            break;
                        }
                        current.push(Span::styled(head.to_string(), style));
                        push_trimmed(&mut out, std::mem::take(&mut current));
                        used = 0;
                        continuation = true;
                        rest = tail;
                        if rest.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
    }

    if !current.is_empty() || out.is_empty() {
        push_trimmed(&mut out, current);
    }
    out
}

/// Wrap every line of a block.
pub fn wrap_lines(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    lines
        .iter()
        .flat_map(|line| wrap_line(line, width))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn plain(text: &str) -> Line<'static> {
        Line::from(Span::styled(text.to_string(), Style::default()))
    }

    fn text_of(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn wraps_ascii_on_word_boundaries() {
        let wrapped = wrap_line(&plain("the quick brown fox jumps"), 10);
        let texts: Vec<String> = wrapped.iter().map(text_of).collect();
        assert_eq!(texts, vec!["the quick", "brown fox", "jumps"]);
    }

    #[test]
    fn hard_breaks_double_width_runs() {
        // Six CJK characters = twelve cells, so eight cells fit four of them.
        let wrapped = wrap_line(&plain("一二三四五六"), 8);
        let texts: Vec<String> = wrapped.iter().map(text_of).collect();
        assert_eq!(texts, vec!["一二三四", "五六"]);
        assert!(wrapped.iter().all(|line| width_of(&text_of(line)) <= 8));
    }

    #[test]
    fn keeps_styles_across_wraps() {
        let line = Line::from(vec![
            Span::styled(
                "aaaa ".to_string(),
                Style::default().fg(crate::theme::ACCENT),
            ),
            Span::styled("bbbb".to_string(), Style::default()),
        ]);
        let wrapped = wrap_line(&line, 4);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0].spans[0].style.fg, Some(crate::theme::ACCENT));
        assert_eq!(text_of(&wrapped[1]), "bbbb");
    }

    #[test]
    fn keeps_intentional_indentation_but_not_wrap_artefacts() {
        let wrapped = wrap_line(&plain("    indented start that runs past the edge"), 12);
        assert!(text_of(&wrapped[0]).starts_with("    indented"));
        assert!(
            !text_of(&wrapped[1]).starts_with(' '),
            "continuation lines do not start with a space"
        );
    }

    #[test]
    fn empty_line_survives() {
        assert_eq!(wrap_line(&plain(""), 10).len(), 1);
    }
}
