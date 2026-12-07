//! Rendering of [`App`]: Claude Code / Kimi-Code calm terminal aesthetic
//! with transparent native background, hairline composer, shimmer activity line,
//! interactive modals, and a collapsible swarm rail.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph,
};

use crate::app::{
    App, Focus, Item, LOGIN_PROVIDERS, Modal, NoticeLevel, ToolState, WorkerView,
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

/// Draw the whole TUI.
pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(theme::BG)), area);

    let activity_height = if app.busy { 1 } else { 0 };
    let composer_height = (app.input.line_count().min(6) as u16) + 2;
    let rows = Layout::vertical([
        Constraint::Min(4),
        Constraint::Length(activity_height),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .split(area);

    let show_rail = app.rail.visible && rows[0].width > RAIL_WIDTH + 24;
    if show_rail {
        let columns =
            Layout::horizontal([Constraint::Min(24), Constraint::Length(RAIL_WIDTH)]).split(rows[0]);
        draw_transcript(frame, app, columns[0]);
        draw_rail(frame, app, columns[1]);
    } else {
        draw_transcript(frame, app, rows[0]);
    }

    if app.busy {
        draw_activity(frame, app, rows[1]);
    }

    draw_composer(frame, app, rows[2]);
    draw_footer(frame, app, rows[3]);

    if app.palette.is_some() {
        draw_palette(frame, app, rows[2]);
    } else if app.file_picker.is_some() {
        draw_file_picker(frame, app, rows[2]);
    }

    if let Some(modal) = &app.modal {
        match modal {
            Modal::ModelPicker { query, selected } => {
                draw_model_picker(frame, app, area, query, *selected);
            }
            Modal::Login {
                provider_index,
                key,
            } => {
                draw_login_modal(frame, area, *provider_index, key);
            }
        }
    }

    if app.help {
        draw_help(frame, area);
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
    let elapsed = (app.busy_ticks as f64 * 0.06).max(0.1);
    let mut spans = vec![
        Span::styled(format!("  {} ", spinner(app)), theme::accent()),
    ];
    spans.extend(theme::shimmer_spans("Working\u{2026}", app.tick));
    let mut meta = format!("  ({elapsed:.1}s");
    if app.tokens_used > 0 {
        meta.push_str(&format!(" \u{00b7} \u{2191} {} tok", format_tokens(app.tokens_used)));
    }
    meta.push_str(" \u{00b7} esc to interrupt)");
    spans.push(Span::styled(meta, theme::dim()));

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::BG)),
        area,
    );
}

fn draw_transcript(frame: &mut Frame, app: &App, area: Rect) {
    let inner = Rect {
        x: area.x.saturating_add(2),
        y: area.y,
        width: area.width.saturating_sub(4).max(10),
        height: area.height,
    };
    let width = (inner.width as usize).min(108).max(10);
    let lines = wrap_lines(&transcript_lines(app, width), width);
    let height = inner.height as usize;
    let max_scroll = lines.len().saturating_sub(height);
    let offset = max_scroll.saturating_sub(app.scroll.min(max_scroll));

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .style(Style::default().bg(theme::BG))
            .scroll((offset as u16, 0)),
        inner,
    );
}

