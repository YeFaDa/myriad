//! Crossterm event loop: keyboard, session events and daemon polling.

use std::io;
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use tokio::sync::mpsc::Sender;
use tokio::sync::watch;

use crate::app::{App, Effect, Item, Modal, NoticeLevel, ScrollZone, UiEvent, UiKey};
use crate::client::DaemonClient;
use crate::render::{self, HitMap};

/// Command sent from the TUI to the session driver.
///
/// Model selections travel as separate fields; they are never re-encoded as
/// a `model:effort` string, so no information can be lost on the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    /// Raw input line (chat prompt or slash command).
    Line(String),
    /// Structured model selection; `role` is `None` for the active slot.
    Model {
        role: Option<String>,
        model: String,
        effort: Option<String>,
    },
}

/// Channel pair connecting the TUI to the async session driver.
pub struct Session {
    /// Lines submitted by the user (chat turns and slash commands).
    pub commands: Sender<SessionCommand>,
    /// Events produced by the driver while a turn runs.
    pub events: std::sync::mpsc::Receiver<UiEvent>,
    /// Monotonic cancellation signal incremented on `Effect::Cancel`.
    pub cancel: watch::Sender<u64>,
}

/// Daemon polling cadence, in event-loop iterations (~60 ms each).
const POLL_EVERY: u32 = 4;

