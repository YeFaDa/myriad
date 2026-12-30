//! Rendering of [`App`]: Claude Code / Kimi-Code calm terminal aesthetic
//! with transparent native background, hairline composer, shimmer activity line,
//! interactive modals, and a collapsible swarm rail.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph};

use crate::app::{
    App, DEFAULT_EFFORT, Focus, HitAction, Item, LOGIN_PROVIDERS, Modal, NoticeLevel, PickerTarget,
    ScrollZone, ToolState, WorkerView,
};
use crate::diff::highlight_diff;
use crate::theme;
use crate::wrap::{width_of, wrap_lines};

/// Width of the swarm rail when it is open.
const RAIL_WIDTH: u16 = 38;
/// Diff lines shown for a tool call unless verbose mode is on.
const COMPACT_DIFF_LINES: usize = 8;
/// Result preview lines shown unless verbose mode is on.
const COMPACT_PREVIEW_LINES: usize = 2;
const SPINNER: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

/// Clickable terminal regions and scrollable zones recorded during each render pass.
#[derive(Debug, Default)]
pub struct HitMap {
    entries: Vec<(Rect, HitAction)>,
    last_view: Option<(u16, usize)>,
    pub(crate) transcript_scroll: usize,
    scroll_zones: Vec<(Rect, ScrollZone)>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.scroll_zones.clear();
    }

    pub fn push(&mut self, rect: Rect, action: HitAction) {
        if rect.width > 0 && rect.height > 0 {
            self.entries.push((rect, action));
        }
    }

    pub fn push_scroll_zone(&mut self, rect: Rect, zone: ScrollZone) {
        if rect.width > 0 && rect.height > 0 {
            self.scroll_zones.push((rect, zone));
        }
    }

    pub fn hit(&self, col: u16, row: u16) -> Option<HitAction> {
        self.entries.iter().rev().find_map(|(r, action)| {
            (col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height)
                .then(|| action.clone())
        })
    }

    pub fn scroll_zone(&self, col: u16, row: u16) -> Option<ScrollZone> {
        self.scroll_zones.iter().rev().find_map(|(r, zone)| {
            (col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height)
                .then_some(*zone)
        })
    }
}

/// Draw the whole TUI.
pub fn draw(frame: &mut Frame, app: &App) {
    let mut hits = HitMap::default();
    draw_with_hits(frame, app, &mut hits);
}

/// Draw the whole TUI and populate `hits` with clickable terminal regions.
pub fn draw_with_hits(frame: &mut Frame, app: &App, hits: &mut HitMap) {
    hits.clear();
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(theme::BG)), area);

    let activity_height = if app.busy { 1 } else { 0 };
    let prompt_w = width_of("\u{276f} ");
    let composer_text_w = (area.width as usize).saturating_sub(2 + prompt_w).max(1);
    let (composer_lines, _, _) =
        layout_composer(&app.input.text, app.input.cursor, composer_text_w);
    let composer_height = (composer_lines.len().clamp(1, 6) as u16) + 2;
    let rows = Layout::vertical([
        Constraint::Min(4),
        Constraint::Length(activity_height),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .split(area);

    let show_rail = app.rail.visible && rows[0].width > RAIL_WIDTH + 24;
    if show_rail {
        let columns = Layout::horizontal([Constraint::Min(24), Constraint::Length(RAIL_WIDTH)])
            .split(rows[0]);
        draw_transcript(frame, app, columns[0], hits);
        draw_rail(frame, app, columns[1], hits);
    } else {
        draw_transcript(frame, app, rows[0], hits);
    }

    if app.busy {
        draw_activity(frame, app, rows[1]);
    }

    draw_composer(frame, app, rows[2], hits);
    draw_footer(frame, app, rows[3], hits);

    if app.palette.is_some() {
        draw_palette(frame, app, rows[2], hits);
    } else if app.file_picker.is_some() {
        draw_file_picker(frame, app, rows[2], hits);
    }

    if let Some(modal) = &app.modal {
        match modal {
            Modal::RoutePicker { selected } => draw_route_picker(frame, area, *selected, hits),
            Modal::ModelPicker {
                query,
                selected,
                target,
                effort_index,
            } => {
                draw_model_picker(
                    frame,
                    app,
                    area,
                    query,
                    *selected,
                    *target,
                    *effort_index,
                    hits,
                );
            }
            Modal::Login {
                provider_index,
                key,
            } => {
                draw_login_modal(frame, area, *provider_index, key, hits);
            }
            Modal::SessionPicker { query, selected } => {
                draw_session_picker(frame, app, area, query, *selected, hits);
            }
            Modal::TurnPicker {
                mode,
                query,
                selected,
            } => {
                draw_turn_picker(frame, app, area, *mode, query, *selected, hits);
            }
            Modal::MessageActions {
                turn_index,
                selected,
            } => {
                draw_message_actions(frame, app, area, *turn_index, *selected, hits);
            }
        }
    }

    if app.help {
        draw_help(frame, area, hits);
    }
}

fn spinner(app: &App) -> &'static str {
    SPINNER[(app.tick / 2) % SPINNER.len()]
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn draw_activity(frame: &mut Frame, app: &App, area: Rect) {
    if app.cancel_pending() {
        frame.render_widget(
            Paragraph::new("  Press Esc again to interrupt").style(theme::accent()),
            area,
        );
        return;
    }
    let draft = app.input.text.trim_start();
    if !draft.is_empty()
        && (!draft.starts_with('/') || draft.starts_with("/route "))
        && app.viewing_subagent.is_none()
        && app.rail.steer_target().is_none()
        && app.file_picker.is_none()
    {
        frame.render_widget(
            Paragraph::new("  Enter interrupts & sends").style(Style::default().fg(theme::PLAN)),
            area,
        );
        return;
    }
    let elapsed = (app.busy_ticks as f64 * 0.06).max(0.1);
    let mut spans = vec![Span::styled(
        format!("  {} ", spinner(app)),
        theme::accent(),
    )];
    spans.extend(theme::shimmer_spans("Working\u{2026}", app.tick));
    let mut meta = format!("  ({elapsed:.1}s");
    if app.tokens_used > 0 {
        meta.push_str(&format!(
            " \u{00b7} \u{2191} {} tok",
            format_tokens(app.tokens_used)
        ));
    }
    meta.push_str(" \u{00b7} esc esc to interrupt)");
    spans.push(Span::styled(meta, theme::dim()));

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::BG)),
        area,
    );
}

fn draw_transcript(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    let mut inner = area;
    if let Some((id, _)) = &app.viewing_subagent {
        let banner = format!("viewing subagent {id} \u{2014} /back to return");
        let lines = wrap_lines(
            &[Line::from(Span::styled(banner, theme::accent()))],
            area.width as usize,
        );
        let height = (lines.len() as u16).min(inner.height.saturating_sub(1));
        frame.render_widget(Paragraph::new(lines), Rect { height, ..area });
        inner.y += height;
        inner.height -= height;
    }
    let width = (inner.width as usize).max(1);
    let (lines, targets) = if app.items.is_empty() && app.viewing_subagent.is_none() {
        let mut lines = Vec::new();
        let mut targets = Vec::new();
        for (line, action) in welcome_lines(app, width) {
            let start = lines.len();
            lines.extend(wrap_lines(&[line], width));
            if let Some(action) = action {
                targets.push((start, lines.len(), action));
            }
        }
        (lines, targets)
    } else {
        let mut all_lines = Vec::new();
        let mut ranges = Vec::new();
        let mut user_idx = 0usize;
        for (item_idx, item) in app.items.iter().enumerate() {
            let item_lines = wrap_lines(&single_item_lines(app, item, true), width);
            let start = all_lines.len();
            if !app.verbose
                && let Item::Tool { preview, diff, .. } = item
                && (!preview.is_empty() || diff.is_some())
            {
                ranges.push((start, start + 1, HitAction::ToggleTool(item_idx)));
            }
            if !app.verbose && matches!(item, Item::Watchdog { .. }) {
                ranges.push((
                    start,
                    start + item_lines.len(),
                    HitAction::ToggleWatchdog(item_idx),
                ));
            }
            if !app.verbose && matches!(item, Item::Route { .. }) {
                ranges.push((
                    start,
                    start + item_lines.len(),
                    HitAction::ToggleRoute(item_idx),
                ));
            }
            all_lines.extend(item_lines);
            let end = all_lines.len();
            if app.viewing_subagent.is_none() && matches!(item, Item::User { .. }) {
                ranges.push((start, end, HitAction::OpenMessageActions(user_idx)));
                user_idx += 1;
            }
            if item_idx + 1 < app.items.len()
                && !(matches!(item, Item::Tool { .. })
                    && matches!(app.items[item_idx + 1], Item::Tool { .. }))
            {
                all_lines.push(Line::from(""));
            }
        }
        (all_lines, ranges)
    };
    let height = inner.height as usize;
    let max_scroll = lines.len().saturating_sub(height);
    // The scroll wheel measures distance from the bottom. Keep the top line
    // fixed when output grows, unless the user has returned to the live tail.
    let previous = hits.last_view.replace((inner.width, max_scroll));
    let offset = match previous {
        Some((w, prev)) if w == inner.width && app.scroll > 0 => {
            prev.saturating_sub(app.scroll).min(max_scroll)
        }
        _ => max_scroll.saturating_sub(app.scroll),
    };
    hits.transcript_scroll = max_scroll - offset;

    for (start, end, action) in targets {
        let vis_start = start.max(offset);
        let vis_end = end.min(offset + height);
        if vis_start < vis_end {
            hits.push(
                Rect {
                    x: inner.x,
                    y: inner.y + (vis_start - offset) as u16,
                    width: inner.width,
                    height: (vis_end - vis_start) as u16,
                },
                action,
            );
        }
    }

    frame.render_widget(
        Paragraph::new(Text::from(
            lines
                .into_iter()
                .skip(offset)
                .take(height)
                .collect::<Vec<_>>(),
        ))
        .style(Style::default().bg(theme::BG)),
        inner,
    );
}

/// Build the unwrapped transcript lines for the current state.
pub fn transcript_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if app.items.is_empty() && app.viewing_subagent.is_none() {
        lines.extend(welcome_lines(app, width).into_iter().map(|(line, _)| line));
        return lines;
    }

    if let Some((id, _)) = &app.viewing_subagent {
        lines.push(Line::from(Span::styled(
            format!("viewing subagent {id} \u{2014} /back to return"),
            theme::accent(),
        )));
        lines.push(Line::from(""));
    }

    for (index, item) in app.items.iter().enumerate() {
        if index > 0
            && !(matches!(item, Item::Tool { .. })
                && matches!(app.items[index - 1], Item::Tool { .. }))
        {
            lines.push(Line::from(""));
        }
        lines.extend(single_item_lines(app, item, true));
    }
    lines
}

