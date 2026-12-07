//! `myriadd`: Myriad daemon (Unix socket JSON-RPC + SQLite state).

mod rpc;
mod store;

use std::sync::Arc;

use rpc::DaemonState;
use store::Store;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let socket =
        std::env::var("MYRIAD_SOCKET").unwrap_or_else(|_| "/tmp/opencode/myriadd.sock".to_string());
    let database = std::env::var("MYRIAD_DB").unwrap_or_else(|_| {
        let state_home = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
            format!("{}/.local/state", std::env::var("HOME").unwrap_or_default())
        });
        format!("{state_home}/myriad/myriadd.db")
    });

    if let Some(parent) = std::path::Path::new(&socket).parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = std::path::Path::new(&database).parent() {
        std::fs::create_dir_all(parent)?;
    }

    // A crashed daemon leaves a stale socket behind; bind would fail.
    if std::path::Path::new(&socket).exists() {
        std::fs::remove_file(&socket)?;
    }
    let repo = std::env::var("MYRIAD_REPO")
        .map(std::path::PathBuf::from)
        .or_else(|_| std::env::current_dir())?;
    let state = Arc::new(DaemonState::new(Store::open(&database)?, repo)?);
    let listener = UnixListener::bind(&socket)?;
    eprintln!(
        "myriadd {} listening on {socket} (db: {database})",
        env!("CARGO_PKG_VERSION")
    );

    loop {
        let (stream, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(error) = serve(stream, state).await {
                eprintln!("connection error: {error}");
            }
        });
    }
}

async fn serve(stream: UnixStream, state: Arc<DaemonState>) -> anyhow::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = state.handle_line(&line) {
            writer.write_all(response.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    Ok(())
}
