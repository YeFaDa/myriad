//! Rendering of [`App`] with ratatui.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, List, ListItem, Paragraph};

use crate::app::App;

/// Draw the whole TUI.
pub fn draw(frame: &mut Frame, app: &App) {
    let areas = Layout::vertical([Constraint::Min(3), Constraint::Length(3)]).split(frame.area());
    let columns = Layout::horizontal([Constraint::Length(36), Constraint::Min(10)]).split(areas[0]);
    let left = Layout::vertical([Constraint::Min(8), Constraint::Min(6)]).split(columns[0]);
    let right = Layout::vertical([
        Constraint::Length(6),
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Min(3),
    ])
    .split(columns[1]);

    let workers: Vec<ListItem> = app
        .workers
        .iter()
        .enumerate()
        .map(|(index, worker)| {
            let marker = if index == app.selected { ">" } else { " " };
            let style = if index == app.selected {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(format!(
                "{marker} {} [{}]{} {} tok",
                worker.id,
                worker.status.label(),
                if worker.paused { " PAUSED" } else { "" },
                worker.tokens
            )))
            .style(style)
        })
        .collect();
    frame.render_widget(
        List::new(workers).block(Block::bordered().title("Workers")),
        left[0],
    );

    let board = app
        .board
        .iter()
        .rev()
        .take(6)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    frame.render_widget(
        Paragraph::new(board).block(Block::bordered().title("Swarm Board")),
        left[1],
    );

    let detail = match app.selected_worker() {
        Some(worker) => format!(
            "id: {}\nstatus: {}{}\nmodel: {}\ntokens: {}",
            worker.id,
            worker.status.label(),
            if worker.paused { " (paused)" } else { "" },
            worker.model,
            worker.tokens
        ),
        None => "no workers yet".to_string(),
    };
    frame.render_widget(
        Paragraph::new(detail).block(Block::bordered().title("Worker")),
        right[0],
    );

    let gauge = ratatui::widgets::Gauge::default()
        .ratio(app.budget_ratio())
        .label(app.budget_label())
        .gauge_style(Style::default().fg(if app.budget_ratio() > 0.9 {
            ratatui::style::Color::Red
        } else {
            ratatui::style::Color::Green
        }));
    frame.render_widget(
        gauge.block(Block::bordered().title("Token Budget")),
        right[1],
    );

    let stream = app
        .worker_log
        .iter()
        .rev()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    frame.render_widget(
        Paragraph::new(stream).block(Block::bordered().title("Worker Stream")),
        right[2],
    );

    frame.render_widget(
        Paragraph::new(crate::diff::highlight_diff(&app.diff))
            .block(Block::bordered().title("Diff")),
        right[3],
    );

    frame.render_widget(
        Paragraph::new(format!("\u{276f} {}", app.input)).block(
            Block::bordered()
                .title("Input | Enter submit | F2 steer | F3 pause/resume | F4 model | Esc quit"),
        ),
        areas[1],
    );
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::{WorkerStatus, WorkerView};

    fn buffer_text(app: &App) -> String {
        let backend = TestBackend::new(80, 20);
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
    fn shows_workers_details_and_input() {
        let mut app = App::new();
        app.upsert_worker(WorkerView {
            status: WorkerStatus::Running,
            tokens: 42,
            last_message: "editing src/lib.rs".into(),
            ..WorkerView::new("worker-a", "deepseek-chat")
        });
        app.push_board("verify.merged a");
        app.set_budget(100);
        app.tokens_used = 40;
        app.worker_log.push("streamed line".into());
        app.input = "steer a".into();
        let text = buffer_text(&app);
        assert!(text.contains("Workers"), "{text}");
        assert!(text.contains("worker-a [running] 42 tok"), "{text}");
        assert!(text.contains("deepseek-chat"), "{text}");
        assert!(text.contains("verify.merged a"), "{text}");
        assert!(text.contains("Token Budget"), "{text}");
        assert!(text.contains("40 / 100 tokens"), "{text}");
        assert!(text.contains("streamed line"), "{text}");
        assert!(text.contains("steer a"), "{text}");
    }
}
