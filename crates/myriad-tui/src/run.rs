//! Crossterm event loop: live board polling plus hotkey dispatch.

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::app::{App, AppAction, UiKey};
use crate::client::DaemonClient;
use crate::render;

/// Run the TUI until the user quits. `client` enables live board streaming.
pub fn run(mut app: App, mut client: Option<DaemonClient>) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = loop {
        if let Err(error) = terminal.draw(|frame| render::draw(frame, &app)) {
            break Err(error);
        }

        if let Some(daemon) = client.as_mut() {
            let mut disconnected = false;
            match daemon.board_delta(app.board_cursor) {
                Ok(events) => {
                    for event in events {
                        app.ingest_board_event(&event);
                    }
                }
                Err(error) => {
                    app.push_board(format!("daemon disconnected: {error}"));
                    disconnected = true;
                }
            }
            if !disconnected
                && let Some(worker) = app.selected_worker().map(|worker| worker.id.clone())
            {
                if let Ok(update) = daemon.worker_log(&worker, app.log_cursor) {
                    app.ingest_worker_log(update);
                }
                if let Ok(diff) = daemon.worker_diff(&worker) {
                    app.diff = diff;
                }
            }
            if disconnected {
                client = None;
            }
        }

        if app.should_quit {
            break Ok(());
        }

        match event::poll(Duration::from_millis(50)) {
            Ok(false) => continue,
            Err(error) => break Err(error),
            Ok(true) => {}
        }
        match event::read() {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                let mapped = match key.code {
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        Some(UiKey::CtrlC)
                    }
                    KeyCode::Char(c) => Some(UiKey::Char(c)),
                    KeyCode::Enter => Some(UiKey::Enter),
                    KeyCode::Backspace => Some(UiKey::Backspace),
                    KeyCode::Esc => Some(UiKey::Esc),
                    KeyCode::Up => Some(UiKey::Up),
                    KeyCode::Down => Some(UiKey::Down),
                    KeyCode::F(2) => Some(UiKey::F2),
                    KeyCode::F(3) => Some(UiKey::F3),
                    KeyCode::F(4) => Some(UiKey::F4),
                    _ => None,
                };
                if let Some(key) = mapped
                    && let Some(action) = app.handle_key(key)
                {
                    dispatch(&mut app, client.as_mut(), action);
                }
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    ratatui::restore();
    result
}

fn dispatch(app: &mut App, client: Option<&mut DaemonClient>, action: AppAction) {
    match action {
        AppAction::Submit(line) => {
            if let Some(client) = client {
                let id = format!("task-{}", app.board.len() + 1);
                match client.submit_task(&id, &line) {
                    Ok(created) => app.push_board(format!("submitted task `{created}`: {line}")),
                    Err(error) => app.push_board(format!("submit error: {error}")),
                }
            } else {
                app.push_board(format!("submitted (offline): {line}"));
            }
        }
        AppAction::Steer {
            worker,
            instruction,
        } => {
            app.push_board(format!("steer {worker}: {instruction}"));
            if let Some(client) = client {
                match client.steer(&worker, &instruction) {
                    Ok(true) => app.push_board(format!("steer delivered to {worker}")),
                    Ok(false) => {
                        app.push_board(format!("steer not delivered (no worker {worker})"))
                    }
                    Err(error) => app.push_board(format!("steer error: {error}")),
                }
            }
        }
        AppAction::Pause { worker } => {
            if let Some(client) = client {
                match client.pause(&worker) {
                    Ok(true) => app.push_board(format!("paused {worker}")),
                    Ok(false) => app.push_board(format!("pause failed: no worker {worker}")),
                    Err(error) => app.push_board(format!("pause error: {error}")),
                }
            }
        }
        AppAction::Resume { worker } => {
            if let Some(client) = client {
                match client.resume(&worker) {
                    Ok(true) => app.push_board(format!("resumed {worker}")),
                    Ok(false) => app.push_board(format!("resume failed: no worker {worker}")),
                    Err(error) => app.push_board(format!("resume error: {error}")),
                }
            }
        }
        AppAction::SwitchModel { worker, model } => {
            if let Some(client) = client {
                match client.set_model(&worker, &model) {
                    Ok(true) => app.push_board(format!("model {worker} -> {model}")),
                    Ok(false) => app.push_board(format!("model switch failed for {worker}")),
                    Err(error) => app.push_board(format!("model switch error: {error}")),
                }
            }
        }
    }
}