/// Build the unwrapped transcript lines for the current state.
pub fn transcript_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if app.items.is_empty() {
        lines.extend(welcome_lines(app, width));
        return lines;
    }

    for item in &app.items {
        match item {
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
            Item::Assistant { text } => {
                lines.extend(crate::markdown::render(text));
            }
            Item::Thinking { text } => {
                lines.extend(thinking_lines(text, app.verbose));
            }
            Item::Tool {
                name,
                summary,
                state,
                preview,
                diff,
                ..
            } => {
                lines.push(tool_header(app, name, summary, *state));
                if !preview.is_empty() && (app.verbose || *state == ToolState::Err) {
                    let limit = if app.verbose {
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
                    lines.extend(diff_lines(diff, app.verbose));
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
        lines.push(Line::from(""));
    }
    lines.pop();
    lines
}

fn pad_spans_to(spans: Vec<Span<'static>>, target_width: usize) -> Vec<Span<'static>> {
    let used: usize = spans.iter().map(|s| width_of(&s.content)).sum();
    let mut out = spans;
    if target_width > used {
        out.push(Span::raw(" ".repeat(target_width - used)));
    }
    out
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

fn welcome_lines(app: &App, available_width: usize) -> Vec<Line<'static>> {
    let box_w = available_width.min(92).max(36);
    let inner_w = box_w.saturating_sub(4);
    let unconfigured = app.model.is_empty() || app.model == "unconfigured";

    let mut left_rows: Vec<Vec<Span<'static>>> = vec![
        vec![
            Span::styled("\u{25c6} ", theme::bold(theme::accent())),
            Span::styled("Welcome to Myriad", theme::bold(theme::text())),
        ],
        vec![Span::styled(
            "coding & cyber swarm agent",
            theme::dim(),
        )],
        vec![],
        vec![
            Span::styled("workspace  ", theme::dim()),
            Span::styled(
                truncate_str(&app.workspace, inner_w.saturating_sub(14)),
                theme::muted(),
            ),
        ],
        vec![
            Span::styled("model      ", theme::dim()),
            Span::styled(
                if unconfigured {
                    "unconfigured".to_string()
                } else {
                    truncate_str(&app.model, inner_w.saturating_sub(14))
                },
                if unconfigured {
                    Style::default().fg(theme::PLAN)
                } else {
                    theme::text()
                },
            ),
        ],
    ];
    if !app.provider.is_empty() {
        left_rows.push(vec![
            Span::styled("provider   ", theme::dim()),
            Span::styled(app.provider.clone(), theme::muted()),
        ]);
    } else if unconfigured {
        left_rows.push(vec![Span::styled(
            "no provider yet \u{2014} /login to save encrypted key",
            Style::default().fg(theme::PLAN),
        )]);
    }

    let right_rows: Vec<Vec<Span<'static>>> = vec![
        vec![Span::styled("Quick start", theme::bold(theme::muted()))],
        vec![
            Span::styled("/plan <goal>   ", theme::accent()),
            Span::styled("read-only investigation", theme::dim()),
        ],
        vec![
            Span::styled("tab            ", theme::accent()),
            Span::styled("switch agent (A/B)", theme::dim()),
        ],
        vec![
            Span::styled("shift+tab      ", theme::accent()),
            Span::styled("plan \u{2194} execute", theme::dim()),
        ],
        vec![
            Span::styled("ctrl+m \u{00b7} /orch ", theme::accent()),
            Span::styled("model \u{00b7} dual-model engine", theme::dim()),
        ],
        vec![
            Span::styled("/login         ", theme::accent()),
            Span::styled("encrypted key vault", theme::dim()),
        ],
        vec![
            Span::styled("ctrl+b \u{00b7} @file ", theme::accent()),
            Span::styled("swarm rail \u{00b7} attach file", theme::dim()),
        ],
    ];

    let mut lines = vec![Line::from("")];
    let title = " \u{25c6} Myriad ";
    let top_fill = box_w.saturating_sub(3 + width_of(title));
    lines.push(Line::from(vec![
        Span::styled("\u{256d}\u{2500}", theme::dim()),
        Span::styled(title, theme::bold(theme::accent())),
        Span::styled(format!("{}\u{256e}", "\u{2500}".repeat(top_fill)), theme::dim()),
    ]));

    let two_col = box_w >= 74;
    if two_col {
        let left_w = (inner_w * 48) / 100;
        let right_w = inner_w.saturating_sub(left_w + 3);
        let row_count = left_rows.len().max(right_rows.len());
        for i in 0..row_count {
            let l = left_rows.get(i).cloned().unwrap_or_default();
            let r = right_rows.get(i).cloned().unwrap_or_default();
            let mut row = vec![Span::styled("\u{2502} ", theme::dim())];
            row.extend(pad_spans_to(l, left_w));
            row.push(Span::styled(" \u{2502} ", theme::dim()));
            row.extend(pad_spans_to(r, right_w));
            row.push(Span::styled(" \u{2502}", theme::dim()));
            lines.push(Line::from(row));
        }
    } else {
        for r in left_rows.into_iter().chain(std::iter::once(vec![])).chain(right_rows) {
            let mut row = vec![Span::styled("\u{2502} ", theme::dim())];
            row.extend(pad_spans_to(r, inner_w));
            row.push(Span::styled(" \u{2502}", theme::dim()));
            lines.push(Line::from(row));
        }
    }

    lines.push(Line::from(Span::styled(
        format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(box_w.saturating_sub(2))),
        theme::dim(),
    )));
    lines
}

fn thinking_lines(text: &str, verbose: bool) -> Vec<Line<'static>> {
    let all: Vec<&str> = text.lines().collect();
    if verbose {
        return all
            .iter()
            .enumerate()
            .map(|(index, raw)| {
                Line::from(vec![
                    Span::styled(
                        if index == 0 { "\u{2234} " } else { "\u{2502} " }.to_string(),
                        theme::dim(),
                    ),
                    Span::styled((*raw).to_string(), theme::italic(theme::dim())),
                ])
            })
            .collect();
    }
    let first = all.first().copied().unwrap_or("");
    let mut spans = vec![
        Span::styled("\u{2234} ".to_string(), theme::dim()),
        Span::styled(first.to_string(), theme::italic(theme::dim())),
    ];
    if all.len() > 1 {
        spans.push(Span::styled(
            format!("  (+{} lines \u{00b7} ctrl+o)", all.len() - 1),
            theme::dim(),
        ));
    }
    vec![Line::from(spans)]
}