fn single_item_lines(app: &App, item: &Item, top_level: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match item {
        Item::Watchdog { report, expanded } => {
            let open = app.verbose || *expanded;
            lines.push(Line::from(vec![
                Span::styled(if open { "▾ " } else { "▸ " }, theme::dim()),
                Span::styled(report.message.clone(), theme::accent()),
            ]));
            if open {
                for detail in &report.details {
                    lines.push(Line::styled(format!("  {detail}"), theme::muted()));
                }
            }
        }
        Item::Route { route, expanded } => {
            let open = app.verbose || *expanded;
            lines.push(Line::from(vec![
                Span::styled(if open { "▾ " } else { "▸ " }, theme::dim()),
                Span::styled(
                    format!("{} · {} · {}", route.source, route.label, route.phase),
                    theme::muted(),
                ),
                Span::styled("  Why?", theme::accent()),
            ]));
            if open {
                lines.push(Line::styled(
                    format!("  {} · {}", route.model, route.reason),
                    theme::muted(),
                ));
            }
        }
        Item::User { text } => {
            for (index, raw) in text.lines().enumerate() {
                let mut spans = vec![Span::styled(
                    if index == 0 { "\u{276f} " } else { "  " }.to_string(),
                    theme::bold(theme::accent()),
                )];
                spans.extend(crate::markdown::inline(raw, theme::bold(theme::text())));
                lines.push(Line::from(spans));
            }
        }
        Item::Assistant { text, footer } => {
            lines.extend(crate::markdown::render(text));
            if let Some(footer) = footer {
                lines.push(Line::from(Span::styled(footer.clone(), theme::dim())));
            }
        }
        Item::Subagent {
            id,
            role,
            model,
            items,
        } => {
            let label = match model {
                Some(model) => format!("Subagent {role} \u{00b7} {model} \u{00b7} {id}"),
                None => format!("Subagent {role} \u{00b7} {id}"),
            };
            lines.push(Line::from(Span::styled(label, theme::accent())));
            for child in items {
                for line in single_item_lines(app, child, false) {
                    let mut spans = vec![Span::raw("  ".to_string())];
                    spans.extend(line.spans);
                    lines.push(Line::from(spans));
                }
            }
        }
        Item::Thinking {
            text,
            title,
            started_ms,
            completed_ms,
        } => {
            let streaming = completed_ms.is_none() && *started_ms > 0;
            let duration_ms = match (started_ms, completed_ms) {
                (s, Some(e)) if *s > 0 && e >= s => Some(e - s),
                _ => None,
            };
            lines.extend(thinking_lines(text, title, streaming, duration_ms));
        }
        Item::Tool {
            name,
            summary,
            state,
            expanded,
            preview,
            diff,
            ..
        } => {
            let verbose = app.verbose || *expanded;
            let mut header = tool_header(app, name, summary, *state);
            if top_level && !app.verbose && (!preview.is_empty() || diff.is_some()) {
                header.spans.push(Span::styled(
                    if *expanded { "  ▾" } else { "  ▸" },
                    theme::dim(),
                ));
            }
            lines.push(header);
            if !preview.is_empty() && (verbose || *state == ToolState::Err) {
                let limit = if verbose {
                    usize::MAX
                } else {
                    COMPACT_PREVIEW_LINES
                };
                for (idx, raw) in preview.lines().take(limit).enumerate() {
                    lines.push(Line::from(vec![
                        Span::styled(
                            if idx == 0 { "  \u{23bf}  " } else { "     " }.to_string(),
                            theme::dim(),
                        ),
                        Span::styled(raw.to_string(), theme::muted()),
                    ]));
                }
            }
            if let Some(diff) = diff {
                lines.extend(diff_lines(diff, verbose));
            }
        }
        Item::Notice { level, text } => {
            let (marker, style) = match level {
                NoticeLevel::Info => ("\u{00b7} ", theme::muted()),
                NoticeLevel::Warn => ("! ", Style::default().fg(theme::PLAN)),
                NoticeLevel::Error => ("\u{2717} ", Style::default().fg(theme::FAILED)),
            };
            for (index, raw) in text.lines().enumerate() {
                lines.push(Line::from(vec![
                    Span::styled(
                        if index == 0 {
                            marker.to_string()
                        } else {
                            "  ".to_string()
                        },
                        style,
                    ),
                    Span::styled(raw.to_string(), style),
                ]));
            }
        }
    }
    lines
}

fn truncate_str(s: &str, max_w: usize) -> String {
    if width_of(s) <= max_w {
        return s.to_string();
    }
    if max_w <= 1 {
        return "\u{2026}".to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > max_w {
            out.push('\u{2026}');
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

fn welcome_lines(app: &App, available_width: usize) -> Vec<(Line<'static>, Option<HitAction>)> {
    let header = Line::from(vec![
        Span::styled("◆ Myriad  ", theme::bold(theme::accent())),
        Span::styled(
            truncate_str(&app.workspace, available_width.saturating_sub(10)),
            theme::muted(),
        ),
    ]);
    let mut lines = vec![
        (Line::from(""), None),
        (header, None),
        (Line::from(""), None),
    ];
    let shortcut = |key: &str, hint: &'static str, action| {
        let line = Line::from(vec![
            Span::styled(format!("{key:<14}"), theme::accent()),
            Span::styled(hint, theme::muted()),
        ]);
        (line, Some(action))
    };
    if app.model.is_empty() || app.model == "unconfigured" {
        lines.push(shortcut(
            "/login",
            "Connect a provider",
            HitAction::OpenLogin,
        ));
        return lines;
    }
    lines.push((
        Line::styled("What should we work on?", theme::bold(theme::text())),
        None,
    ));
    lines.push((Line::from(""), None));
    lines.push(shortcut("@file", "Include a file", HitAction::IncludeFile));
    lines.push(shortcut(
        "/plan <goal>",
        "Investigate without editing",
        HitAction::StartPlan,
    ));
    lines.push(shortcut(
        "Ctrl+R",
        "Resume a conversation",
        HitAction::OpenSessionPicker,
    ));
    lines
}

fn fmt_thought_duration(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m{}s", s / 60, s % 60)
    }
}

/// Keep the provider's reasoning summary visible after completion and replay.
fn thinking_lines(
    text: &str,
    title: &Option<String>,
    streaming: bool,
    duration_ms: Option<u64>,
) -> Vec<Line<'static>> {
    let header = if streaming {
        match &title {
            Some(t) => format!("\u{2234} Thinking: {t}"),
            None => "\u{2234} Thinking".to_string(),
        }
    } else {
        let mut h = match &title {
            Some(t) if text.trim().is_empty() => format!("\u{2234} Thought ({t})"),
            Some(t) => format!("\u{2234} Thought: {t}"),
            None => "\u{2234} Thought".to_string(),
        };
        if let Some(ms) = duration_ms {
            h.push_str(&format!(" \u{00b7} {}", fmt_thought_duration(ms)));
        }
        h
    };
    let header_line = Line::from(Span::styled(
        header,
        if streaming {
            theme::accent()
        } else {
            theme::dim()
        },
    ));
    let mut lines = vec![header_line];
    for raw in text.lines() {
        lines.push(Line::from(vec![
            Span::styled("\u{2502} ".to_string(), theme::dim()),
            Span::styled(raw.to_string(), theme::italic(theme::dim())),
        ]));
    }
    lines
}

fn tool_header(app: &App, name: &str, summary: &str, state: ToolState) -> Line<'static> {
    let (dot, dot_style, summary_style) = match state {
        ToolState::Stopped => ("■ stopped".into(), theme::muted(), theme::muted()),
        ToolState::Running => (
            spinner(app).to_string(),
            Style::default().fg(theme::RUNNING),
            theme::text(),
        ),
        ToolState::Ok => (
            "\u{25cf}".to_string(),
            Style::default().fg(theme::DONE),
            theme::text(),
        ),
        ToolState::Err => (
            "\u{25cf}".to_string(),
            Style::default().fg(theme::FAILED),
            Style::default().fg(theme::FAILED),
        ),
    };
    if !name.is_empty() && summary.starts_with(name) {
        let rest = &summary[name.len()..];
        return Line::from(vec![
            Span::styled(format!("{dot} "), dot_style),
            Span::styled(name.to_string(), theme::bold(summary_style)),
            Span::styled(rest.to_string(), theme::muted()),
        ]);
    }
    Line::from(vec![
        Span::styled(format!("{dot} "), dot_style),
        Span::styled(summary.to_string(), summary_style),
    ])
}

fn diff_lines(diff: &str, verbose: bool) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = highlight_diff(diff).into_iter().map(indent).collect();
    if !verbose && lines.len() > COMPACT_DIFF_LINES {
        let hidden = lines.len() - COMPACT_DIFF_LINES;
        lines.truncate(COMPACT_DIFF_LINES);
        lines.push(Line::from(Span::styled(
            format!("  \u{2026} {hidden} more diff lines \u{00b7} ctrl+o"),
            theme::dim(),
        )));
    }
    lines
}

fn indent(line: Line<'static>) -> Line<'static> {
    let mut spans = vec![Span::styled("  ".to_string(), theme::dim())];
    spans.extend(line.spans);
    Line::from(spans)
}

fn draw_rail(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(theme::BORDER))
        .style(Style::default().bg(theme::SURFACE))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.rail.inspector {
        draw_inspector(frame, app, inner, hits);
        return;
    }

    let rows =
        Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).split(inner);
    draw_workers(frame, app, rows[0], hits);
    draw_board(frame, app, rows[1], hits);
}

fn draw_workers(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    let running = app
        .rail
        .workers
        .iter()
        .filter(|worker| worker.status == crate::app::WorkerStatus::Running)
        .count();
    let header_note = if app.rail.workers.is_empty() {
        "  0 tasks".to_string()
    } else {
        format!(
            "  {} tasks \u{00b7} {running} run \u{00b7} click",
            app.rail.workers.len()
        )
    };
    let header = Line::from(vec![
        Span::styled("SWARM", theme::bold(theme::muted())),
        Span::styled(header_note, theme::dim()),
    ]);

    let max_rows = area.height.saturating_sub(1) as usize;
    let rows: Vec<ListItem> = app
        .rail
        .workers
        .iter()
        .enumerate()
        .take(max_rows)
        .map(|(index, worker)| {
            hits.push(
                Rect {
                    x: area.x,
                    y: area.y + 1 + index as u16,
                    width: area.width,
                    height: 1,
                },
                HitAction::SelectWorker(index),
            );
            worker_row(worker, index == app.rail.selected, app.focus)
        })
        .collect();

    let mut items = vec![ListItem::new(header)];
    if rows.is_empty() {
        items.push(ListItem::new(Line::from(Span::styled(
            "no tasks yet \u{2014} /swarm <title>",
            theme::dim(),
        ))));
    }
    items.extend(rows);

    frame.render_widget(List::new(items), area);
}

fn worker_row(worker: &WorkerView, selected: bool, focus: Focus) -> ListItem<'static> {
    let status_style = theme::status_style(worker.status.label());
    let marker = if selected { "\u{258c}" } else { " " };
    let mut spans = vec![
        Span::styled(marker.to_string(), theme::accent()),
        Span::styled("\u{25cf} ".to_string(), status_style),
        Span::styled(
            worker.id.clone(),
            if selected {
                theme::bold(theme::text())
            } else {
                theme::text()
            },
        ),
    ];
    if worker.paused {
        spans.push(Span::styled(" paused", Style::default().fg(theme::PLAN)));
    }
    if !worker.model.is_empty() {
        let short_model = worker.model.rsplit('/').next().unwrap_or(&worker.model);
        spans.push(Span::styled(
            format!(" ({})", truncate_str(short_model, 14)),
            theme::dim(),
        ));
    }
    let title = if worker.title.is_empty() {
        worker.last_message.clone()
    } else {
        worker.title.clone()
    };
    if !title.is_empty() {
        spans.push(Span::styled(format!("  {title}"), theme::dim()));
    }

    let mut item = ListItem::new(Line::from(spans));
    if selected {
        item = item.style(Style::default().bg(if focus == Focus::Rail {
            theme::RAISED
        } else {
            theme::SURFACE
        }));
    }
    item
}

fn draw_board(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    hits.push_scroll_zone(area, ScrollZone::RailBoard);
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(area);

    let mut hdr_spans = vec![
        Span::styled("BOARD", theme::bold(theme::muted())),
        Span::styled(format!("  {}", app.rail.board.len()), theme::dim()),
    ];
    if app.rail.board_scroll > 0 {
        hdr_spans.push(Span::styled(
            format!("  \u{2191}{}", app.rail.board_scroll),
            theme::accent(),
        ));
    } else if !app.rail.board.is_empty() {
        hdr_spans.push(Span::styled("  \u{00b7} wheel", theme::dim()));
    }
    frame.render_widget(Paragraph::new(Line::from(hdr_spans)), rows[0]);

    if app.rail.board.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("no events", theme::dim()))),
            rows[1],
        );
        return;
    }

    let raw_lines: Vec<Line<'static>> = app
        .rail
        .board
        .iter()
        .map(|event| {
            Line::from(vec![
                Span::styled(format!("{:>3} ", event.seq), theme::dim()),
                Span::styled(
                    format!("{} ", event.kind),
                    theme::status_style(board_kind_status(&event.kind)),
                ),
                Span::styled(event.message.clone(), theme::muted()),
            ])
        })
        .collect();
    let wrapped = wrap_lines(&raw_lines, rows[1].width.max(1) as usize);
    let view_h = rows[1].height as usize;
    let max_scroll = wrapped.len().saturating_sub(view_h);
    let offset = max_scroll.saturating_sub(app.rail.board_scroll.min(max_scroll));
    frame.render_widget(
        Paragraph::new(Text::from(wrapped)).scroll((offset as u16, 0)),
        rows[1],
    );
}

fn board_kind_status(kind: &str) -> &'static str {
    match kind {
        "worker.spawned" => "running",
        "verify.merged" | "worker.done" => "merged",
        "verify.failed" | "worker.killed" | "worker.failed" => "failed",
        _ => "pending",
    }
}

