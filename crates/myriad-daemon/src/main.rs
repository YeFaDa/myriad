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
use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};

/// Maximum accepted request-line size (1 MiB, excluding the newline).
const MAX_LINE_BYTES: usize = 1024 * 1024;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let socket = myriad_core::config::Config::default_socket_path();
    let database = myriad_core::config::Config::default_db_path();

    if let Some(parent) = socket.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // A crashed daemon leaves a stale socket behind; bind would fail.
    // But a *live* daemon's socket must never be stolen: probe first and
    // refuse to start when something answers (two daemons would share one
    // SQLite store and silently split-brain the RPC surface).
    if socket.exists() {
        match UnixStream::connect(&socket).await {
            Ok(_) => anyhow::bail!(
                "another myriadd instance is already listening on {}",
                socket.display()
            ),
            Err(_) => {
                std::fs::remove_file(&socket)?;
            }
        }
    }
    let mut cli_workspace = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--workspace" || arg == "-w" {
            cli_workspace = args.next().map(std::path::PathBuf::from);
        }
    }
    let repo = cli_workspace
        .or_else(|| {
            std::env::var("MYRIAD_WORKSPACE")
                .ok()
                .map(std::path::PathBuf::from)
        })
        .or_else(|| {
            std::env::var("MYRIAD_REPO")
                .ok()
                .map(std::path::PathBuf::from)
        })
        .unwrap_or(std::env::current_dir()?);
    let repo = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|home| {
            home.canonicalize().unwrap_or_else(|_| home.clone())
                == repo.canonicalize().unwrap_or_else(|_| repo.clone())
        })
        .map(|_| myriad_core::session::ephemeral_workspace())
        .unwrap_or(repo);
    let db_str = database.to_string_lossy().into_owned();
    let state = Arc::new(DaemonState::new(Store::open(&db_str)?, &repo)?);
    let listener = UnixListener::bind(&socket)?;
    #[cfg(unix)]
    let socket_identity = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        std::fs::metadata(&socket)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    };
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
    // Only unlink the socket if it is still the one we bound — a second
    // instance (or a stale-file cleanup) may have replaced it meanwhile.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let still_ours = socket_identity.is_some_and(|identity| {
            std::fs::metadata(&socket)
                .map(|meta| (meta.dev(), meta.ino()) == identity)
                .unwrap_or(false)
        });
        if still_ours {
            let _ = std::fs::remove_file(&socket);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::remove_file(&socket);
    }
    Ok(())
}

enum CappedLine {
    Line(String),
    TooLong,
}

/// Read one newline-terminated line with a hard cap: bytes past the cap are
/// consumed and discarded until the newline, then `TooLong` is returned.
async fn read_line_capped(
    reader: &mut BufReader<OwnedReadHalf>,
) -> anyhow::Result<Option<CappedLine>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut overflow = false;
    loop {
        let (chunk, has_newline, at_eof) = {
            let avail = reader.fill_buf().await?;
            if avail.is_empty() {
                (Vec::new(), false, true)
            } else if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                (avail[..pos].to_vec(), true, false)
            } else {
                (avail.to_vec(), false, false)
            }
        };
        if at_eof {
            return Ok(if overflow {
                Some(CappedLine::TooLong)
            } else if buf.is_empty() {
                None
            } else {
                Some(CappedLine::Line(String::from_utf8_lossy(&buf).into_owned()))
            });
        }
        let segment_len = chunk.len() + usize::from(has_newline);
        reader.consume(segment_len);
        if !overflow {
            if buf.len() + chunk.len() > MAX_LINE_BYTES {
                overflow = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk);
            }
        }
        if has_newline {
            return Ok(Some(if overflow {
                CappedLine::TooLong
            } else {
                CappedLine::Line(String::from_utf8_lossy(&buf).into_owned())
            }));
        }
    }
}

async fn serve(stream: UnixStream, state: Arc<DaemonState>) -> anyhow::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    loop {
        let Some(capped) = read_line_capped(&mut reader).await? else {
            break;
        };
        let line = match capped {
            CappedLine::TooLong => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "parse error: line exceeds 1 MiB limit" }
                });
                writer.write_all(err.to_string().as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
                continue;
            }
            CappedLine::Line(line) => line,
        };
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
                .trim()
                .to_string();
            let since = params.get("since").and_then(Value::as_u64).unwrap_or(0) as usize;
            let workspace = params.get("workspace").and_then(Value::as_str);
            if let Some((backlog, mut rx, busy)) = state
                .session_manager()
                .subscribe(&sid, since, workspace)
                .await
            {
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

                if !finished {
                    let mut busy_now = busy;
                    loop {
                        match rx.try_recv() {
                            Ok((seq, ev)) => {
                                if last_seq.is_some_and(|prev| seq <= prev) {
                                    continue;
                                }
                                last_seq = Some(seq);
                                finished =
                                    matches!(ev, TurnEvent::Done { .. } | TurnEvent::Error { .. });
                                let frame = json!({
                                    "jsonrpc": "2.0",
                                    "method": "session.event",
                                    "params": { "session_id": sid, "seq": seq, "event": ev }
                                });
                                writer.write_all(frame.to_string().as_bytes()).await?;
                                writer.write_all(b"\n").await?;
                                writer.flush().await?;
                                if finished {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                                if !busy_now {
                                    break;
                                }
                                match rx.recv().await {
                                    Ok((seq, ev)) => {
                                        if last_seq.is_some_and(|prev| seq <= prev) {
                                            continue;
                                        }
                                        last_seq = Some(seq);
                                        finished = matches!(
                                            ev,
                                            TurnEvent::Done { .. } | TurnEvent::Error { .. }
                                        );
                                        let frame = json!({
                                            "jsonrpc": "2.0",
                                            "method": "session.event",
                                            "params": { "session_id": sid, "seq": seq, "event": ev }
                                        });
                                        writer.write_all(frame.to_string().as_bytes()).await?;
                                        writer.write_all(b"\n").await?;
                                        writer.flush().await?;
                                        if finished {
                                            break;
                                        }
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                                busy_now = state.session_manager().is_busy(&sid).await;
                            }
                            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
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
