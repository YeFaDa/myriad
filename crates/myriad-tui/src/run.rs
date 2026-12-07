//! Crossterm event loop around the app and renderer.

use std::io;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::app::{App, UiKey};
use crate::render;

/// Run the TUI until the user quits.
pub fn run(mut app: App) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = loop {
        if let Err(error) = terminal.draw(|frame| render::draw(frame, &app)) {
            break Err(error);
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
                    _ => None,
                };
                if let Some(key) = mapped
                    && let Some(submitted) = app.handle_key(key)
                {
                    app.push_board(format!("submitted: {submitted}"));
                }
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
        if app.should_quit {
            break Ok(());
        }
    };
    ratatui::restore();
    result
}