fn draw_inspector(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    let rows = Layout::vertical([
        Constraint::Length(6),
        Constraint::Percentage(38),
        Constraint::Min(5),
    ])
    .split(area);

    let Some(worker) = app.rail.selected_worker() else {
        frame.render_widget(
            Paragraph::new("no worker selected").style(theme::dim()),
            area,
        );
        return;
    };

    let header_rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(rows[0]);

    // Row 0: status + id + clickable "← back"
    let back_label = "\u{2190} back";
    let back_w = width_of(back_label) as u16;
    if header_rows[0].width > back_w + 4 {
        hits.push(
            Rect {
                x: header_rows[0].x + header_rows[0].width - back_w,
                y: header_rows[0].y,
                width: back_w,
                height: 1,
            },
            HitAction::CloseInspector,
        );
    }
    let mut top_spans = vec![
        Span::styled("\u{25cf} ", theme::status_style(worker.status.label())),
        Span::styled(worker.id.clone(), theme::bold(theme::text())),
        Span::styled(
            format!("  {}", worker.status.label()),
            theme::status_style(worker.status.label()),
        ),
    ];
    let top_used: usize = top_spans.iter().map(|s| width_of(&s.content)).sum();
    if header_rows[0].width as usize > top_used + back_w as usize {
        top_spans.push(Span::raw(
            " ".repeat(header_rows[0].width as usize - top_used - back_w as usize),
        ));
        top_spans.push(Span::styled(back_label, theme::accent()));
    }
    frame.render_widget(Paragraph::new(Line::from(top_spans)), header_rows[0]);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("model  ", theme::dim()),
            Span::styled(
                if worker.model.is_empty() {
                    "-".to_string()
                } else {
                    worker.model.clone()
                },
                theme::muted(),
            ),
        ])),
        header_rows[1],
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("worktree  ", theme::dim()),
            Span::styled(
                worker.worktree.clone().unwrap_or_else(|| "-".into()),
                theme::muted(),
            ),
        ])),
        header_rows[2],
    );

    render_hint_row(
        frame,
        header_rows[3],
        &[
            ("s steer", theme::dim(), None),
            (" \u{00b7} ", theme::dim(), None),
            ("p pause", theme::dim(), Some(HitAction::RailPauseToggle)),
            (" \u{00b7} ", theme::dim(), None),
            ("m model", theme::dim(), Some(HitAction::RailCycleModel)),
        ],
        hits,
    );
    render_hint_row(
        frame,
        header_rows[4],
        &[
            ("v verify", theme::dim(), Some(HitAction::RailVerify)),
            (" \u{00b7} ", theme::dim(), None),
            ("x kill", theme::dim(), Some(HitAction::RailKill)),
            (" \u{00b7} ", theme::dim(), None),
            ("esc back", theme::accent(), Some(HitAction::CloseInspector)),
        ],
        hits,
    );

    let mut diff_lines = vec![Line::from(Span::styled(
        "DIFF",
        theme::bold(theme::muted()),
    ))];
    if app.rail.diff.trim().is_empty() {
        diff_lines.push(Line::from(Span::styled("no changes yet", theme::dim())));
    } else {
        let width = rows[1].width as usize;
        diff_lines.extend(wrap_lines(&highlight_diff(&app.rail.diff), width));
    }
    frame.render_widget(Paragraph::new(diff_lines), rows[1]);

    // Session / stream history with wheel scroll
    hits.push_scroll_zone(rows[2], ScrollZone::RailStream);
    let stream_rows = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(rows[2]);
    let mut stream_hdr = vec![
        Span::styled("SESSION", theme::bold(theme::muted())),
        Span::styled(format!("  {} lines", app.rail.log.len()), theme::dim()),
    ];
    if app.rail.log_scroll > 0 {
        stream_hdr.push(Span::styled(
            format!("  \u{2191}{}", app.rail.log_scroll),
            theme::accent(),
        ));
    } else if !app.rail.log.is_empty() {
        stream_hdr.push(Span::styled("  \u{00b7} wheel", theme::dim()));
    }
    frame.render_widget(Paragraph::new(Line::from(stream_hdr)), stream_rows[0]);

    if app.rail.log.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("no output yet", theme::dim()))),
            stream_rows[1],
        );
    } else {
        let raw: Vec<Line<'static>> = app
            .rail
            .log
            .iter()
            .map(|line| Line::from(Span::styled(line.clone(), theme::muted())))
            .collect();
        let wrapped = wrap_lines(&raw, stream_rows[1].width.max(1) as usize);
        let view_h = stream_rows[1].height as usize;
        let max_scroll = wrapped.len().saturating_sub(view_h);
        let offset = max_scroll.saturating_sub(app.rail.log_scroll.min(max_scroll));
        frame.render_widget(
            Paragraph::new(Text::from(wrapped)).scroll((offset as u16, 0)),
            stream_rows[1],
        );
    }
}

/// Lay out `text` into display-width-bounded lines without stripping trailing
/// spaces, returning `(lines, cursor_row, cursor_col)` in terminal cells.
pub(crate) fn layout_composer(
    text: &str,
    cursor_char: usize,
    width: usize,
) -> (Vec<String>, usize, usize) {
    let width = width.max(1);
    let mut lines = vec![String::new()];
    let mut col = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_set = false;

    for (idx, ch) in text.chars().enumerate() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + cw > width && col > 0 {
            lines.push(String::new());
            col = 0;
        }
        if idx == cursor_char {
            cursor_row = lines.len() - 1;
            cursor_col = col;
            cursor_set = true;
        }
        if ch == '\n' {
            lines.push(String::new());
            col = 0;
            continue;
        }
        lines.last_mut().unwrap().push(ch);
        col += cw;
    }

    if !cursor_set {
        if col >= width {
            lines.push(String::new());
            col = 0;
        }
        cursor_row = lines.len() - 1;
        cursor_col = col;
    }

    (lines, cursor_row, cursor_col)
}

fn draw_route_picker(frame: &mut Frame, area: Rect, selected: usize, hits: &mut HitMap) {
    let choices = myriad_core::routing::CHOICES;
    let width = area.width.min(69);
    let narrow = width < 65 && area.height >= 10;
    let detail_rows = if narrow { 2 } else { 0 };
    let height = area.height.min(choices.len() as u16 + 2 + detail_rows);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    hits.push(area, HitAction::CloseOverlay);
    hits.push(rect, HitAction::Noop);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .style(Style::default().bg(theme::MODAL_BG))
        .title(" Next message ")
        .title_bottom(" ↑↓ choose · Enter apply · Esc cancel ");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if narrow {
        let desc = wrap_lines(
            &[Line::from(Span::styled(
                choices[selected].2,
                theme::muted(),
            ))],
            inner.width.max(1) as usize,
        );
        frame.render_widget(
            Paragraph::new(desc),
            Rect::new(
                inner.x,
                inner.bottom() - detail_rows,
                inner.width,
                detail_rows,
            ),
        );
    }
    let start = (selected + 1).saturating_sub(inner.height as usize);
    for (idx, (_, label, desc)) in choices
        .iter()
        .enumerate()
        .skip(start)
        .take(inner.height as usize)
    {
        let row = Rect::new(inner.x, inner.y + (idx - start) as u16, inner.width, 1);
        let (mark, style) = if selected == idx {
            ("›", theme::bold(theme::accent()))
        } else {
            (" ", theme::muted())
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(format!("{mark} {label:<12}"), style),
                Span::styled(if narrow { "" } else { *desc }, theme::muted()),
            ])),
            row,
        );
        hits.push(row, HitAction::ChooseRoute(idx));
    }
}

