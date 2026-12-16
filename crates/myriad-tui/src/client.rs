//! Blocking JSON-RPC client for `myriadd` over a Unix socket.
//!
//! The TUI runs a synchronous crossterm loop, so the client is blocking with
//! a read timeout; board events are polled by monotonic cursor.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use myriad_swarm::{BoardEvent, Task};
use serde::Deserialize;
use serde_json::{Value, json};

/// Incremental per-worker log snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct WorkerLogUpdate {
    #[serde(default)]
    pub lines: Vec<String>,
    /// Seq cursor to pass back as `since` on the next poll.
    #[serde(default)]
    pub cursor: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub paused: bool,
}

/// Client for the daemon's newline-delimited JSON-RPC endpoint.
pub struct DaemonClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl DaemonClient {
    pub fn connect(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let stream = UnixStream::connect(path.as_ref())
            .with_context(|| format!("connecting to `{}`", path.as_ref().display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        })
    }

    /// Connect to `$MYRIAD_SOCKET` or the daemon's default location.
    pub fn connect_default() -> anyhow::Result<Self> {
        Self::connect(myriad_core::config::Config::default_socket_path())
    }

    /// Query unified daemon health (`daemon.health`).
    pub fn health(&mut self) -> anyhow::Result<Value> {
        self.request("daemon.health", json!({}))
    }

    /// List workspace sessions known to the daemon (`session.list`).
    pub fn list_sessions(&mut self) -> anyhow::Result<Vec<myriad_core::session::SessionSummary>> {
        let value = self.request("session.list", json!({}))?;
        let sessions = value.get("sessions").cloned().unwrap_or_else(|| json!([]));
        Ok(serde_json::from_value(sessions)?)
    }

    pub fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.writer.flush()?;

        loop {
            let mut response = String::new();
            if self.reader.read_line(&mut response)? == 0 {
                bail!("daemon closed the connection");
            }
            if response.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&response)?;
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // unrelated response or notification
            }
            if let Some(error) = value.get("error") {
                bail!("daemon error: {error}");
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Query session-scoped swarm snapshot (`session.swarm`).
    pub fn session_swarm(
        &mut self,
        session_id: &str,
    ) -> anyhow::Result<Option<myriad_swarm::SwarmSnapshot>> {
        if session_id.trim().is_empty() {
            return Ok(None);
        }
        let value = self.request("session.swarm", json!({ "session_id": session_id }))?;
        if value.is_null() {
            return Ok(None);
        }
        Ok(serde_json::from_value(value).ok())
    }

    /// Incremental board events after `since`.
    pub fn board_delta(&mut self, since: u64) -> anyhow::Result<Vec<BoardEvent>> {
        let value = self.request("board.delta", json!({ "since": since }))?;
        Ok(serde_json::from_value(value)?)
    }

    /// Steer one worker; returns whether the mailbox delivered it.
    pub fn steer(&mut self, worker: &str, instruction: &str) -> anyhow::Result<bool> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request(
            "swarm.steer",
            json!({ "task_id": task_id, "instruction": instruction }),
        )?;
        Ok(value
            .get("delivered")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Pause a worker at its next turn boundary.
    pub fn pause(&mut self, worker: &str) -> anyhow::Result<bool> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request("swarm.pause", json!({ "task_id": task_id }))?;
        Ok(value
            .get("paused")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Resume a paused worker.
    pub fn resume(&mut self, worker: &str) -> anyhow::Result<bool> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request("swarm.resume", json!({ "task_id": task_id }))?;
        Ok(value
            .get("resumed")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Hot-swap a worker's model.
    pub fn set_model(&mut self, worker: &str, model: &str) -> anyhow::Result<bool> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request(
            "swarm.set_model",
            json!({ "task_id": task_id, "model": model }),
        )?;
        Ok(value
            .get("updated")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Per-worker streamed log after `since`.
    pub fn worker_log(&mut self, worker: &str, since: u64) -> anyhow::Result<WorkerLogUpdate> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request("swarm.log", json!({ "task_id": task_id, "since": since }))?;
        Ok(serde_json::from_value(value)?)
    }

    /// Current uncommitted diff of a worker's worktree.
    pub fn worker_diff(&mut self, worker: &str) -> anyhow::Result<String> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request("swarm.diff", json!({ "task_id": task_id }))?;
        Ok(value
            .get("diff")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Submit a new task to the daemon's task graph.
    pub fn submit_task(&mut self, id: &str, title: &str) -> anyhow::Result<String> {
        let value = self.request("task.add", json!({ "id": id, "title": title }))?;
        Ok(value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_string())
    }

    /// Stop a worker.
    pub fn kill(&mut self, worker: &str) -> anyhow::Result<()> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        self.request("swarm.kill", json!({ "task_id": task_id }))?;
        Ok(())
    }

    /// Every task of the daemon's graph.
    pub fn tasks(&mut self) -> anyhow::Result<Vec<Task>> {
        let value = self.request("task.list", json!({}))?;
        Ok(serde_json::from_value(value)?)
    }

    /// Run the verifier gate and merge into `main`; returns whether it passed.
    pub fn verify(&mut self, worker: &str) -> anyhow::Result<bool> {
        let task_id = worker.strip_prefix("worker-").unwrap_or(worker);
        let value = self.request(
            "swarm.verify",
            json!({ "task_id": task_id, "target": "main" }),
        )?;
        Ok(value
            .get("passed")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn speaks_json_rpc_over_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "board.delta");
            let response = json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": [{ "seq": 1, "kind": "task.added", "task_id": "a", "message": "first" }],
            });
            stream
                .write_all(format!("{response}\n").as_bytes())
                .unwrap();
        });

        let mut client = DaemonClient::connect(&path).unwrap();
        let events = client.board_delta(0).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[0].kind, "task.added");
        server.join().unwrap();
    }

    #[test]
    fn pause_rpc_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "swarm.pause");
            assert_eq!(request["params"]["task_id"], "a");
            let response =
                json!({ "jsonrpc": "2.0", "id": request["id"], "result": { "paused": true } });
            stream
                .write_all(format!("{response}\n").as_bytes())
                .unwrap();
        });
        let mut client = DaemonClient::connect(&path).unwrap();
        assert!(client.pause("worker-a").unwrap());
        server.join().unwrap();
    }
}