/// Run the TUI until the user quits.
pub fn run(mut app: App, mut client: Option<DaemonClient>, session: Session) -> io::Result<()> {
    if let Some(daemon) = client.as_mut()
        && let Ok(tasks) = daemon.tasks()
    {
        app.seed_tasks(&tasks);
    }
    app.load_workspace_files();

    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(
        io::stdout(),
        event::EnableBracketedPaste,
        event::EnableMouseCapture
    );
    let mut iterations = 0u32;
    let mut hits = HitMap::default();

    let result = loop {
        while let Ok(event) = session.events.try_recv() {
            app.ingest(event);
        }

        if let Err(error) = terminal.draw(|frame| render::draw_with_hits(frame, &app, &mut hits)) {
            break Err(error);
        }

        app.scroll = hits.transcript_scroll;
        iterations += 1;
        if iterations % POLL_EVERY == 0
            && let Some(daemon) = client.as_mut()
            && !poll_daemon(&mut app, daemon)
        {
            app.push_notice(
                NoticeLevel::Warn,
                "daemon disconnected \u{2014} the swarm rail is offline",
            );
            client = None;
        }

        if app.should_quit {
            break Ok(());
        }

        match event::poll(Duration::from_millis(60)) {
            Ok(true) => {}
            Ok(false) => {
                app.tick();
                continue;
            }
            Err(error) => break Err(error),
        }

        match event::read() {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                if let Some(mapped) = map_key(key)
                    && let Some(effect) = app.handle_key(mapped)
                    && !dispatch(&mut app, client.as_mut(), &session, effect)
                {
                    break Ok(());
                }
            }
            Ok(Event::Mouse(mouse)) => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    let handled_zone = if app.modal.is_none()
                        && app.palette.is_none()
                        && app.file_picker.is_none()
                    {
                        match hits.scroll_zone(mouse.column, mouse.row) {
                            Some(ScrollZone::RailBoard) => {
                                app.rail.scroll_board(2);
                                true
                            }
                            Some(ScrollZone::RailStream) => {
                                app.rail.scroll_log(2);
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if !handled_zone
                        && let Some(effect) = app.handle_key(UiKey::ScrollUp)
                        && !dispatch(&mut app, client.as_mut(), &session, effect)
                    {
                        break Ok(());
                    }
                }
                MouseEventKind::ScrollDown => {
                    let handled_zone = if app.modal.is_none()
                        && app.palette.is_none()
                        && app.file_picker.is_none()
                    {
                        match hits.scroll_zone(mouse.column, mouse.row) {
                            Some(ScrollZone::RailBoard) => {
                                app.rail.scroll_board(-2);
                                true
                            }
                            Some(ScrollZone::RailStream) => {
                                app.rail.scroll_log(-2);
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if !handled_zone
                        && let Some(effect) = app.handle_key(UiKey::ScrollDown)
                        && !dispatch(&mut app, client.as_mut(), &session, effect)
                    {
                        break Ok(());
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(action) = hits.hit(mouse.column, mouse.row)
                        && let Some(effect) = app.handle_hit(action)
                        && !dispatch(&mut app, client.as_mut(), &session, effect)
                    {
                        break Ok(());
                    }
                }
                _ => {}
            },
            Ok(Event::Paste(text)) => {
                app.cancel_deadline = None;
                let cleaned = text.replace(['\r', '\n'], "");
                // Model-picker pastes reconcile the effort highlight (see App);
                // every other surface keeps its plain append behavior.
                if !app.paste_into_picker(&cleaned) {
                    match &mut app.modal {
                        Some(Modal::Login { key, .. }) => key.push_str(&cleaned),
                        Some(Modal::ModelPicker { .. }) => unreachable!("handled above"),
                        Some(Modal::SessionPicker { query, selected })
                        | Some(Modal::TurnPicker {
                            query, selected, ..
                        }) => {
                            query.push_str(&cleaned);
                            *selected = 0;
                        }
                        Some(Modal::MessageActions { .. } | Modal::RoutePicker { .. }) => {}
                        None => {
                            app.input.insert(&text);
                            app.refresh_palette();
                        }
                    }
                }
            }
            Ok(Event::Resize(_, _)) => {
                let _ = terminal.autoresize();
                let _ = terminal.clear();
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
        app.tick();
    };

    let _ = crossterm::execute!(
        io::stdout(),
        event::DisableMouseCapture,
        event::DisableBracketedPaste
    );
    ratatui::restore();
    result
}

fn map_key(key: KeyEvent) -> Option<UiKey> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    Some(match key.code {
        KeyCode::Char('c') if ctrl => UiKey::CtrlC,
        KeyCode::Char('b') if ctrl => UiKey::CtrlB,
        KeyCode::Char('d') if ctrl => UiKey::CtrlD,
        KeyCode::Char('f') if ctrl => UiKey::CtrlF,
        KeyCode::Char('m') if ctrl => UiKey::CtrlM,
        KeyCode::Char('n') if ctrl => UiKey::CtrlN,
        KeyCode::Char('o') if ctrl => UiKey::CtrlO,
        KeyCode::Char('r') if ctrl => UiKey::CtrlR,
        KeyCode::Char('u') if ctrl => UiKey::CtrlU,
        KeyCode::Char('w') if ctrl => UiKey::CtrlW,
        KeyCode::Char('j') if ctrl => UiKey::ShiftEnter,
        KeyCode::Char(_) if ctrl => return None,
        KeyCode::Char(ch) => UiKey::Char(ch),
        KeyCode::Enter if shift || key.modifiers.contains(KeyModifiers::ALT) => UiKey::ShiftEnter,
        KeyCode::Enter => UiKey::Enter,
        KeyCode::Backspace => UiKey::Backspace,
        KeyCode::Delete => UiKey::Delete,
        KeyCode::Left => UiKey::Left,
        KeyCode::Right => UiKey::Right,
        KeyCode::Up => UiKey::Up,
        KeyCode::Down => UiKey::Down,
        KeyCode::Home => UiKey::Home,
        KeyCode::End if ctrl => UiKey::CtrlEnd,
        KeyCode::End => UiKey::End,
        KeyCode::Tab => UiKey::Tab,
        KeyCode::BackTab => UiKey::BackTab,
        KeyCode::Esc => UiKey::Esc,
        KeyCode::PageUp => UiKey::PageUp,
        KeyCode::PageDown => UiKey::PageDown,
        KeyCode::F(1) => UiKey::F1,
        KeyCode::F(2) => UiKey::F2,
        KeyCode::F(3) => UiKey::F3,
        KeyCode::F(4) => UiKey::F4,
        _ => return None,
    })
}

/// Apply one UI effect. Returns `false` when the loop must stop.
fn dispatch(
    app: &mut App,
    client: Option<&mut DaemonClient>,
    session: &Session,
    effect: Effect,
) -> bool {
    let commands = &session.commands;
    match effect {
        Effect::Quit => return false,
        Effect::Cancel => {
            // No optimistic busy clear: the driver emits a terminal
            // Done/Error/Status that clears it.
            let next = session.cancel.borrow().wrapping_add(1);
            let _ = session.cancel.send(next);
        }
        Effect::ToggleMode => {
            if commands
                .try_send(SessionCommand::Line("/mode toggle".into()))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::CycleAgent => {
            if commands
                .try_send(SessionCommand::Line("/agent --next".into()))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::SelectModel { model, effort } => {
            if commands
                .try_send(SessionCommand::Model {
                    role: None,
                    model,
                    effort,
                })
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::SelectOrchModel {
            role,
            model,
            effort,
        } => {
            if commands
                .try_send(SessionCommand::Model {
                    role: Some(role),
                    model,
                    effort,
                })
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::Login { provider, key } => {
            if commands
                .try_send(SessionCommand::Line(format!("/login {provider} {key}")))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::RequestModels => {
            let _ = commands.try_send(SessionCommand::Line("/models --silent".into()));
        }
        Effect::RequestSessions => {
            let _ = commands.try_send(SessionCommand::Line("/sessions --silent".into()));
        }
        Effect::ResumeSession(id) => {
            if commands
                .try_send(SessionCommand::Line(format!("/resume {id}")))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::NewSession => {
            if commands
                .try_send(SessionCommand::Line("/new".into()))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::DeleteSession(id) => {
            if commands
                .try_send(SessionCommand::Line(format!("/session-delete {id}")))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::RequestTurns(mode) => {
            let cmd = match mode {
                crate::TurnPickerMode::Fork => "/turns --fork",
                crate::TurnPickerMode::Revert => "/turns --revert",
            };
            let _ = commands.try_send(SessionCommand::Line(cmd.into()));
        }
        Effect::ForkClone(node_id) => {
            let cmd = match node_id {
                Some(id) => format!("/fork --node {id}"),
                None => "/fork --current".into(),
            };
            if commands.try_send(SessionCommand::Line(cmd)).is_err() {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::RetryInFork(id) => {
            if commands
                .try_send(SessionCommand::Line(format!("/fork --before {id}")))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::RevertTo(node_id) => {
            if commands
                .try_send(SessionCommand::Line(format!("/revert --node {node_id}")))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::Unrevert => {
            if commands
                .try_send(SessionCommand::Line("/unrevert".into()))
                .is_err()
            {
                app.push_notice(NoticeLevel::Error, "session driver is gone");
            }
        }
        Effect::Submit(line) => {
            let (override_key, goal) = match myriad_core::routing::command(&line) {
                Ok(parsed) => parsed,
                Err(err) => {
                    app.input.insert(&line);
                    app.push_notice(NoticeLevel::Warn, err.to_string());
                    return true;
                }
            };
            let routed = override_key.is_some();
            let child = app
                .viewing_subagent
                .as_ref()
                .filter(|_| !line.trim_start().starts_with('/'));
            let choice = app
                .next_route
                .and_then(|i| myriad_core::routing::CHOICES.get(i));
            let command = match (child, choice) {
                (Some((id, _)), _) => format!("/subagent {id} {line}"),
                (None, Some((key, _, _))) if !line.trim_start().starts_with('/') => {
                    format!("/route {key} {line}")
                }
                _ => line.clone(),
            };
            let Ok(permit) = commands.try_reserve() else {
                app.input.insert(&line);
                app.push_notice(NoticeLevel::Error, "session unavailable; message not sent");
                return true;
            };
            if app.busy && child.is_none() && (routed || !line.trim_start().starts_with('/')) {
                let next = session.cancel.borrow().wrapping_add(1);
                let _ = session.cancel.send(next);
            }
            if routed || !line.trim_start().starts_with('/') || line.starts_with("/plan ") {
                if child.is_none() {
                    app.next_route = None;
                }
                app.route = None;
                let text = if routed { goal.to_owned() } else { line };
                app.push_item(Item::User { text });
                app.busy = true;
            }
            permit.send(SessionCommand::Line(command));
        }
        Effect::SwarmTask(title) => match client {
            Some(daemon) => {
                let id = format!("t{}", app.rail.workers.len() + 1);
                match daemon.submit_task(&id, &title) {
                    Ok(created) => {
                        app.push_notice(NoticeLevel::Info, format!("queued `{created}`: {title}"))
                    }
                    Err(error) => {
                        app.push_notice(NoticeLevel::Error, format!("swarm submit failed: {error}"))
                    }
                }
            }
            None => app.push_notice(
                NoticeLevel::Warn,
                "myriadd is not running \u{2014} start it to use the swarm",
            ),
        },
        Effect::Steer {
            worker,
            instruction,
        } => {
            app.push_notice(
                NoticeLevel::Info,
                format!("steer \u{2192} {worker}: {instruction}"),
            );
            if let Some(daemon) = client {
                match daemon.steer(&worker, &instruction) {
                    Ok(true) => {}
                    Ok(false) => app.push_notice(
                        NoticeLevel::Warn,
                        format!("no running worker for `{worker}`"),
                    ),
                    Err(error) => {
                        app.push_notice(NoticeLevel::Error, format!("steer failed: {error}"))
                    }
                }
            }
        }
        Effect::Pause { worker } => toggle_worker(app, client, worker, true),
        Effect::Resume { worker } => toggle_worker(app, client, worker, false),
        Effect::SwitchModel { worker, model } => {
            if let Some(daemon) = client {
                match daemon.set_model(&worker, &model) {
                    Ok(true) => app.push_notice(
                        NoticeLevel::Info,
                        format!("{worker} model \u{2192} {model}"),
                    ),
                    Ok(false) => app.push_notice(
                        NoticeLevel::Warn,
                        format!("no running worker for `{worker}`"),
                    ),
                    Err(error) => app.push_notice(NoticeLevel::Error, format!("{error}")),
                }
            }
        }
        Effect::Verify { worker } => {
            if let Some(daemon) = client {
                match daemon.verify(&worker) {
                    Ok(passed) => {
                        let level = if passed {
                            NoticeLevel::Info
                        } else {
                            NoticeLevel::Warn
                        };
                        app.push_notice(
                            level,
                            format!(
                                "verify {worker}: {}",
                                if passed {
                                    "passed and merged"
                                } else {
                                    "failed"
                                }
                            ),
                        );
                        if let Ok(diff) = daemon.worker_diff(&worker) {
                            app.rail.diff = diff;
                        }
                    }
                    Err(error) => {
                        app.push_notice(NoticeLevel::Error, format!("verify failed: {error}"))
                    }
                }
            }
        }
        Effect::Kill { worker } => {
            if let Some(daemon) = client {
                match daemon.kill(&worker) {
                    Ok(()) => {
                        app.push_notice(NoticeLevel::Warn, format!("kill requested for {worker}"))
                    }
                    Err(error) => {
                        app.push_notice(NoticeLevel::Error, format!("kill failed: {error}"))
                    }
                }
            }
        }
    }
    true
}

/// Pause or resume one worker and report the outcome in the transcript.
fn toggle_worker(app: &mut App, client: Option<&mut DaemonClient>, worker: String, pausing: bool) {
    let Some(daemon) = client else {
        return;
    };
    let outcome = if pausing {
        daemon.pause(&worker)
    } else {
        daemon.resume(&worker)
    };
    match outcome {
        Ok(true) => app.push_notice(
            NoticeLevel::Info,
            format!("{} {worker}", if pausing { "paused" } else { "resumed" }),
        ),
        Ok(false) => app.push_notice(
            NoticeLevel::Warn,
            format!("no running worker for `{worker}`"),
        ),
        Err(error) => app.push_notice(NoticeLevel::Error, format!("{error}")),
    }
}

/// Pull incremental swarm state from `myriadd`. Returns `false` when the
/// connection is gone so the runner can drop it.
fn poll_daemon(app: &mut App, daemon: &mut DaemonClient) -> bool {
    if !app.session_id.is_empty()
        && let Ok(Some(snap)) = daemon.session_swarm(&app.session_id)
        && (!snap.workers.is_empty() || !snap.board.is_empty())
    {
        app.rail.ingest_snapshot(snap);
    }
    match daemon.board_delta(app.rail.board_cursor) {
        Ok(events) => {
            for event in &events {
                app.rail.ingest_board_event(event);
            }
        }
        Err(_) => return false,
    }

    if !app.rail.visible {
        return true;
    }
    let Some(worker) = app.rail.selected_worker().map(|worker| worker.id.clone()) else {
        return true;
    };
    if let Ok(update) = daemon.worker_log(&worker, app.rail.log_cursor) {
        app.rail
            .ingest_log(update.lines, update.cursor, &update.model, update.paused);
    }
    if app.rail.inspector
        && let Ok(diff) = daemon.worker_diff(&worker)
    {
        app.rail.diff = diff;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_follow_up_targets_its_id_without_rewriting_history_or_slash_commands() {
        let mut app = App::new("/tmp", "model");
        app.viewing_subagent = Some(("sub-2".into(), "parent".into()));
        let (commands, mut rx) = tokio::sync::mpsc::channel(2);
        let (_, events) = std::sync::mpsc::channel();
        let (cancel, cancel_rx) = watch::channel(0u64);
        let session = Session {
            commands,
            events,
            cancel,
        };
        for text in ["follow up\nplease", "/back"] {
            app.input.insert(text);
            let effect = app.handle_key(UiKey::Enter).unwrap();
            dispatch(&mut app, None, &session, effect);
        }
        assert_eq!(
            rx.try_recv().unwrap(),
            SessionCommand::Line("/subagent sub-2 follow up\nplease".into())
        );
        assert_eq!(rx.try_recv().unwrap(), SessionCommand::Line("/back".into()));
        assert_eq!(
            app.items,
            vec![Item::User {
                text: "follow up\nplease".into()
            }]
        );
        assert_eq!(app.history, ["follow up\nplease", "/back"]);
        assert_eq!(*cancel_rx.borrow(), 0);
    }

    #[tokio::test]
    async fn submitting_while_busy_interrupts_before_queueing_next_turn() {
        let mut app = App::new("/tmp", "model");
        app.busy = true;
        let (command_tx, mut command_rx) = tokio::sync::mpsc::channel(4);
        let (_event_tx, event_rx) = std::sync::mpsc::channel();
        let (cancel_tx, cancel_rx) = watch::channel(0u64);
        let session = Session {
            commands: command_tx,
            events: event_rx,
            cancel: cancel_tx,
        };

        assert!(dispatch(
            &mut app,
            None,
            &session,
            Effect::Submit("replace the current direction".into()),
        ));
        assert_eq!(*cancel_rx.borrow(), 1);
        assert!(matches!(
            command_rx.recv().await,
            Some(SessionCommand::Line(line)) if line == "replace the current direction"
        ));
        assert!(matches!(
            app.items.last(),
            Some(Item::User { text }) if text == "replace the current direction"
        ));
    }
}