fn draw_composer(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    hits.push(area, HitAction::FocusComposer);
    let focused = app.focus == Focus::Composer && app.modal.is_none() && !app.help;
    let planning = app.mode == "plan";
    let rule_style = if !focused {
        Style::default().fg(theme::BORDER)
    } else if planning && app.orch_summary.is_none() && app.rail.steer_target().is_none() {
        Style::default().fg(theme::PLAN)
    } else {
        theme::dim()
    };
    let (title, title_style) = match app.rail.steer_target() {
        Some(worker) => (format!(" steer \u{2192} {worker} "), theme::accent()),
        None if app.viewing_subagent.is_none()
            && app.mode != "free"
            && (!planning || app.orch_summary.is_some()) =>
        {
            let label = if let Some(i) = app.next_route {
                format!("Next · {}", myriad_core::routing::CHOICES[i].1)
            } else if let Some(r) = app.route.as_ref().filter(|_| app.busy) {
                format!("{} · {}", r.label, r.phase)
            } else if app.adaptive {
                "Auto".into()
            } else {
                "Workflow".into()
            };
            let title = format!(" {label} ▾ F3 ");
            hits.push(
                Rect::new(area.x, area.y, (width_of(&title) as u16).min(area.width), 1),
                HitAction::PickRoute,
            );
            (title, theme::accent())
        }
        None => (String::new(), theme::accent()),
    };
    let mut block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(rule_style)
        .title(Span::styled(title, title_style))
        .padding(Padding::horizontal(1))
        .style(Style::default().bg(theme::SURFACE));

    if let Some((ctx_label, ctx_style)) = context_capacity_badge(app) {
        block = block.title_top(Line::from(Span::styled(ctx_label, ctx_style)).right_aligned());
    }

    if hits.transcript_scroll > 0 {
        let jump = if area.width >= 32 {
            " ↓ Latest · Ctrl+End "
        } else {
            " ↓ Latest "
        };
        let w = (width_of(jump) as u16).min(area.width);
        block = block
            .title_bottom(Line::from(Span::styled(jump, theme::bold(theme::accent()))).centered());
        hits.push(
            Rect::new(
                area.x + (area.width - w) / 2,
                area.bottom().saturating_sub(1),
                w,
                1,
            ),
            HitAction::JumpLatest,
        );
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let prompt = "\u{276f} ";
    let prompt_w = width_of(prompt) as u16;
    let text_width = (inner.width as usize)
        .saturating_sub(prompt_w as usize)
        .max(1);

    if app.input.text.is_empty() {
        let hint = if app.viewing_subagent.is_some() {
            "send a follow-up to this subagent"
        } else if app.rail.steer_target().is_some() {
            "steer this worker, or /command"
        } else {
            "ask anything, / for commands, @ for files"
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prompt, theme::bold(theme::accent())),
                Span::styled(hint, theme::dim()),
            ])),
            inner,
        );
        if focused {
            frame.set_cursor_position(Position::new(
                (inner.x + prompt_w).min(inner.x + inner.width.saturating_sub(1)),
                inner.y,
            ));
        }
        return;
    }

    let (wrapped_lines, cursor_row, cursor_col) =
        layout_composer(&app.input.text, app.input.cursor, text_width);
    let visible_rows = inner.height.max(1) as usize;
    let scroll_y = cursor_row.saturating_sub(visible_rows - 1);

    let rendered: Vec<Line<'static>> = wrapped_lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let prefix = if index == 0 { prompt } else { "  " };
            let prefix_style = if index == 0 {
                theme::bold(theme::accent())
            } else {
                theme::dim()
            };
            Line::from(vec![
                Span::styled(prefix, prefix_style),
                Span::styled(line, theme::text()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(rendered).scroll((scroll_y as u16, 0)), inner);

    if focused {
        let vis_row = cursor_row.saturating_sub(scroll_y);
        let x = inner.x + prompt_w + cursor_col as u16;
        let y = inner.y + vis_row as u16;
        frame.set_cursor_position(Position::new(
            x.min(inner.x + inner.width.saturating_sub(1)),
            y.min(inner.y + inner.height.saturating_sub(1)),
        ));
    }
}

fn context_capacity_badge(app: &App) -> Option<(String, Style)> {
    let (used, limit) = app.visible_context();
    if let Some(limit) = limit.filter(|&l| l > 0) {
        let pct = ((used as f64 / limit as f64) * 100.0).round().min(100.0) as u64;
        let style = if pct >= 85 {
            Style::default().fg(theme::FAILED)
        } else if pct >= 60 {
            Style::default().fg(theme::PLAN)
        } else {
            theme::dim()
        };
        Some((
            format!(
                " ctx {}/{} ({pct}%) ",
                format_tokens(used),
                format_tokens(limit)
            ),
            style,
        ))
    } else if used > 0 {
        Some((format!(" ctx {} ", format_tokens(used)), theme::dim()))
    } else {
        None
    }
}

fn draw_palette(frame: &mut Frame, app: &App, composer: Rect, hits: &mut HitMap) {
    let matches = app.palette_matches();
    if matches.is_empty() {
        return;
    }
    let selected = app.palette.as_ref().map(|p| p.selected).unwrap_or(0);
    let height = (matches.len() as u16 + 2).min(composer.y.saturating_sub(1).max(3));
    let width = composer.width.min(72);
    let area = Rect {
        x: composer.x + 1,
        y: composer.y.saturating_sub(height),
        width: width.saturating_sub(2),
        height,
    };

    frame.render_widget(Clear, area);
    let apply_hint = " \u{21b5} apply ";
    let esc_hint = " esc close ";
    let bottom_hints = Line::from(vec![
        Span::styled(apply_hint, theme::accent()),
        Span::styled("\u{00b7}", theme::dim()),
        Span::styled(esc_hint, theme::muted()),
    ])
    .right_aligned();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BORDER))
        .title(Span::styled(app.palette_title(), theme::muted()))
        .title_bottom(bottom_hints)
        .style(Style::default().bg(theme::MODAL_BG));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let bottom_y = area.y + area.height.saturating_sub(1);
    let esc_w = width_of(esc_hint) as u16;
    let apply_w = width_of(apply_hint) as u16;
    let right_edge = area.x + area.width.saturating_sub(1);
    if right_edge > area.x + esc_w + apply_w + 1 {
        let esc_x = right_edge - esc_w;
        let apply_x = esc_x - 1 - apply_w;
        hits.push(
            Rect {
                x: apply_x,
                y: bottom_y,
                width: apply_w,
                height: 1,
            },
            HitAction::ConfirmPalette,
        );
        hits.push(
            Rect {
                x: esc_x,
                y: bottom_y,
                width: esc_w,
                height: 1,
            },
            HitAction::CloseOverlay,
        );
    }

    let list_height = inner.height.max(1) as usize;
    let start = selected
        .saturating_sub(list_height.saturating_sub(1))
        .min(matches.len().saturating_sub(list_height));

    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .skip(start)
        .take(list_height)
        .enumerate()
        .map(|(row_idx, (index, item))| {
            hits.push(
                Rect {
                    x: inner.x,
                    y: inner.y + row_idx as u16,
                    width: inner.width,
                    height: 1,
                },
                HitAction::SelectPaletteItem(index),
            );
            let active = index == selected;
            let row_style = if active {
                Style::default().bg(theme::RAISED)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(vec![
                Span::styled(if active { "\u{25b8} " } else { "  " }, theme::accent()),
                Span::styled(
                    format!("{:<18}", truncate_str(&item.label, 17)),
                    if active {
                        theme::bold(theme::accent())
                    } else {
                        theme::bold(theme::text())
                    },
                ),
                Span::styled(item.description.clone(), theme::muted()),
            ]))
            .style(row_style)
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

fn draw_file_picker(frame: &mut Frame, app: &App, composer: Rect, hits: &mut HitMap) {
    let matches = app.file_picker_matches();
    if matches.is_empty() {
        return;
    }
    let selected = app.file_picker.as_ref().map(|p| p.selected).unwrap_or(0);
    let height = (matches.len() as u16 + 2).min(composer.y.saturating_sub(1).max(3));
    let width = composer.width.min(64).saturating_sub(2);
    let area = Rect {
        x: composer.x + 1,
        y: composer.y.saturating_sub(height),
        width,
        height,
    };

    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BORDER))
        .title(Span::styled(" Files ", theme::muted()))
        .style(Style::default().bg(theme::MODAL_BG));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .map(|(index, path)| {
            if (index as u16) < inner.height {
                hits.push(
                    Rect {
                        x: inner.x,
                        y: inner.y + index as u16,
                        width: inner.width,
                        height: 1,
                    },
                    HitAction::SelectFileItem(index),
                );
            }
            let active = index == selected;
            ListItem::new(Line::from(vec![
                Span::styled(if active { "\u{25b8} " } else { "  " }, theme::accent()),
                Span::styled(
                    path.clone(),
                    if active {
                        theme::bold(theme::text())
                    } else {
                        theme::muted()
                    },
                ),
            ]))
            .style(if active {
                Style::default().bg(theme::RAISED)
            } else {
                Style::default()
            })
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

#[allow(clippy::too_many_arguments)]
fn draw_model_picker(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    query: &str,
    selected: usize,
    target: PickerTarget,
    effort_index: usize,
    hits: &mut HitMap,
) {
    let width = area.width.min(68);
    let height = area.height.min(20);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    hits.push(area, HitAction::CloseOverlay);
    hits.push(popup, HitAction::Noop);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .title(Span::styled(" Switch Model ", theme::bold(theme::accent())))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let levels = app.picker_effort_levels(query, selected);
    let separate_effort = levels.len() > 1 && inner.width < 60;
    let rows = Layout::vertical([
        Constraint::Length(if separate_effort { 2 } else { 1 }),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(2),
        Constraint::Length(1),
    ])
    .split(inner);

    let mut target_spans = vec![Span::styled("Target: ", theme::dim())];
    let mut tx = rows[0].x + width_of("Target: ") as u16;
    for candidate in [
        PickerTarget::Active,
        PickerTarget::Planner,
        PickerTarget::Executor,
    ] {
        let label = format!(" {} ", candidate.label());
        let w = width_of(&label) as u16;
        hits.push(
            Rect {
                x: tx,
                y: rows[0].y,
                width: w,
                height: 1,
            }
            .intersection(rows[0]),
            HitAction::SetPickerTarget(candidate),
        );
        if candidate == target {
            target_spans.push(Span::styled(
                label,
                theme::pill(ratatui::style::Color::Black, theme::ACCENT),
            ));
        } else {
            target_spans.push(Span::styled(label, theme::muted()));
        }
        target_spans.push(Span::raw(" "));
        tx += w + 1;
    }
    let mut header = vec![Line::from(target_spans)];
    // No advertised ladder for this model -> no effort row at all (the
    // `default` sentinel alone is not a level worth displaying).
    if levels.len() > 1 {
        let effort = levels
            .get(effort_index)
            .map(String::as_str)
            .unwrap_or(DEFAULT_EFFORT);
        let effort_prefix = if separate_effort {
            "Effort: "
        } else {
            "  Effort: "
        };
        if separate_effort {
            tx = rows[0].x;
            header.push(Line::default());
        }
        let effort_w = width_of(effort_prefix) as u16 + width_of(effort) as u16;
        hits.push(
            Rect {
                x: tx,
                y: rows[0].y + u16::from(separate_effort),
                width: effort_w,
                height: 1,
            }
            .intersection(rows[0]),
            HitAction::CycleEffort,
        );
        let target_spans = &mut header.last_mut().unwrap().spans;
        target_spans.push(Span::styled(effort_prefix, theme::dim()));
        target_spans.push(Span::styled(effort, theme::bold(theme::text())));
    }
    frame.render_widget(Paragraph::new(header), rows[0]);

    let filter_line = if query.is_empty() {
        Line::from(vec![
            Span::styled("Filter: ", theme::dim()),
            Span::styled("type to filter models\u{2026}", theme::dim()),
        ])
    } else {
        Line::from(vec![
            Span::styled("Filter: ", theme::dim()),
            Span::styled(query.to_string(), theme::text()),
        ])
    };
    frame.render_widget(Paragraph::new(filter_line), rows[1]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "\u{2500}".repeat(rows[2].width as usize),
            theme::dim(),
        ))),
        rows[2],
    );

    let matches = app.model_picker_matches();
    let list_height = rows[3].height as usize;
    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new("no matching models").style(theme::dim()),
            rows[3],
        );
    } else {
        let start = selected
            .saturating_sub(list_height.saturating_sub(1))
            .min(matches.len().saturating_sub(list_height));
        let items: Vec<ListItem> = matches
            .iter()
            .enumerate()
            .skip(start)
            .take(list_height)
            .enumerate()
            .map(|(row_idx, (idx, id))| {
                hits.push(
                    Rect {
                        x: rows[3].x,
                        y: rows[3].y + row_idx as u16,
                        width: rows[3].width,
                        height: 1,
                    },
                    HitAction::SelectModelItem(idx),
                );
                let active = idx == selected;
                let current = *id == app.model;
                let is_planner =
                    !app.orch_planner.is_empty() && slot_matches_model(&app.orch_planner, id);
                let is_executor =
                    !app.orch_executor.is_empty() && slot_matches_model(&app.orch_executor, id);
                let mut spans = vec![
                    Span::styled(if active { "\u{25b8} " } else { "  " }, theme::accent()),
                    Span::styled(
                        id.clone(),
                        if active {
                            theme::bold(theme::text())
                        } else {
                            theme::muted()
                        },
                    ),
                ];
                if current {
                    spans.push(Span::styled(
                        "  \u{2713} active",
                        Style::default().fg(theme::DONE),
                    ));
                }
                if is_planner {
                    spans.push(Span::styled("  [P]", Style::default().fg(theme::PLAN)));
                }
                if is_executor {
                    spans.push(Span::styled("  [E]", Style::default().fg(theme::RUNNING)));
                }
                ListItem::new(Line::from(spans)).style(if active {
                    Style::default().bg(theme::RAISED)
                } else {
                    Style::default()
                })
            })
            .collect();
        frame.render_widget(List::new(items), rows[3]);
    }

    render_hint_row(
        frame,
        rows[4],
        &[
            (
                "tab target",
                theme::dim(),
                Some(HitAction::CyclePickerTarget),
            ),
            (" \u{00b7} ", theme::dim(), None),
            (
                "\u{2190}\u{2192} effort",
                theme::dim(),
                Some(HitAction::CycleEffort),
            ),
            (" \u{00b7} ", theme::dim(), None),
            ("\u{2191}\u{2193} select", theme::dim(), None),
            (" \u{00b7} ", theme::dim(), None),
            (
                "\u{21b5} apply",
                theme::accent(),
                Some(HitAction::ConfirmModal),
            ),
            (" \u{00b7} ", theme::dim(), None),
            ("esc close", theme::dim(), Some(HitAction::CloseOverlay)),
        ],
        hits,
    );

    let cursor_x = rows[1].x + width_of("Filter: ") as u16 + width_of(query) as u16;
    frame.set_cursor_position(Position::new(
        cursor_x.min(rows[1].x + rows[1].width.saturating_sub(1)),
        rows[1].y,
    ));
}

fn format_relative_age(updated_at_ms: u64) -> String {
    if updated_at_ms == 0 {
        return "-".into();
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let diff_s = now_ms.saturating_sub(updated_at_ms) / 1000;
    if diff_s < 60 {
        "now".into()
    } else if diff_s < 3600 {
        format!("{}m", diff_s / 60)
    } else if diff_s < 86_400 {
        format!("{}h", diff_s / 3600)
    } else {
        format!("{}d", diff_s / 86_400)
    }
}

fn draw_session_picker(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    query: &str,
    selected: usize,
    hits: &mut HitMap,
) {
    let matches = app.filtered_sessions();
    let width = area.width.clamp(46, 82);
    let height = area.height.clamp(11, 20);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    hits.push(area, HitAction::CloseOverlay);
    hits.push(rect, HitAction::Noop);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            " Sessions \u{2014} resume or start new ",
            theme::bold(theme::accent()),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let rows = Layout::vertical([
        Constraint::Length(1), // filter
        Constraint::Length(1), // separator
        Constraint::Min(3),    // list
        Constraint::Length(1), // hints
    ])
    .split(inner);

    let filter_line = Line::from(vec![
        Span::styled("Filter: ", theme::accent()),
        Span::styled(query.to_string(), theme::bold(theme::text())),
    ]);
    frame.render_widget(Paragraph::new(filter_line), rows[0]);
    frame.render_widget(
        Paragraph::new(Span::styled(
            "\u{2500}".repeat(rows[1].width as usize),
            Style::default().fg(theme::BORDER),
        )),
        rows[1],
    );

    let list_height = rows[2].height as usize;
    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                "  (no saved sessions in ~/.myriad/sessions — press ^N to start one)",
                theme::dim(),
            )])),
            rows[2],
        );
    } else {
        let selected = selected.min(matches.len().saturating_sub(1));
        let start = selected.saturating_sub(list_height.saturating_sub(1));
        let end = (start + list_height).min(matches.len());
        let items: Vec<ListItem<'_>> = matches[start..end]
            .iter()
            .enumerate()
            .map(|(row_idx, s)| {
                let idx = start + row_idx;
                hits.push(
                    Rect {
                        x: rows[2].x,
                        y: rows[2].y + row_idx as u16,
                        width: rows[2].width,
                        height: 1,
                    },
                    HitAction::SelectSessionItem(idx),
                );
                let active = idx == selected;
                let is_current = !app.session_id.is_empty() && s.id == app.session_id;
                let mut spans = vec![
                    Span::styled(if active { "\u{25b8} " } else { "  " }, theme::accent()),
                    Span::styled(
                        if is_current { "\u{25cf} " } else { "  " },
                        Style::default().fg(theme::DONE),
                    ),
                    Span::styled(
                        s.title.clone(),
                        if active {
                            theme::bold(theme::text())
                        } else {
                            theme::muted()
                        },
                    ),
                ];
                if app.has_draft(&s.id) {
                    spans.push(Span::styled("  Draft", theme::accent()));
                }
                if let Some(workspace) = &s.workspace {
                    spans.push(Span::styled(format!("  {workspace}"), theme::dim()));
                }
                if s.orch_enabled {
                    spans.push(Span::styled(" [ORCH]", Style::default().fg(theme::PLAN)));
                }
                if s.swarm_active {
                    spans.push(Span::styled(
                        " [SWARM]",
                        Style::default().fg(theme::RUNNING),
                    ));
                }
                spans.push(Span::styled(
                    format!(
                        "  {}m \u{00b7} {}",
                        s.message_count,
                        format_relative_age(s.updated_at_ms)
                    ),
                    theme::dim(),
                ));
                ListItem::new(Line::from(spans)).style(if active {
                    Style::default().bg(theme::RAISED)
                } else {
                    Style::default()
                })
            })
            .collect();
        frame.render_widget(List::new(items), rows[2]);
    }

    render_hint_row(
        frame,
        rows[3],
        &[
            (
                "\u{21b5} resume",
                theme::accent(),
                Some(HitAction::ConfirmModal),
            ),
            (" \u{00b7} ", theme::dim(), None),
            ("^N new", theme::dim(), Some(HitAction::NewSessionAction)),
            (" \u{00b7} ", theme::dim(), None),
            (
                "^D delete",
                theme::dim(),
                Some(HitAction::DeleteSelectedSession),
            ),
            (" \u{00b7} ", theme::dim(), None),
            ("esc close", theme::dim(), Some(HitAction::CloseOverlay)),
        ],
        hits,
    );

    let cursor_x = rows[0].x + width_of("Filter: ") as u16 + width_of(query) as u16;
    frame.set_cursor_position(Position::new(
        cursor_x.min(rows[0].x + rows[0].width.saturating_sub(1)),
        rows[0].y,
    ));
}

