//! Shared palette, adaptive terminal integration, and shimmer helpers.
//!
//! Transparent-native terminal integration (`Color::Reset` for background and
//! primary text) paired with COUI 17 / Claude Code semantic accents.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

pub const BG: Color = Color::Reset;
pub const SURFACE: Color = Color::Reset;
pub const MODAL_BG: Color = Color::Rgb(26, 26, 30);
pub const RAISED: Color = Color::Rgb(38, 40, 46);
pub const BORDER: Color = Color::DarkGray;
pub const TEXT: Color = Color::Reset;
pub const MUTED: Color = Color::Gray;
pub const DIM: Color = Color::DarkGray;
pub const ACCENT: Color = Color::Rgb(92, 157, 255);
pub const RUNNING: Color = Color::Rgb(52, 211, 153);
pub const PLAN: Color = Color::Rgb(245, 166, 35);
pub const FAILED: Color = Color::Rgb(255, 108, 97);
pub const DONE: Color = Color::Rgb(36, 178, 50);
pub const DIFF_ADD: Color = Color::Rgb(74, 222, 128);
pub const DIFF_ADD_BG: Color = Color::Rgb(18, 38, 25);
pub const DIFF_DEL: Color = Color::Rgb(248, 113, 113);
pub const DIFF_DEL_BG: Color = Color::Rgb(46, 20, 22);
pub const DIFF_HUNK: Color = Color::Rgb(92, 157, 255);

pub fn text() -> Style {
    Style::default().fg(TEXT)
}

pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

pub fn dim() -> Style {
    Style::default().fg(DIM)
}

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn bold(style: Style) -> Style {
    style.add_modifier(Modifier::BOLD)
}

pub fn italic(style: Style) -> Style {
    style.add_modifier(Modifier::ITALIC)
}

pub fn pill(fg: Color, bg: Color) -> Style {
    Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
}

/// Style for a swarm task status.
pub fn status_style(status: &str) -> Style {
    match status {
        "running" | "verifying" => Style::default().fg(RUNNING),
        "waiting" | "pending" => Style::default().fg(PLAN),
        "merged" => Style::default().fg(DONE),
        "failed" => Style::default().fg(FAILED),
        _ => Style::default().fg(MUTED),
    }
}

/// Deterministic cosine shimmer sweep across `text` driven by `tick` (~60ms/tick).
pub fn shimmer_spans(text: &str, tick: usize) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let padding = 6usize;
    let period = chars.len() + padding * 2;
    let pos = (tick / 2) % period;
    let band_half_width = 4.0_f32;

    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let i_pos = i as isize + padding as isize;
            let dist = (i_pos - pos as isize).abs() as f32;
            let intensity = if dist <= band_half_width {
                let x = std::f32::consts::PI * (dist / band_half_width);
                0.5 * (1.0 + x.cos())
            } else {
                0.0
            };
            let style = if intensity > 0.65 {
                Style::default()
                    .fg(Color::Rgb(210, 228, 255))
                    .add_modifier(Modifier::BOLD)
            } else if intensity > 0.25 {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED)
            };
            Span::styled(ch.to_string(), style)
        })
        .collect()
}