fn tool_header(app: &App, name: &str, summary: &str, state: ToolState) -> Line<'static> {
    let (dot, dot_style, summary_style) = match state {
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
    let mut lines: Vec<Line<'static>> = highlight_diff(diff)
        .into_iter()
        .map(indent)
        .collect();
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

fn draw_rail(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(theme::BORDER))
        .style(Style::default().bg(theme::SURFACE))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.rail.inspector {
        draw_inspector(frame, app, inner);
        return;
    }

    let rows = Layout::vertical([Constraint::Min(4), Constraint::Length(8)]).split(inner);
    draw_workers(frame, app, rows[0]);
    draw_board(frame, app, rows[1]);
}

fn draw_workers(frame: &mut Frame, app: &App, area: Rect) {
    let running = app
        .rail
        .workers
        .iter()
        .filter(|worker| worker.status == crate::app::WorkerStatus::Running)
        .count();
    let header = Line::from(vec![
        Span::styled("SWARM", theme::bold(theme::muted())),
        Span::styled(
            format!("  {} tasks \u{00b7} {running} running", app.rail.workers.len()),
            theme::dim(),
        ),
    ]);

    let rows: Vec<ListItem> = app
        .rail
        .workers
        .iter()
        .enumerate()
        .map(|(index, worker)| worker_row(worker, index == app.rail.selected, app.focus))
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

fn draw_board(frame: &mut Frame, app: &App, area: Rect) {
    let mut lines = vec![Line::from(Span::styled(
        "BOARD",
        theme::bold(theme::muted()),
    ))];
    let height = area.height.saturating_sub(1) as usize;
    let events: Vec<_> = app.rail.board.iter().rev().take(height).rev().collect();
    if events.is_empty() {
        lines.push(Line::from(Span::styled("no events", theme::dim())));
    }
    for event in events {
        lines.push(Line::from(vec![
            Span::styled(format!("{:>4} ", event.seq), theme::dim()),
            Span::styled(
                format!("{} ", event.kind),
                theme::status_style(board_kind_status(&event.kind)),
            ),
            Span::styled(event.message.clone(), theme::muted()),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn board_kind_status(kind: &str) -> &'static str {
    match kind {
        "worker.spawned" => "running",
        "verify.merged" => "merged",
        "verify.failed" | "worker.killed" => "failed",
        _ => "pending",
    }
}

fn draw_inspector(frame: &mut Frame, app: &App, area: Rect) {
    let rows = Layout::vertical([
        Constraint::Length(6),
        Constraint::Min(4),
        Constraint::Length(8),
    ])
    .split(area);

    let Some(worker) = app.rail.selected_worker() else {
        frame.render_widget(
            Paragraph::new("no worker selected").style(theme::dim()),
            area,
        );
        return;
    };

    let header = vec![
        Line::from(vec![
            Span::styled("\u{25cf} ", theme::status_style(worker.status.label())),
            Span::styled(worker.id.clone(), theme::bold(theme::text())),
            Span::styled(
                format!("  {}", worker.status.label()),
                theme::status_style(worker.status.label()),
            ),
        ]),
        Line::from(vec![
            Span::styled("model  ", theme::dim()),
            Span::styled(
                if worker.model.is_empty() {
                    "-".to_string()
                } else {
                    worker.model.clone()
                },
                theme::muted(),
            ),
        ]),
        Line::from(vec![
            Span::styled("worktree  ", theme::dim()),
            Span::styled(
                worker.worktree.clone().unwrap_or_else(|| "-".into()),
                theme::muted(),
            ),
        ]),
        Line::from(Span::styled(
            "s steer \u{00b7} p pause \u{00b7} m model",
            theme::dim(),
        )),
        Line::from(Span::styled(
            "v verify \u{00b7} x kill \u{00b7} esc back",
            theme::dim(),
        )),
        Line::from(""),
    ];
    frame.render_widget(Paragraph::new(header), rows[0]);

    let mut diff_lines = vec![Line::from(Span::styled("DIFF", theme::bold(theme::muted())))];
    if app.rail.diff.trim().is_empty() {
        diff_lines.push(Line::from(Span::styled("no changes yet", theme::dim())));
    } else {
        let width = rows[1].width as usize;
        diff_lines.extend(wrap_lines(&highlight_diff(&app.rail.diff), width));
    }
    frame.render_widget(Paragraph::new(diff_lines), rows[1]);

    let mut log_lines = vec![Line::from(Span::styled("STREAM", theme::bold(theme::muted())))];
    let height = rows[2].height.saturating_sub(1) as usize;
    let tail: Vec<&String> = app.rail.log.iter().rev().take(height).rev().collect();
    if tail.is_empty() {
        log_lines.push(Line::from(Span::styled("no output yet", theme::dim())));
    }
    for line in tail {
        log_lines.push(Line::from(Span::styled(line.clone(), theme::muted())));
    }
    frame.render_widget(Paragraph::new(log_lines), rows[2]);
}

fn draw_composer(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Composer && app.modal.is_none();
    let rule_style = if focused {
        theme::dim()
    } else {
        Style::default().fg(theme::BORDER)
    };
    let title = match app.rail.steer_target() {
        Some(worker) => format!(" steer \u{2192} {worker} "),
        None => String::new(),
    };
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(rule_style)
        .title(Span::styled(title, theme::accent()))
        .padding(Padding::horizontal(1))
        .style(Style::default().bg(theme::SURFACE));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let prompt = "\u{276f} ";
    let text_width = inner.width.saturating_sub(prompt.len() as u16).max(4) as usize;

    if app.input.text.is_empty() {
        let hint = if app.rail.steer_target().is_some() {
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
            frame.set_cursor_position(Position::new(inner.x + prompt.len() as u16, inner.y));
        }
        return;
    }

    let raw: Vec<Line<'static>> = app
        .input
        .text
        .split('\n')
        .map(|line| Line::from(Span::styled(line.to_string(), theme::text())))
        .collect();
    let wrapped = wrap_lines(&raw, text_width);

    let mut rendered: Vec<Line<'static>> = Vec::new();
    for (index, line) in wrapped.iter().enumerate() {
        let mut spans = if index == 0 {
            vec![Span::styled(prompt, theme::bold(theme::accent()))]
        } else {
            vec![Span::styled("  ", theme::dim())]
        };
        spans.extend(line.spans.clone());
        rendered.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(rendered), inner);

    if focused {
        let prefix: String = app.input.text.chars().take(app.input.cursor).collect();
        let prefix_lines: Vec<Line<'static>> = prefix
            .split('\n')
            .map(|line| Line::from(Span::styled(line.to_string(), theme::text())))
            .collect();
        let wrapped_prefix = wrap_lines(&prefix_lines, text_width);
        let row = wrapped_prefix.len().saturating_sub(1);
        let column = wrapped_prefix
            .last()
            .map(|line| width_of(&line.spans.iter().map(|s| s.content.as_ref()).collect::<String>()))
            .unwrap_or(0);
        let x = inner.x + prompt.len() as u16 + column as u16;
        let y = inner.y + row as u16;
        frame.set_cursor_position(Position::new(
            x.min(inner.x + inner.width.saturating_sub(1)),
            y.min(inner.y + inner.height.saturating_sub(1)),
        ));
    }
}

fn draw_palette(frame: &mut Frame, app: &App, composer: Rect) {
    let matches = app.palette_matches();
    if matches.is_empty() {
        return;
    }
    let selected = app.palette.as_ref().map(|p| p.selected).unwrap_or(0);
    let height = (matches.len() as u16 + 2).min(composer.y.saturating_sub(1).max(3));
    let width = composer.width.min(68);
    let area = Rect {
        x: composer.x + 1,
        y: composer.y.saturating_sub(height),
        width: width.saturating_sub(2),
        height,
    };

    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BORDER))
        .style(Style::default().bg(theme::MODAL_BG));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .map(|(index, (name, description))| {
            let active = index == selected;
            let row_style = if active {
                Style::default().bg(theme::RAISED)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    if active { "\u{25b8} " } else { "  " },
                    theme::accent(),
                ),
                Span::styled(
                    format!("{name:<16}"),
                    if active {
                        theme::bold(theme::accent())
                    } else {
                        theme::bold(theme::text())
                    },
                ),
                Span::styled((*description).to_string(), theme::muted()),
            ]))
            .style(row_style)
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

fn draw_file_picker(frame: &mut Frame, app: &App, composer: Rect) {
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

fn draw_model_picker(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    query: &str,
    selected: usize,
) {
    let width = area.width.min(64).max(28);
    let height = area.height.min(18).max(8);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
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

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(2),
        Constraint::Length(1),
    ])
    .split(inner);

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
    frame.render_widget(Paragraph::new(filter_line), rows[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "\u{2500}".repeat(rows[1].width as usize),
            theme::dim(),
        ))),
        rows[1],
    );

    let matches = app.model_picker_matches();
    let list_height = rows[2].height as usize;
    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new("no matching models").style(theme::dim()),
            rows[2],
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
            .map(|(idx, id)| {
                let active = idx == selected;
                let current = *id == app.model;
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
                    spans.push(Span::styled("  \u{2713} active", Style::default().fg(theme::DONE)));
                }
                ListItem::new(Line::from(spans)).style(if active {
                    Style::default().bg(theme::RAISED)
                } else {
                    Style::default()
                })
            })
            .collect();
        frame.render_widget(List::new(items), rows[2]);
    }

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "\u{2191}\u{2193} select \u{00b7} \u{21b5} apply \u{00b7} esc close",
            theme::dim(),
        ))),
        rows[3],
    );
}