fn draw_turn_picker(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    mode: crate::TurnPickerMode,
    query: &str,
    selected: usize,
    hits: &mut HitMap,
) {
    let matches = app.filtered_turns();
    let width = area.width.clamp(46, 82);
    let height = area.height.clamp(11, 20);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    hits.push(area, HitAction::CloseOverlay);
    hits.push(rect, HitAction::Noop);
    frame.render_widget(Clear, rect);
    let title = match mode {
        crate::TurnPickerMode::Fork => " Fork \u{2014} clone up to turn into new session ",
        crate::TurnPickerMode::Revert => " Revert \u{2014} rewind conversation & workspace files ",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1))
        .title(Span::styled(title, theme::bold(theme::accent())));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(inner);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Filter: ", theme::accent()),
            Span::styled(query.to_string(), theme::bold(theme::text())),
        ])),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            "\u{2500}".repeat(rows[1].width as usize),
            Style::default().fg(theme::BORDER),
        )),
        rows[1],
    );

    let list_height = rows[2].height as usize;
    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                "  (no user turns in active session)",
                theme::dim(),
            )])),
            rows[2],
        );
    } else {
        let selected = selected.min(matches.len().saturating_sub(1));
        let start = selected.saturating_sub(list_height.saturating_sub(1));
        let end = (start + list_height).min(matches.len());
        let items: Vec<ListItem<'_>> = matches[start..end]
            .iter()
            .enumerate()
            .map(|(row_idx, t)| {
                let idx = start + row_idx;
                hits.push(
                    Rect {
                        x: rows[2].x,
                        y: rows[2].y + row_idx as u16,
                        width: rows[2].width,
                        height: 1,
                    },
                    HitAction::SelectTurnItem(idx),
                );
                let active = idx == selected;
                let mut spans = vec![
                    Span::styled(if active { "\u{25b8} " } else { "  " }, theme::accent()),
                    Span::styled(format!("#{} ", t.index), theme::dim()),
                    Span::styled(
                        t.prompt.clone(),
                        if active {
                            theme::bold(theme::text())
                        } else {
                            theme::muted()
                        },
                    ),
                ];
                if t.files_changed > 0 {
                    spans.push(Span::styled(
                        format!("  [{} files]", t.files_changed),
                        Style::default().fg(theme::PLAN),
                    ));
                } else if t.has_git_tree {
                    spans.push(Span::styled("  [git]", Style::default().fg(theme::DONE)));
                }
                spans.push(Span::styled(
                    format!("  {}", format_relative_age(t.timestamp_ms)),
                    theme::dim(),
                ));
                ListItem::new(Line::from(spans)).style(if active {
                    Style::default().bg(theme::RAISED)
                } else {
                    Style::default()
                })
            })
            .collect();
        frame.render_widget(List::new(items), rows[2]);
    }

    match mode {
        crate::TurnPickerMode::Fork => render_hint_row(
            frame,
            rows[3],
            &[
                (
                    "\u{21b5} fork turn",
                    theme::accent(),
                    Some(HitAction::ConfirmModal),
                ),
                (" \u{00b7} ", theme::dim(), None),
                (
                    "^F fork current",
                    theme::dim(),
                    Some(HitAction::ForkCurrentLeaf),
                ),
                (" \u{00b7} ", theme::dim(), None),
                ("esc close", theme::dim(), Some(HitAction::CloseOverlay)),
            ],
            hits,
        ),
        crate::TurnPickerMode::Revert => render_hint_row(
            frame,
            rows[3],
            &[
                (
                    "\u{21b5} revert before turn",
                    theme::accent(),
                    Some(HitAction::ConfirmModal),
                ),
                (" \u{00b7} ", theme::dim(), None),
                ("esc close", theme::dim(), Some(HitAction::CloseOverlay)),
            ],
            hits,
        ),
    }

    let cursor_x = rows[0].x + width_of("Filter: ") as u16 + width_of(query) as u16;
    frame.set_cursor_position(Position::new(
        cursor_x.min(rows[0].x + rows[0].width.saturating_sub(1)),
        rows[0].y,
    ));
}

fn draw_message_actions(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    turn_index: usize,
    selected: usize,
    hits: &mut HitMap,
) {
    let turn = app.visible_turn(turn_index);
    let context = turn.map(|t| &t.context);
    let mut options = vec![
        ("Fork from this turn", "new independent session"),
        ("Revert before this turn", "restore chat and files"),
        ("Reuse prompt", "add original text to draft"),
        ("Retry in fork", "edit text in a new chat, keep files"),
    ];
    if let Some((label, _)) = context.and_then(|c| c.suggestion.as_ref()) {
        options.push((label.as_str(), "add suggestion to draft"));
    }
    let files = context.map_or(&[][..], |c| c.files.as_slice());
    let width = area.width.min(68);
    let base = 5 + options.len() as u16;
    let file_rows = (files.len() as u16).min(area.height.saturating_sub(base));
    let height = area.height.min(base + file_rows);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    hits.push(area, HitAction::CloseOverlay);
    hits.push(rect, HitAction::Noop);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            format!(" Turn #{} Actions ", turn_index + 1),
            theme::bold(theme::accent()),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let rows = Layout::vertical([
        Constraint::Length(1), // prompt preview
        Constraint::Length(1), // separator
        Constraint::Length(options.len() as u16),
        Constraint::Length(file_rows),
        Constraint::Length(1),
    ])
    .split(inner);

    let preview = app.user_prompts().nth(turn_index).unwrap_or("");
    let mut preview_spans = vec![
        Span::styled("\u{276f} ", theme::accent()),
        Span::styled(
            truncate_str(preview, (rows[0].width as usize).saturating_sub(14)),
            theme::muted(),
        ),
    ];
    if let Some(t) = turn {
        if t.files_changed > 0 {
            preview_spans.push(Span::styled(
                format!(" [{}f]", t.files_changed),
                Style::default().fg(theme::PLAN),
            ));
        } else if t.has_git_tree {
            preview_spans.push(Span::styled(" [git]", Style::default().fg(theme::DONE)));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(preview_spans)), rows[0]);
    frame.render_widget(
        Paragraph::new(Span::styled(
            "\u{2500}".repeat(rows[1].width as usize),
            Style::default().fg(theme::BORDER),
        )),
        rows[1],
    );

    let operations = files
        .iter()
        .take(file_rows as usize)
        .map(|file| Line::styled(truncate_str(file, rows[3].width as usize), theme::dim()))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(operations), rows[3]);
    let items: Vec<ListItem<'_>> = options
        .iter()
        .enumerate()
        .map(|(idx, (label, desc))| {
            hits.push(
                Rect {
                    x: rows[2].x,
                    y: rows[2].y + idx as u16,
                    width: rows[2].width,
                    height: 1,
                },
                HitAction::SelectMessageAction(idx),
            );
            let active = idx == selected;
            ListItem::new(Line::from(vec![
                Span::styled(if active { "\u{25b8} " } else { "  " }, theme::accent()),
                Span::styled(
                    (*label).to_string(),
                    if active {
                        theme::bold(theme::text())
                    } else {
                        theme::muted()
                    },
                ),
                Span::styled(format!("  \u{2014} {desc}"), theme::dim()),
            ]))
            .style(if active {
                Style::default().bg(theme::RAISED)
            } else {
                Style::default()
            })
        })
        .collect();
    frame.render_widget(List::new(items), rows[2]);

    render_hint_row(
        frame,
        rows[4],
        &[
            (
                "\u{21b5} select",
                theme::accent(),
                Some(HitAction::ConfirmModal),
            ),
            (" \u{00b7} ", theme::dim(), None),
            ("\u{2191}\u{2193} move", theme::dim(), None),
            (" \u{00b7} ", theme::dim(), None),
            ("esc close", theme::dim(), Some(HitAction::CloseOverlay)),
        ],
        hits,
    );
}

