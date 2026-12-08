//! `myriadd`: Myriad daemon (Unix socket JSON-RPC + SQLite state).

mod rpc;
mod sessions;
mod store;

use std::sync::Arc;

use myriad_core::stream::TurnEvent;
use rpc::DaemonState;
use serde_json::{Value, json};
use store::Store;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let socket = myriad_core::config::Config::default_socket_path();
    let database = myriad_core::config::Config::default_db_path();

    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // A crashed daemon leaves a stale socket behind; bind would fail.
    if socket.exists() {
        std::fs::remove_file(&socket)?;
    }
    let mut cli_workspace = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--workspace" || arg == "-w" {
            cli_workspace = args.next().map(std::path::PathBuf::from);
        }
    }
    let repo = cli_workspace
        .or_else(|| std::env::var("MYRIAD_WORKSPACE").ok().map(std::path::PathBuf::from))
        .or_else(|| std::env::var("MYRIAD_REPO").ok().map(std::path::PathBuf::from))
        .unwrap_or(std::env::current_dir()?);
    let db_str = database.to_string_lossy().into_owned();
    let state = Arc::new(DaemonState::new(Store::open(&db_str)?, &repo)?);
    let listener = UnixListener::bind(&socket)?;
    let shutdown = state.shutdown_notify();
    eprintln!(
        "myriadd {} agent daemon listening on {} (workspace: {}, db: {db_str})",
        env!("CARGO_PKG_VERSION"),
        socket.display(),
        repo.display(),
    );

    loop {
        tokio::select! {
            _ = shutdown.notified() => {
                eprintln!("myriadd shutting down cleanly");
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(error) = serve(stream, state).await {
                        eprintln!("connection error: {error}");
                    }
                });
            }
        }
    }
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

async fn serve(stream: UnixStream, state: Arc<DaemonState>) -> anyhow::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(req) = serde_json::from_str::<Value>(&line)
            && req.get("method").and_then(Value::as_str) == Some("session.subscribe")
        {
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let sid = params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let since = params.get("since").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some((backlog, mut rx, busy)) = state.session_manager().subscribe(&sid, since).await {
                let ack = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "subscribed": true, "session_id": sid, "busy": busy }
                });
                writer.write_all(ack.to_string().as_bytes()).await?;
                writer.write_all(b"\n").await?;

                let mut last_seq: Option<usize> = None;
                let mut finished = false;
                for (seq, ev) in backlog {
                    last_seq = Some(seq);
                    finished = matches!(ev, TurnEvent::Done { .. } | TurnEvent::Error { .. });
                    let frame = json!({
                        "jsonrpc": "2.0",
                        "method": "session.event",
                        "params": { "session_id": sid, "seq": seq, "event": ev }
                    });
                    writer.write_all(frame.to_string().as_bytes()).await?;
                    writer.write_all(b"\n").await?;
                }
                writer.flush().await?;

                if !finished && busy {
                    while let Ok((seq, ev)) = rx.recv().await {
                        if last_seq.is_some_and(|prev| seq <= prev) {
                            continue;
                        }
                        last_seq = Some(seq);
                        let done = matches!(ev, TurnEvent::Done { .. } | TurnEvent::Error { .. });
                        let frame = json!({
                            "jsonrpc": "2.0",
                            "method": "session.event",
                            "params": { "session_id": sid, "seq": seq, "event": ev }
                        });
                        writer.write_all(frame.to_string().as_bytes()).await?;
                        writer.write_all(b"\n").await?;
                        writer.flush().await?;
                        if done {
                            break;
                        }
                    }
                }
            } else {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32004, "message": format!("no active session `{sid}`") }
                });
                writer.write_all(err.to_string().as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
            }
            continue;
        }

        if let Some(response) = state.handle_line_async(&line).await {
            writer.write_all(response.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    Ok(())
}