fn draw_login_modal(frame: &mut Frame, area: Rect, provider_index: usize, key: &str) {
    let width = area.width.min(60).max(30);
    let height = area.height.min(11).max(8);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .title(Span::styled(" Encrypted Key Vault ", theme::bold(theme::accent())))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut provider_spans = vec![Span::styled("Provider: ", theme::dim())];
    for (idx, name) in LOGIN_PROVIDERS.iter().enumerate() {
        if idx > 0 {
            provider_spans.push(Span::raw("  "));
        }
        if idx == provider_index {
            provider_spans.push(Span::styled(
                format!(" {name} "),
                theme::pill(ratatui::style::Color::Black, theme::ACCENT),
            ));
        } else {
            provider_spans.push(Span::styled((*name).to_string(), theme::muted()));
        }
    }

    let masked = if key.is_empty() {
        Span::styled("paste or type API key\u{2026}", theme::dim())
    } else {
        Span::styled("\u{2022}".repeat(key.chars().count().min(36)), theme::text())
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
        Line::from(Span::styled(
            "tab provider \u{00b7} \u{21b5} save & connect \u{00b7} esc close",
            theme::dim(),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let planning = app.mode == "plan";
    let orch_on = app.orch_summary.is_some();
    let agent_name = if app.agent_name.is_empty() {
        "build"
    } else {
        app.agent_name.as_str()
    };
    let mut spans = vec![Span::styled(" ", theme::dim())];
    if orch_on {
        spans.push(Span::styled("[ORCH] ", theme::bold(theme::muted())));
        spans.push(Span::styled(
            if planning {
                "\u{25b8} Plan"
            } else {
                "\u{25b8} Execute"
            },
            if planning {
                Style::default().fg(theme::PLAN).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::RUNNING).add_modifier(Modifier::BOLD)
            },
        ));
        if agent_name != "build" {
            spans.push(Span::styled(format!(" [{agent_name}]"), theme::accent()));
        }
        if let Some(summary) = &app.orch_summary {
            spans.push(Span::styled(format!("  {summary}"), theme::muted()));
        }
        spans.push(Span::styled("  (tab \u{00b7} shift+tab)", theme::dim()));
    } else {
        spans.push(Span::styled(
            format!("\u{25b8} {agent_name}"),
            theme::bold(theme::accent()),
        ));
        spans.push(Span::styled(" \u{00b7} ", theme::dim()));
        spans.push(Span::styled(
            if planning { "Plan" } else { "Execute" },
            if planning {
                Style::default().fg(theme::PLAN).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::RUNNING).add_modifier(Modifier::BOLD)
            },
        ));
        if !app.model.is_empty() && app.model != "unconfigured" {
            spans.push(Span::styled(format!("  \u{00b7}  {}", app.model), theme::muted()));
        }
        if !app.provider.is_empty() {
            spans.push(Span::styled(format!(" ({})", app.provider), theme::dim()));
        }
        spans.push(Span::styled(
            if app.agents.len() > 1 {
                "  (tab: agent \u{00b7} \u{21e7}tab: mode)"
            } else {
                "  (\u{21e7}tab: plan)"
            },
            theme::dim(),
        ));
    }

    let (right, right_style) = if app.ctrl_c_ticks > 0 {
        (
            "press ctrl+c again to exit  ".to_string(),
            Style::default().fg(theme::PLAN),
        )
    } else if app.focus == Focus::Rail {
        (
            "j/k select \u{00b7} \u{21b5} inspect \u{00b7} s/p/m/v/x \u{00b7} esc back  ".to_string(),
            theme::dim(),
        )
    } else {
        let mut r = String::new();
        if app.scroll > 0 {
            r.push_str(&format!("\u{2191} {} lines \u{00b7} ", app.scroll));
        }
        if let Some(budget) = app.token_budget {
            r.push_str(&format!(
                "{}/{} tok \u{00b7} ",
                format_tokens(app.tokens_used),
                format_tokens(budget)
            ));
        } else if app.tokens_used > 0 {
            r.push_str(&format!("{} tok \u{00b7} ", format_tokens(app.tokens_used)));
        }
        if app.verbose {
            r.push_str("verbose \u{00b7} ");
        }
        r.push_str("ctrl+b swarm \u{00b7} F1 help  ");
        (r, theme::dim())
    };

    let left_width: usize = spans.iter().map(|span| width_of(&span.content)).sum();
    let right_width = width_of(&right);
    if area.width as usize > left_width + right_width {
        spans.push(Span::styled(
            " ".repeat(area.width as usize - left_width - right_width),
            Style::default(),
        ));
        spans.push(Span::styled(right, right_style));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::SURFACE)),
        area,
    );
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let width = area.width.min(72).max(20);
    let height = area.height.min(25).max(8);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::ACCENT))
        .title(Span::styled(" Myriad Shortcuts ", theme::bold(theme::accent())))
        .style(Style::default().bg(theme::MODAL_BG))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut lines = vec![
        Line::from(Span::styled("composer & navigation", theme::bold(theme::muted()))),
        help_row("\u{21b5} / \u{21e7}\u{21b5}", "send \u{00b7} newline"),
        help_row("tab / \u{21e7}tab", "switch agent (A/B) \u{00b7} Plan \u{2194} Execute"),
        help_row("ctrl+m", "switch model (live catalog)"),
        help_row("/login", "encrypted Vault login modal"),
        help_row("@file", "attach workspace file path"),
        help_row("\u{2191} / \u{2193}", "history \u{00b7} popup selection"),
        help_row("wheel / pgup", "scroll transcript"),
        help_row("esc", "interrupt turn \u{00b7} close popup"),
        help_row("ctrl+c (\u{00d7}2)", "clear/cancel \u{00b7} press twice to quit"),
        Line::from(""),
        Line::from(Span::styled("swarm rail", theme::bold(theme::muted()))),
        help_row("ctrl+b / F2", "toggle swarm rail"),
        help_row("tab", "focus rail / composer"),
        help_row("j / k \u{00b7} \u{21b5}", "select task \u{00b7} inspect diff & stream"),
        help_row("s / p / m", "steer \u{00b7} pause/resume \u{00b7} cycle model"),
        help_row("v / x / n", "verify+merge \u{00b7} kill \u{00b7} new task"),
        Line::from(""),
        Line::from(Span::styled("view", theme::bold(theme::muted()))),
        help_row("ctrl+o / F1", "verbose diffs \u{00b7} this help"),
    ];
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "press esc to close",
        theme::dim(),
    )));

    let width = inner.width as usize;
    frame.render_widget(
        Paragraph::new(Text::from(wrap_lines(&lines, width))).alignment(Alignment::Left),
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
    fn welcome_state_lists_the_workspace_and_commands() {
        let app = App::new("/workspace/myriad", "deepseek-chat");
        let text = buffer_text(&app, 96, 24);
        assert!(text.contains("Myriad"), "{text}");
        assert!(text.contains("/workspace/myriad"), "{text}");
        assert!(text.contains("/plan <goal>"), "{text}");
        assert!(text.contains("ask anything"), "{text}");
    }

    #[test]
    fn renders_streamed_items_and_tool_diffs() {
        let mut app = App::new("/ws", "m");
        app.push_item(Item::User {
            text: "fix the parser".into(),
        });
        app.push_item(Item::Tool {
            id: "c1".into(),
            name: "Edit".into(),
            summary: "Edit(src/lib.rs) +1 \u{2212}1".into(),
            state: ToolState::Ok,
            preview: "Edited src/lib.rs".into(),
            diff: Some("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n-old\n+new\n".into()),
        });
        app.push_item(Item::Assistant {
            text: "## Done\n\nFixed it.".into(),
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
        app.set_model_catalog(vec!["deepseek-chat".into(), "claude-sonnet-4-5".into()]);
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
}