fn render_hint_row(
    frame: &mut Frame,
    row: Rect,
    segments: &[(&str, Style, Option<HitAction>)],
    hits: &mut HitMap,
) {
    let mut x = row.x;
    let mut spans = Vec::with_capacity(segments.len());
    for (text, style, action) in segments {
        let w = width_of(text) as u16;
        if let Some(act) = action {
            hits.push(
                Rect {
                    x,
                    y: row.y,
                    width: w,
                    height: 1,
                },
                act.clone(),
            );
        }
        x = x.saturating_add(w);
        spans.push(Span::styled((*text).to_string(), *style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), row);
}

fn slot_matches_model(slot_model: &str, model_id: &str) -> bool {
    let base = slot_model
        .rsplit_once(" (")
        .map(|(head, tail)| {
            if tail.ends_with(')') {
                head
            } else {
                slot_model
            }
        })
        .unwrap_or(slot_model);
    model_id == base || model_id.rsplit('/').next() == Some(base)
}

fn draw_login_modal(
    frame: &mut Frame,
    area: Rect,
    provider_index: usize,
    key: &str,
    hits: &mut HitMap,
) {
    let width = area.width.clamp(30, 60);
    let height = area.height.clamp(8, 11);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    hits.push(area, HitAction::CloseOverlay);
    hits.push(popup, HitAction::Noop);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .title(Span::styled(
            " Encrypted Key Vault ",
            theme::bold(theme::accent()),
        ))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut provider_spans = vec![Span::styled("Provider: ", theme::dim())];
    let mut px = inner.x + width_of("Provider: ") as u16;
    for (idx, name) in LOGIN_PROVIDERS.iter().enumerate() {
        if idx > 0 {
            provider_spans.push(Span::raw("  "));
            px += 2;
        }
        let pill_text = if idx == provider_index {
            format!(" {name} ")
        } else {
            (*name).to_string()
        };
        let pw = width_of(&pill_text) as u16;
        if inner.height > 2 {
            hits.push(
                Rect {
                    x: px,
                    y: inner.y + 2,
                    width: pw,
                    height: 1,
                },
                HitAction::SelectLoginProvider(idx),
            );
        }
        px += pw;
        if idx == provider_index {
            provider_spans.push(Span::styled(
                pill_text,
                theme::pill(ratatui::style::Color::Black, theme::ACCENT),
            ));
        } else {
            provider_spans.push(Span::styled(pill_text, theme::muted()));
        }
    }

    let key_dots = key.chars().count().min(36);
    let masked = if key.is_empty() {
        Span::styled("paste or type API key\u{2026}", theme::dim())
    } else {
        Span::styled("\u{2022}".repeat(key_dots), theme::text())
    };

    let lines = vec![
        Line::from(Span::styled(
            "Stored locally with AES-256-GCM (0600, never echoed).",
            theme::dim(),
        )),
        Line::from(""),
        Line::from(provider_spans),
        Line::from(""),
        Line::from(vec![Span::styled("API Key:  ", theme::dim()), masked]),
        Line::from(""),
    ];
    frame.render_widget(Paragraph::new(lines), inner);

    if inner.height > 6 {
        render_hint_row(
            frame,
            Rect {
                x: inner.x,
                y: inner.y + 6,
                width: inner.width,
                height: 1,
            },
            &[
                (
                    "tab provider",
                    theme::dim(),
                    Some(HitAction::CycleLoginProvider),
                ),
                (" \u{00b7} ", theme::dim(), None),
                (
                    "\u{21b5} save & connect",
                    theme::accent(),
                    Some(HitAction::ConfirmModal),
                ),
                (" \u{00b7} ", theme::dim(), None),
                ("esc close", theme::dim(), Some(HitAction::CloseOverlay)),
            ],
            hits,
        );
    }

    if inner.height > 4 {
        let cursor_x = inner.x + width_of("API Key:  ") as u16 + key_dots as u16;
        frame.set_cursor_position(Position::new(
            cursor_x.min(inner.x + inner.width.saturating_sub(1)),
            inner.y + 4,
        ));
    }
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect, hits: &mut HitMap) {
    let planning = app.mode == "plan";
    let orch_on = app.orch_summary.is_some();
    let agent_name = if app.agent_name.is_empty() {
        "build"
    } else {
        app.agent_name.as_str()
    };

    let mut spans = vec![Span::styled(" ", theme::dim())];
    let mut x = area.x + 1;

    // Left pill: ORCH badge in /orch mode, or clickable Permission pill (Shift+Tab) in manual mode
    if app.mode == "free" {
        let label = " FREE·RW ";
        x += width_of(label) as u16;
        spans.push(Span::styled(
            label,
            theme::pill(ratatui::style::Color::Black, theme::RUNNING),
        ));
    } else if orch_on {
        let orch_label = " ORCH ";
        let orch_w = width_of(orch_label) as u16;
        x += orch_w;
        spans.push(Span::styled(
            orch_label,
            theme::pill(ratatui::style::Color::Black, theme::ACCENT),
        ));
    } else {
        let perm_label = if planning {
            " PLAN\u{00b7}RO "
        } else {
            " EXEC\u{00b7}RW "
        };
        let perm_w = width_of(perm_label) as u16;
        hits.push(
            Rect {
                x,
                y: area.y,
                width: perm_w,
                height: 1,
            },
            HitAction::ToggleMode,
        );
        x += perm_w;
        spans.push(if planning {
            Span::styled(
                perm_label,
                theme::pill(ratatui::style::Color::Black, theme::PLAN),
            )
        } else {
            Span::styled(
                perm_label,
                theme::pill(ratatui::style::Color::Black, theme::RUNNING),
            )
        });
    }

    // Clickable Agent badge (Tab)
    let agent_label = format!(" Agent:{agent_name}");
    let agent_w = width_of(&agent_label) as u16;
    hits.push(
        Rect {
            x,
            y: area.y,
            width: agent_w,
            height: 1,
        },
        HitAction::CycleAgent,
    );
    spans.push(Span::styled(agent_label, theme::bold(theme::accent())));

    // Model/slot labels are informational only (no click target): switching
    // happens through the explicit ^M model button, Ctrl+M, or /model.
    if let Some((id, _)) = &app.viewing_subagent {
        spans.push(Span::styled(format!("  ·  child {id}"), theme::accent()));
        if let Some(label) = app.child_model_label(id) {
            spans.push(Span::styled(format!("  ·  {label}"), theme::muted()));
        }
    } else if orch_on {
        if let Some(summary) = &app.orch_summary {
            spans.push(Span::styled("  \u{00b7}  ", theme::dim()));
            spans.push(Span::styled(summary.clone(), theme::muted()));
        }
    } else {
        // The model name is informational only: switching happens through the
        // explicit ORCH/Planner/Executor pills or the keyboard shortcut, so a
        // stray click on the label never opens the picker.
        if !app.model.is_empty() && app.model != "unconfigured" {
            let s = match &app.effort {
                Some(effort) => format!("  \u{00b7}  {} ({effort})", app.model),
                None => format!("  \u{00b7}  {}", app.model),
            };
            spans.push(Span::styled(s, theme::muted()));
        }
        if !app.provider.is_empty() {
            let s = format!(" ({})", app.provider);
            spans.push(Span::styled(s, theme::dim()));
        }
    }

    // Build right-side segments with optional per-shortcut click targets
    let mut right_segments: Vec<(String, Style, Option<HitAction>)> = Vec::new();
    if app.ctrl_c_ticks > 0 {
        right_segments.push((
            "press ctrl+c again to exit  ".to_string(),
            Style::default().fg(theme::PLAN),
            None,
        ));
    } else if let Some((level, msg, _)) = &app.toast {
        let style = match level {
            NoticeLevel::Info => Style::default()
                .fg(theme::DONE)
                .add_modifier(Modifier::BOLD),
            NoticeLevel::Warn => Style::default()
                .fg(theme::PLAN)
                .add_modifier(Modifier::BOLD),
            NoticeLevel::Error => Style::default()
                .fg(theme::FAILED)
                .add_modifier(Modifier::BOLD),
        };
        right_segments.push((format!("{msg}  "), style, None));
    } else if app.focus == Focus::Rail {
        right_segments.push((
            "j/k select \u{00b7} \u{21b5} inspect \u{00b7} s/p/m/v/x \u{00b7} esc back  "
                .to_string(),
            theme::dim(),
            None,
        ));
    } else {
        if let Some(budget) = app.token_budget {
            right_segments.push((
                format!(
                    "{}/{} tok \u{00b7} ",
                    format_tokens(app.tokens_used),
                    format_tokens(budget)
                ),
                theme::dim(),
                None,
            ));
        } else if app.tokens_used > 0 {
            right_segments.push((
                format!("{} tok \u{00b7} ", format_tokens(app.tokens_used)),
                theme::dim(),
                None,
            ));
        }
        if app.verbose {
            right_segments.push(("verbose \u{00b7} ".to_string(), theme::dim(), None));
        }
        right_segments.push((
            "^B swarm".to_string(),
            theme::dim(),
            Some(HitAction::ToggleRail),
        ));
        right_segments.push((" \u{00b7} ".to_string(), theme::dim(), None));
        if let Some(index) = app
            .user_prompts()
            .count()
            .checked_sub(1)
            .filter(|_| app.viewing_subagent.is_none() && !app.busy)
        {
            right_segments.push((
                "F4 actions".to_string(),
                theme::accent(),
                Some(HitAction::OpenMessageActions(index)),
            ));
        } else {
            right_segments.push((
                "Tab agent".to_string(),
                theme::dim(),
                Some(HitAction::CycleAgent),
            ));
        }
        right_segments.push((" \u{00b7} ".to_string(), theme::dim(), None));
        right_segments.push((
            "F1 help".to_string(),
            theme::dim(),
            Some(HitAction::ToggleHelp),
        ));
        right_segments.push(("  ".to_string(), theme::dim(), None));
    }

    let left_width: usize = spans.iter().map(|span| width_of(&span.content)).sum();
    let right_width: usize = right_segments.iter().map(|(s, _, _)| width_of(s)).sum();
    if area.width as usize > left_width + right_width {
        let gap = area.width as usize - left_width - right_width;
        spans.push(Span::styled(" ".repeat(gap), Style::default()));
        let mut rx = area.x + (left_width + gap) as u16;
        for (text, style, action) in right_segments {
            let w = width_of(&text) as u16;
            if let Some(act) = action {
                hits.push(
                    Rect {
                        x: rx,
                        y: area.y,
                        width: w,
                        height: 1,
                    },
                    act,
                );
            }
            rx += w;
            spans.push(Span::styled(text, style));
        }
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::SURFACE)),
        area,
    );
}

fn draw_help(frame: &mut Frame, area: Rect, hits: &mut HitMap) {
    let width = area.width.clamp(20, 72);
    let height = area.height.min(26);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    hits.push(area, HitAction::CloseOverlay);
    hits.push(popup, HitAction::Noop);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .title(Span::styled(
            " Myriad Shortcuts ",
            theme::bold(theme::accent()),
        ))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut lines = vec![
        Line::from(Span::styled(
            "composer & navigation",
            theme::bold(theme::muted()),
        )),
        help_row("\u{21b5} / \u{21e7}\u{21b5}", "send \u{00b7} newline"),
        help_row(
            "tab / \u{21e7}tab",
            "switch agent (A/B) \u{00b7} Plan \u{2194} Execute",
        ),
        help_row("F3", "choose how to work on the next message"),
        help_row("F4", "last turn · reuse, follow up, fork or revert"),
        help_row("ctrl+m", "switch model / orch Planner & Executor"),
        help_row("/login", "encrypted Vault login modal"),
        help_row("@file", "attach workspace file path"),
        help_row("\u{2191} / \u{2193}", "history \u{00b7} popup selection"),
        help_row(
            "wheel / pgup",
            "scroll transcript · Ctrl+End to return to latest",
        ),
        help_row("esc", "close popup \u{00b7} press twice to interrupt"),
        help_row(
            "ctrl+c (\u{00d7}2)",
            "clear/cancel \u{00b7} press twice to quit",
        ),
        Line::from(""),
        Line::from(Span::styled("swarm rail", theme::bold(theme::muted()))),
        help_row("ctrl+b / F2", "toggle swarm rail"),
        help_row("tab", "focus rail / composer"),
        help_row(
            "j / k \u{00b7} \u{21b5}",
            "select task \u{00b7} inspect diff & stream",
        ),
        help_row(
            "s / p / m",
            "steer \u{00b7} pause/resume \u{00b7} cycle model",
        ),
        help_row("v / x / n", "verify+merge \u{00b7} kill \u{00b7} new task"),
        Line::from(""),
        Line::from(Span::styled("view", theme::bold(theme::muted()))),
        help_row("ctrl+o / F1", "verbose diffs \u{00b7} this help"),
    ];
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("press esc to close", theme::dim())));

    let width = inner.width as usize;
    let wrapped_help = wrap_lines(&lines, width);
    if let Some(close_row) = wrapped_help.len().checked_sub(1)
        && (close_row as u16) < inner.height
    {
        hits.push(
            Rect {
                x: inner.x,
                y: inner.y + close_row as u16,
                width: inner.width,
                height: 1,
            },
            HitAction::CloseOverlay,
        );
    }
    frame.render_widget(
        Paragraph::new(Text::from(wrapped_help)).alignment(Alignment::Left),
        inner,
    );
}

fn help_row(key: &str, description: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<18}"), theme::accent()),
        Span::styled(description.to_string(), theme::muted()),
    ])
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::{NoticeLevel, ToolState, WorkerStatus};

    fn buffer_text(app: &App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn resize_reflows_full_width_and_drops_shortcuts_over_model_labels() {
        let mut app = App::new("/ws", "m");
        app.orch_summary = Some("planner-one | executor-two".into());
        app.push_item(Item::Assistant {
            text: "x".repeat(124),
            footer: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(140, 18)).unwrap();
        let mut hits = HitMap::default();
        for width in [140, 40, 140] {
            terminal.backend_mut().resize(width, 18);
            terminal
                .draw(|frame| draw_with_hits(frame, &app, &mut hits))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(width.min(124) - 1, 0)].symbol(), "x");
            assert_eq!(buffer[(0, 1)].symbol(), if width == 40 { "x" } else { " " });
            for col in 24..width.min(49) {
                assert_eq!(hits.hit(col, 17), None);
            }
            assert_eq!(
                hits.hit(135, 17),
                (width == 140).then_some(HitAction::ToggleHelp)
            );
        }
        assert_eq!(
            layout_composer("abcd", 4, 4),
            (vec!["abcd".into(), "".into()], 1, 0)
        );
        assert_eq!(
            layout_composer("abc界", 3, 4),
            (vec!["abc".into(), "界".into()], 1, 0)
        );
    }

    #[test]
    fn reasoning_body_survives_completion_and_replay_without_verbose() {
        use crate::UiEvent;
        use myriad_core::stream::{TranscriptItem, TurnEvent};
        let mut app = App::new("/ws", "m");
        let text = "**Checking**\n\nfirst line\nsecond line[REDACTED]";
        app.ingest(UiEvent::Turn(TurnEvent::Thinking { text: text.into() }));
        assert!(buffer_text(&app, 80, 20).contains("second line"));
        app.ingest(UiEvent::Turn(TurnEvent::Text {
            text: "done".into(),
        }));
        for replay in [false, true] {
            if replay {
                app.ingest(UiEvent::SessionLoaded {
                    id: "c".into(),
                    title: String::new(),
                    parent_id: Some("p".into()),
                    items: vec![TranscriptItem::Thinking {
                        text: text.into(),
                        redacted: false,
                    }],
                });
            }
            let screen = buffer_text(&app, 80, 20);
            assert!(screen.contains("Thought: Checking") && screen.contains("second line"));
            assert!(!screen.contains("[REDACTED]"));
        }
    }

    #[test]
    fn narrow_picker_shows_effort_and_cancel_confirmation_is_visible() {
        let mut app = App::new("/ws", "m");
        app.set_model_catalog(vec![
            myriad_core::ModelInfo::new("m").with_reasoning_efforts(["3"]),
        ]);
        app.open_model_picker();
        app.handle_key(crate::UiKey::Right);
        assert!(buffer_text(&app, 40, 16).contains("Effort: 3"));
        app.handle_key(crate::UiKey::Esc);
        app.busy = true;
        app.handle_key(crate::UiKey::Esc);
        assert!(buffer_text(&app, 40, 16).contains("Press Esc again"));
    }

    #[test]
    fn free_mode_shows_active_access_and_disables_workflow_switching() {
        let mut app = App::new("/ws", "m");
        app.mode = "free".into();
        let text = buffer_text(&app, 90, 20);
        assert!(text.contains("FREE·RW") && !text.contains("Auto ▾ F3"));
        assert_eq!(app.handle_key(crate::UiKey::BackTab), None);
        app.handle_key(crate::UiKey::F3);
        assert!(app.modal.is_none());
    }

    #[test]
    fn workflow_picker_is_visible_on_narrow_terminals() {
        let mut app = App::new("/ws", "m");
        assert!(buffer_text(&app, 46, 18).contains("Auto ▾ F3"));
        app.handle_key(crate::UiKey::F3);
        let screen = buffer_text(&app, 46, 18);
        assert!(screen.contains("Next message") && screen.contains("Compare"));
        app.handle_hit(HitAction::ChooseRoute(3));
        assert!(buffer_text(&app, 46, 18).contains("Next · Parallel"));
    }

    #[test]
    fn welcome_actions_keep_draft_and_busy_hint_explains_enter() {
        let mut app = App::new("/ws", "deepseek-chat");
        let mut hits = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();
        assert!((0..20).any(|y| hits.hit(3, y) == Some(HitAction::StartPlan)));
        app.input.insert("检查代码");
        app.busy = true;
        assert!(buffer_text(&app, 40, 20).contains("Enter interrupts"));
        app.busy = false;
        app.handle_hit(HitAction::StartPlan);
        app.handle_hit(HitAction::StartPlan);
        assert_eq!(app.input.text, "/plan 检查代码");
        app.handle_hit(HitAction::IncludeFile);
        assert_eq!(app.input.text, "/plan 检查代码 @");
    }

    #[test]
    fn welcome_state_lists_the_workspace_and_commands() {
        let app = App::new("/workspace/myriad", "deepseek-chat");
        let text = buffer_text(&app, 96, 24);
        assert!(text.contains("Myriad"), "{text}");
        assert!(text.contains("/workspace/myriad"), "{text}");
        assert!(text.contains("/plan <goal>"), "{text}");
        assert!(text.contains("ask anything"), "{text}");
    }

    #[test]
    fn slot_label_matches_bare_or_provider_prefixed_model_id() {
        assert!(slot_matches_model("deepseek-v4", "deepseek-v4"));
        assert!(slot_matches_model("deepseek-v4", "opencode-go/deepseek-v4"));
        assert!(slot_matches_model(
            "opencode-go/deepseek-v4",
            "opencode-go/deepseek-v4"
        ));
        assert!(slot_matches_model("grok-4.7:xhigh", "grok-4.7:xhigh"));
        assert!(slot_matches_model(
            "grok-4.7:xhigh (high)",
            "grok-4.7:xhigh"
        ));
        assert!(!slot_matches_model("grok-4.7:xhigh", "grok-4.7"));
        assert!(!slot_matches_model(
            "deepseek-v4",
            "anthropic/claude-sonnet-4-5"
        ));
        assert!(!slot_matches_model(
            "deepseek-v4",
            "opencode-go/deepseek-v3"
        ));
    }

    #[test]
    fn viewing_subagent_banner_shows_back_hint() {
        let mut app = App::new("/ws", "m");
        app.session_id = "parent-1".into();
        app.ingest(crate::app::UiEvent::SessionLoaded {
            id: "sub-7".into(),
            title: "child".into(),
            items: vec![myriad_core::stream::TranscriptItem::Assistant {
                text: "child output".into(),
            }],
            parent_id: Some("parent-1".into()),
        });
        let text = buffer_text(&app, 90, 24);
        assert!(text.contains("viewing subagent sub-7"), "{text}");
        assert!(text.contains("/back to return"), "{text}");
        assert_eq!(app.session_id, "parent-1");
    }

    #[test]
    fn reading_position_survives_streaming_and_can_resume_following() {
        let mut app = App::new("/ws", "m");
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let mut hits = HitMap::default();
        for n in 0..30 {
            app.push_item(Item::User {
                text: format!("line {n}"),
            });
        }
        let mut render = |app: &mut App, hits: &mut HitMap| {
            terminal
                .draw(|frame| draw_with_hits(frame, app, hits))
                .unwrap();
            app.scroll = hits.transcript_scroll;
        };
        render(&mut app, &mut hits);
        app.handle_key(crate::UiKey::PageUp);
        render(&mut app, &mut hits);
        // A viewport may start on the spacer between messages.
        let first_row = (0..2).find(|&y| hits.hit(0, y).is_some()).unwrap();
        let top = hits.hit(0, first_row);
        let distance = app.scroll;
        assert!(matches!(top, Some(HitAction::OpenMessageActions(_))));
        app.push_item(Item::User { text: "new".into() });
        render(&mut app, &mut hits);
        assert_eq!(hits.hit(0, first_row), top);
        assert!(app.scroll > distance);
        assert!((0..20).any(|y| hits.hit(40, y) == Some(HitAction::JumpLatest)));
        app.handle_key(crate::UiKey::CtrlEnd);
        render(&mut app, &mut hits);
        assert_eq!(app.scroll, 0);
        assert!(!(0..20).any(|y| hits.hit(40, y) == Some(HitAction::JumpLatest)));
    }

    #[test]
    fn click_expands_one_tool_only() {
        let mut app = App::new("/ws", "m");
        for idx in 0..2 {
            app.push_item(Item::Tool {
                id: idx.to_string(),
                expanded: false,
                name: "Read".into(),
                summary: "Read(file)".into(),
                state: ToolState::Ok,
                preview: format!("preview-{idx}"),
                diff: None,
            });
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let mut hits = HitMap::default();
        terminal
            .draw(|frame| draw_with_hits(frame, &app, &mut hits))
            .unwrap();
        assert_eq!(hits.hit(2, 1), Some(HitAction::ToggleTool(1)));
        app.handle_hit(hits.hit(2, 1).unwrap());
        let screen = buffer_text(&app, 80, 20);
        assert!(screen.contains("preview-1") && !screen.contains("preview-0"));
        app.handle_hit(HitAction::ToggleTool(1));
        assert!(!buffer_text(&app, 80, 20).contains("preview-1"));
    }

    #[test]
    fn renders_streamed_items_and_tool_diffs() {
        let mut app = App::new("/ws", "m");
        app.push_item(Item::User {
            text: "fix the parser".into(),
        });
        app.push_item(Item::Tool {
            expanded: false,
            id: "c1".into(),
            name: "Edit".into(),
            summary: "Edit(src/lib.rs) +1 \u{2212}1".into(),
            state: ToolState::Ok,
            preview: "Edited src/lib.rs".into(),
            diff: Some("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n-old\n+new\n".into()),
        });
        app.push_item(Item::Assistant {
            text: "## Done\n\nFixed it.".into(),
            footer: None,
        });
        app.push_item(Item::Notice {
            level: NoticeLevel::Error,
            text: "boom".into(),
        });

        let text = buffer_text(&app, 90, 30);
        assert!(text.contains("fix the parser"), "{text}");
        assert!(text.contains("Edit(src/lib.rs)"), "{text}");
        assert!(text.contains("-old"), "{text}");
        assert!(text.contains("+new"), "{text}");
        assert!(text.contains("Done"), "{text}");
        assert!(text.contains("boom"), "{text}");
    }

    #[test]
    fn rail_shows_workers_board_and_inspector() {
        let mut app = App::new("/ws", "m");
        app.rail.visible = true;
        app.rail.workers.push(WorkerView {
            status: WorkerStatus::Running,
            last_message: "editing".into(),
            ..WorkerView::new("a", "write the parser")
        });
        app.rail.board.push(myriad_swarm::BoardEvent {
            seq: 3,
            kind: "worker.spawned".into(),
            task_id: Some("a".into()),
            message: "branch worker/a".into(),
        });
        let text = buffer_text(&app, 120, 30);
        assert!(text.contains("SWARM"), "{text}");
        assert!(text.contains("write the parser"), "{text}");
        assert!(text.contains("worker.spawned"), "{text}");

        app.rail.inspector = true;
        app.rail.diff = "--- a/x\n+++ b/x\n@@\n+added".into();
        let text = buffer_text(&app, 120, 30);
        assert!(text.contains("DIFF"), "{text}");
        assert!(text.contains("+added"), "{text}");
        assert!(text.contains("steer \u{2192} a"), "{text}");
    }

    #[test]
    fn palette_lists_matching_commands() {
        let mut app = App::new("/ws", "m");
        app.input.insert("/mo");
        app.refresh_palette();
        let text = buffer_text(&app, 80, 24);
        assert!(text.contains("/model"), "{text}");
        assert!(text.contains("/mode"), "{text}");
    }

    #[test]
    fn watchdog_ledger_expands_on_demand() {
        use myriad_core::watchdog::{Report, Stage};
        let mut app = App::new("/ws", "m");
        let mut report = Report::new(Stage::Answering, "Preparing an answer · tools off");
        report.details.push("9 reads · 5 searches".into());
        app.ingest(crate::UiEvent::Turn(
            myriad_core::stream::TurnEvent::Watchdog { report },
        ));
        let compact = buffer_text(&app, 70, 16);
        assert!(compact.contains("tools off") && !compact.contains("9 reads"));
        app.handle_hit(HitAction::ToggleWatchdog(0));
        assert!(buffer_text(&app, 70, 16).contains("9 reads"));
    }

    #[test]
    fn watchdog_pause_is_visible_in_compact_mode() {
        use myriad_core::watchdog::{Report, Stage};
        let mut app = App::new("/ws", "m");
        app.ingest(crate::UiEvent::Turn(myriad_core::stream::TurnEvent::Watchdog {
            report: Report::new(Stage::Paused, "Repeated reasoning paused"),
        }));
        assert!(buffer_text(&app, 60, 15).contains("Repeated reasoning paused"));
    }

    #[test]
    fn routing_explanation_expands_on_demand() {
        let mut app = App::new("/ws", "m");
        app.ingest(crate::UiEvent::Turn(
            myriad_core::stream::TurnEvent::Routing {
                route: myriad_core::routing::RouteEvent {
                    label: "Parallel".into(),
                    phase: "Execute".into(),
                    model: "m".into(),
                    source: "Auto".into(),
                    reason: "Independent tasks".into(),
                },
            },
        ));
        let compact = buffer_text(&app, 80, 20);
        assert!(compact.contains("Why?") && !compact.contains("Independent tasks"));
        app.handle_hit(HitAction::ToggleRoute(0));
        assert!(buffer_text(&app, 80, 20).contains("Independent tasks"));
    }

    #[test]
    fn help_overlay_is_drawn_over_the_app() {
        let mut app = App::new("/ws", "m");
        app.help = true;
        let text = buffer_text(&app, 100, 30);
        assert!(text.contains("ctrl+b"), "{text}");
        assert!(text.contains("press esc to close"), "{text}");
    }

    #[test]
    fn modals_and_activity_line_render_cleanly() {
        let mut app = App::new("/ws", "deepseek-chat");
        app.busy = true;
        app.busy_ticks = 20;
        let busy_text = buffer_text(&app, 100, 24);
        assert!(busy_text.contains("Working"), "{busy_text}");
        assert!(busy_text.contains("esc to interrupt"), "{busy_text}");

        app.busy = false;
        app.set_model_catalog(vec![
            myriad_core::ModelInfo::new("deepseek-chat"),
            myriad_core::ModelInfo::new("claude-sonnet-4-5"),
        ]);
        app.open_model_picker();
        let model_text = buffer_text(&app, 100, 24);
        assert!(model_text.contains("Switch Model"), "{model_text}");
        assert!(model_text.contains("claude-sonnet-4-5"), "{model_text}");

        app.open_login_modal();
        let login_text = buffer_text(&app, 100, 24);
        assert!(login_text.contains("Encrypted Key Vault"), "{login_text}");
        assert!(login_text.contains("opencode-go"), "{login_text}");
    }

    #[test]
    fn tokens_are_formatted_compactly() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(12_400), "12.4k");
        assert_eq!(format_tokens(2_500_000), "2.5M");
    }

    #[test]
    fn composer_cursor_matches_display_width_for_ascii_spaces_and_cjk() {
        // Empty input: cursor sits right after "❯ " (2 cells) + inner left pad (1) = x=3
        let mut app = App::new("/ws", "m");
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let pos = terminal.get_cursor_position().unwrap();
        assert_eq!(pos, Position::new(3, 9));

        // Trailing space preserved: "/orch " (6 chars) -> cursor at x = 3 + 6 = 9
        app.input.insert("/orch ");
        terminal.draw(|f| draw(f, &app)).unwrap();
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(9, 9));

        // CJK double-width + trailing space: "你好 " = 2 + 2 + 1 = 5 cells
        let (lines, row, col) = layout_composer("你好 ", 3, 20);
        assert_eq!(lines, vec!["你好 "]);
        assert_eq!((row, col), (0, 5));

        // Soft wrap preserves cursor row & col accurately
        let (lines, row, col) = layout_composer("abcdef", 5, 4);
        assert_eq!(lines, vec!["abcd", "ef"]);
        assert_eq!((row, col), (1, 1));
    }

    #[test]
    fn composer_shows_context_capacity_without_duplicate_plan_title() {
        let mut app = App::new("/ws", "deepseek-chat");
        app.mode = "plan".into();
        app.context_used = 16_000;
        let text = buffer_text(&app, 100, 20);
        assert!(!text.contains("PLAN (read-only)"), "{text}");
        assert!(text.contains("ctx 16.0k/128.0k (13%)"), "{text}");
        assert!(text.contains("PLAN\u{00b7}RO"), "{text}");
    }

    #[test]
    fn mouse_hits_cover_footer_pills_model_shortcuts_and_modals() {
        let mut app = App::new("/ws", "deepseek-chat");
        app.provider = "deepseek".into();
        app.set_model_catalog(vec![
            myriad_core::ModelInfo::new("deepseek-chat"),
            myriad_core::ModelInfo::new("claude-sonnet-4-5"),
        ]);
        let mut hits = HitMap::default();
        let backend = TestBackend::new(110, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();

        // Footer is on row 23:
        // " EXEC·RW " (cols 1..10), " Agent:build" (cols 10..22), "  ·  deepseek-chat (deepseek)"
        assert_eq!(hits.hit(2, 23), Some(HitAction::ToggleMode));
        assert_eq!(hits.hit(12, 23), Some(HitAction::CycleAgent));
        // The model label itself is inert; switching is an explicit action.
        assert_eq!(hits.hit(30, 23), None);
        // Right side F1 help (last ~9 cols)
        assert_eq!(hits.hit(104, 23), Some(HitAction::ToggleHelp));

        // Opening the picker and clicking the second row selects claude-sonnet-4-5
        app.open_model_picker_for(PickerTarget::Active);
        assert!(matches!(app.modal, Some(Modal::ModelPicker { .. })));

        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();
        // Find the second model row hit target
        let row2_hit = (0..24)
            .find_map(|y| {
                (0..110).find_map(|x| match hits.hit(x, y) {
                    Some(HitAction::SelectModelItem(1)) => Some((x, y)),
                    _ => None,
                })
            })
            .expect("model row 1 hit target");
        assert_eq!(
            app.handle_hit(hits.hit(row2_hit.0, row2_hit.1).unwrap()),
            Some(crate::Effect::SelectModel {
                model: "claude-sonnet-4-5".into(),
                effort: None,
            })
        );

        // Login modal: clicking "↵ save & connect" submits Effect::Login, clicking "esc close" closes it
        app.open_login_modal();
        app.handle_key(crate::UiKey::Char('s'));
        app.handle_key(crate::UiKey::Char('k'));
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();
        let save_pos = (0..24)
            .find_map(|y| {
                (0..110).find_map(|x| {
                    matches!(hits.hit(x, y), Some(HitAction::ConfirmModal)).then_some((x, y))
                })
            })
            .expect("save & connect hit target");
        let esc_pos = (0..24)
            .find_map(|y| {
                (0..110).find_map(|x| {
                    matches!(hits.hit(x, y), Some(HitAction::CloseOverlay)).then_some((x, y))
                })
            })
            .expect("esc close hit target");
        assert_eq!(
            app.handle_hit(hits.hit(save_pos.0, save_pos.1).unwrap()),
            Some(crate::Effect::Login {
                provider: "deepseek".into(),
                key: "sk".into(),
            })
        );
        app.handle_hit(hits.hit(esc_pos.0, esc_pos.1).unwrap());
        assert!(app.modal.is_none());
    }

    #[test]
    fn swarm_panel_supports_clicking_worker_to_inspect_and_scrolling_board() {
        use myriad_swarm::{BoardEvent, SwarmSnapshot, SwarmWorkerSnapshot, TaskStatus};

        let mut app = App::new("/ws", "deepseek-chat");
        app.rail.ingest_snapshot(SwarmSnapshot {
            workers: vec![SwarmWorkerSnapshot {
                id: "scout-1".into(),
                title: "inspect auth".into(),
                model: "deepseek-chat".into(),
                status: TaskStatus::Merged,
                worktree: Some("in-place".into()),
                paused: false,
                log: vec!["line 1".into(), "line 2".into(), "line 3".into()],
                log_cursor: 3,
                diff: String::new(),
            }],
            board: vec![
                BoardEvent {
                    seq: 1,
                    kind: "worker.spawned".into(),
                    task_id: Some("scout-1".into()),
                    message: "started".into(),
                },
                BoardEvent {
                    seq: 2,
                    kind: "worker.steer".into(),
                    task_id: Some("scout-1".into()),
                    message: "lead -> scout-1: check jwt".into(),
                },
            ],
        });
        assert!(app.rail.visible);

        let mut hits = HitMap::default();
        let backend = TestBackend::new(120, 28);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();

        // Click worker row to open session inspector
        let worker_pos = (0..28)
            .find_map(|y| {
                (0..120).find_map(|x| {
                    matches!(hits.hit(x, y), Some(HitAction::SelectWorker(0))).then_some((x, y))
                })
            })
            .expect("worker row 0 hit");
        app.handle_hit(hits.hit(worker_pos.0, worker_pos.1).unwrap());
        assert!(app.rail.inspector);
        assert_eq!(app.rail.log, vec!["line 1", "line 2", "line 3"]);

        // Re-draw inspector and verify ScrollZone::RailStream + clickable "← back"
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();
        let stream_pos = (0..28)
            .find_map(|y| {
                (0..120).find_map(|x| {
                    matches!(hits.scroll_zone(x, y), Some(ScrollZone::RailStream)).then_some((x, y))
                })
            })
            .expect("stream scroll zone");
        assert_eq!(
            hits.scroll_zone(stream_pos.0, stream_pos.1),
            Some(ScrollZone::RailStream)
        );
        let back_pos = (0..28)
            .find_map(|y| {
                (0..120).find_map(|x| {
                    matches!(hits.hit(x, y), Some(HitAction::CloseInspector)).then_some((x, y))
                })
            })
            .expect("close inspector hit");
        app.handle_hit(hits.hit(back_pos.0, back_pos.1).unwrap());
        assert!(!app.rail.inspector);

        // Verify ScrollZone::RailBoard in list view
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();
        assert!(
            (0..28)
                .any(|y| (0..120).any(|x| hits.scroll_zone(x, y) == Some(ScrollZone::RailBoard)))
        );

        // In /orch mode, footer shows ORCH pill and omits manual PLAN·RO / EXEC·RW permission pills
        app.orch_summary = Some("Plan:deepseek-reasoner | Exec:deepseek-chat".into());
        app.mode = "plan".into();
        let orch_text = buffer_text(&app, 120, 24);
        assert!(orch_text.contains("ORCH"), "{orch_text}");
        assert!(!orch_text.contains("PLAN\u{00b7}RO"), "{orch_text}");
        assert!(!orch_text.contains("EXEC\u{00b7}RW"), "{orch_text}");
    }

    #[test]
    fn session_picker_renders_rows_cursor_and_hits() {
        use myriad_core::session::SessionSummary;

        let mut app = App::new("/ws", "deepseek-chat");
        app.session_id = "s-1".into();
        app.ingest(crate::UiEvent::Sessions(vec![SessionSummary {
            id: "s-1".into(),
            path: "/ws/.myriad/sessions/s-1.jsonl".into(),
            title: "Refactor session store".into(),
            preview: "Done".into(),
            created_at_ms: 1000,
            updated_at_ms: 2000,
            message_count: 6,
            node_count: 6,
            agent: Some("build".into()),
            model: Some(myriad_core::orchestrator::ModelSpec::new("deepseek-chat")),
            orch_enabled: true,
            planner: None,
            executor: None,
            mode: Some("plan".into()),
            swarm_active: true,
            workspace: None,
        }]));
        app.open_session_picker();

        let mut hits = HitMap::default();
        let backend = TestBackend::new(100, 26);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();

        let text = buffer_text(&app, 100, 26);
        assert!(text.contains("Refactor session store"), "{text}");
        assert!(text.contains("[ORCH]"), "{text}");
        assert!(text.contains("[SWARM]"), "{text}");

        assert!(
            (0..26)
                .any(|y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::SelectSessionItem(0))))
        );
        assert!(
            (0..26).any(|y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::NewSessionAction)))
        );
        assert!((0..26).any(|y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::DeleteSelectedSession))));
        assert!((0..26).any(|y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::CloseOverlay))));
    }

    #[test]
    fn turn_picker_renders_turns_and_hits() {
        use myriad_core::session::TurnView;

        let mut app = App::new("/ws", "deepseek-chat");
        app.ingest(crate::UiEvent::Turns {
            mode: None,
            turns: vec![TurnView {
                node_id: "n1".into(),
                parent_id: None,
                reply_node_id: None,
                index: 1,
                prompt: "Refactor auth".into(),
                timestamp_ms: 1000,
                context: Default::default(),
                files_changed: 2,
                has_git_tree: true,
            }],
        });
        app.open_turn_picker(crate::TurnPickerMode::Revert);

        let mut hits = HitMap::default();
        let backend = TestBackend::new(100, 26);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();

        let text = buffer_text(&app, 100, 26);
        assert!(text.contains("Refactor auth"), "{text}");
        assert!(text.contains("[2 files]"), "{text}");
        assert!(
            (0..26).any(|y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::SelectTurnItem(0))))
        );
    }

    #[test]
    fn clicking_user_message_opens_fork_revert_menu() {
        use myriad_core::session::TurnView;

        let mut app = App::new("/ws", "deepseek-chat");
        app.push_item(Item::User {
            text: "inspect main.rs".into(),
        });
        app.push_item(Item::Assistant {
            text: "Looks clean.".into(),
            footer: None,
        });
        app.ingest(crate::UiEvent::Turns {
            mode: None,
            turns: vec![TurnView {
                node_id: "u1".into(),
                parent_id: None,
                reply_node_id: Some("a1".into()),
                index: 1,
                prompt: "inspect main.rs".into(),
                timestamp_ms: 1000,
                context: Default::default(),
                files_changed: 0,
                has_git_tree: true,
            }],
        });

        let mut hits = HitMap::default();
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();

        let msg_pos = (0..24)
            .find_map(|y| {
                (0..100).find_map(|x| {
                    matches!(hits.hit(x, y), Some(HitAction::OpenMessageActions(0)))
                        .then_some((x, y))
                })
            })
            .expect("user message click target");
        app.handle_hit(hits.hit(msg_pos.0, msg_pos.1).unwrap());
        assert!(matches!(
            app.modal,
            Some(Modal::MessageActions {
                turn_index: 0,
                selected: 0
            })
        ));

        terminal
            .draw(|f| draw_with_hits(f, &app, &mut hits))
            .unwrap();
        let text = buffer_text(&app, 100, 24);
        assert!(text.contains("Fork from this turn"), "{text}");
        assert!(text.contains("Revert before this turn"), "{text}");
        assert!(
            (0..24).any(
                |y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::SelectMessageAction(0)))
            )
        );
        assert!(
            (0..24).any(
                |y| (0..100).any(|x| hits.hit(x, y) == Some(HitAction::SelectMessageAction(1)))
            )
        );
    }
}
