//! Async JSON-RPC bridge to the `myriadd` unix socket.
//!
//! The UI never speaks JSON-RPC: every daemon method used by the web hub is
//! proxied here into a REST-shaped payload, and an unreachable daemon is
//! reported as data (`connected: false`) instead of an HTTP error.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Longest a single daemon call may take before it is abandoned.
const RPC_TIMEOUT: Duration = Duration::from_secs(20);

/// Why a daemon call did not produce a result.
#[derive(Debug, Clone)]
pub enum DaemonError {
    /// No daemon is listening on the socket (`myriadd` is not running).
    Offline(String),
    /// The daemon answered with a JSON-RPC error object.
    Rpc { code: i64, message: String },
    /// Transport or protocol failure while talking to a live daemon.
    Transport(String),
}

impl DaemonError {
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Offline(_))
    }

    pub fn message(&self) -> String {
        match self {
            Self::Offline(detail) => format!("myriadd is not running ({detail})"),
            Self::Rpc { code, message } => format!("daemon error {code}: {message}"),
            Self::Transport(detail) => format!("daemon transport error: {detail}"),
        }
    }
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// Line-delimited JSON-RPC 2.0 client for `myriadd`.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket: PathBuf,
}

impl DaemonClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// One request/response round-trip on a fresh connection.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, DaemonError> {
        let stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|error| DaemonError::Offline(format!("{}: {error}", self.socket.display())))?;
        let (read_half, mut write_half) = stream.into_split();

        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .map_err(|error| DaemonError::Transport(error.to_string()))?;
        line.push('\n');
        write_half
            .write_all(line.as_bytes())
            .await
            .map_err(transport)?;
        write_half.flush().await.map_err(transport)?;

        let mut lines = BufReader::new(read_half).lines();
        let response = tokio::time::timeout(RPC_TIMEOUT, lines.next_line())
            .await
            .map_err(|_| DaemonError::Transport("timed out waiting for a reply".into()))?
            .map_err(transport)?
            .ok_or_else(|| DaemonError::Transport("daemon closed the connection".into()))?;

        let value: Value = serde_json::from_str(&response)
            .map_err(|error| DaemonError::Transport(format!("invalid JSON: {error}")))?;
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            return Err(DaemonError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown daemon error")
                    .to_string(),
            });
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Worker/task snapshot plus board delta since `since`.
    ///
    /// Always succeeds: an offline daemon yields `connected: false` with empty
    /// collections so the UI can render an offline state instead of an error.
    pub async fn snapshot(&self, since: u64) -> Value {
        let socket = self.socket.display().to_string();
        let status = match self.call("swarm.status", json!({})).await {
            Ok(status) => status,
            Err(error) if error.is_offline() => return offline_snapshot(&socket, &error, since),
            Err(error) => {
                return json!({
                    "connected": true,
                    "socket": socket,
                    "error": error.message(),
                    "tasks": [],
                    "counts": {},
                    "ready": [],
                    "events": [],
                    "cursor": since,
                });
            }
        };

        let tasks = self
            .call("task.list", json!({}))
            .await
            .unwrap_or_else(|_| json!([]));
        let events = self
            .call("board.delta", json!({ "since": since }))
            .await
            .unwrap_or_else(|_| json!([]));
        let cursor = events
            .as_array()
            .and_then(|events| events.last())
            .and_then(|event| event.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(since);

        json!({
            "connected": true,
            "socket": socket,
            "error": Value::Null,
            "tasks": tasks,
            "counts": status.get("counts").cloned().unwrap_or_else(|| json!({})),
            "ready": status.get("ready").cloned().unwrap_or_else(|| json!([])),
            "events": events,
            "cursor": cursor,
        })
    }

    /// Worker log slice plus its live model / pause state.
    pub async fn worker_log(&self, task_id: &str, since: u64) -> Result<Value, DaemonError> {
        let result = self
            .call("swarm.log", json!({ "task_id": task_id, "since": since }))
            .await?;
        let lines = result
            .get("lines")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let next = result
            .get("cursor")
            .and_then(Value::as_u64)
            .unwrap_or(since + lines.len() as u64);
        Ok(json!({
            "task_id": task_id,
            "lines": lines,
            "next": next,
            "model": result.get("model").cloned().unwrap_or(Value::Null),
            "paused": result.get("paused").and_then(Value::as_bool).unwrap_or(false),
        }))
    }

    /// Current uncommitted diff of a worker's isolated worktree.
    pub async fn worker_diff(&self, task_id: &str) -> Result<Value, DaemonError> {
        let result = self
            .call("swarm.diff", json!({ "task_id": task_id }))
            .await?;
        Ok(json!({
            "task_id": task_id,
            "diff": result.get("diff").and_then(Value::as_str).unwrap_or_default(),
        }))
    }

    /// One mutating worker action (`steer`, `pause`, `resume`, `kill`,
    /// `set_model`, `verify`, `spawn`).
    pub async fn worker_action(
        &self,
        task_id: &str,
        action: &str,
        extra: Value,
    ) -> Result<Value, DaemonError> {
        let mut params = json!({ "task_id": task_id });
        if let Some(object) = params.as_object_mut()
            && let Some(extra) = extra.as_object()
        {
            for (key, value) in extra {
                object.insert(key.clone(), value.clone());
            }
        }
        let method = match action {
            "steer" => "swarm.steer",
            "pause" => "swarm.pause",
            "resume" => "swarm.resume",
            "kill" => "swarm.kill",
            "set_model" | "model" => "swarm.set_model",
            "verify" => "swarm.verify",
            "spawn" => "swarm.spawn",
            other => {
                return Err(DaemonError::Rpc {
                    code: -32601,
                    message: format!("unknown worker action `{other}`"),
                });
            }
        };
        let result = self.call(method, params).await?;
        Ok(json!({ "task_id": task_id, "action": action, "result": result }))
    }

    pub async fn turn_start(
        &self,
        workspace: &Path,
        session_id: &str,
        message: &str,
    ) -> Result<Value, DaemonError> {
        self.call(
            "session.turn.start",
            json!({
                "workspace": workspace.display().to_string(),
                "session_id": session_id,
                "message": message,
            }),
        )
        .await
    }

    pub async fn turn_cancel(&self, session_id: &str) -> Result<Value, DaemonError> {
        self.call("session.turn.cancel", json!({ "session_id": session_id }))
            .await
    }

    pub async fn session_orch(
        &self,
        workspace: &Path,
        session_id: &str,
        params: Value,
    ) -> Result<Value, DaemonError> {
        let mut body = params.as_object().cloned().unwrap_or_default();
        body.insert("workspace".into(), json!(workspace.display().to_string()));
        body.insert("session_id".into(), json!(session_id));
        self.call("session.orch", Value::Object(body)).await
    }

    pub async fn session_swarm(&self, session_id: &str) -> Result<Value, DaemonError> {
        self.call("session.swarm", json!({ "session_id": session_id }))
            .await
    }

    pub async fn session_swarm_action(
        &self,
        session_id: &str,
        task_id: &str,
        action: &str,
        extra: Value,
    ) -> Result<Value, DaemonError> {
        let mut body = extra.as_object().cloned().unwrap_or_default();
        body.insert("session_id".into(), json!(session_id));
        body.insert("task_id".into(), json!(task_id));
        body.insert("action".into(), json!(action));
        self.call("session.swarm.action", Value::Object(body)).await
    }

    pub async fn subagent_continue(
        &self,
        workspace: &Path,
        session_id: &str,
        subagent_id: &str,
        task: &str,
    ) -> Result<Value, DaemonError> {
        self.call(
            "session.subagent.continue",
            json!({
                "workspace": workspace.display().to_string(),
                "session_id": session_id,
                "subagent_id": subagent_id,
                "task": task,
            }),
        )
        .await
    }

    /// Subscribe to live `TurnEvent` JSON frames from `myriadd` (`session.subscribe`).
    pub async fn subscribe_session(
        &self,
        session_id: &str,
        since: usize,
        sender: tokio::sync::mpsc::UnboundedSender<String>,
        event_bus: Option<Arc<crate::EventBus>>,
    ) -> Result<(), DaemonError> {
        let stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|error| DaemonError::Offline(format!("{}: {error}", self.socket.display())))?;
        let (read_half, mut write_half) = stream.into_split();

        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.subscribe",
            "params": { "session_id": session_id, "since": since },
        }))
        .map_err(|error| DaemonError::Transport(error.to_string()))?;
        line.push('\n');
        write_half
            .write_all(line.as_bytes())
            .await
            .map_err(transport)?;
        write_half.flush().await.map_err(transport)?;

        let mut lines = BufReader::new(read_half).lines();
        while let Some(raw) = lines.next_line().await.map_err(transport)? {
            if raw.trim().is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if value.get("id").is_some() {
                if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
                    return Err(DaemonError::Rpc {
                        code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                        message: error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("subscribe failed")
                            .to_string(),
                    });
                }
                continue;
            }
            if value.get("method").and_then(Value::as_str) == Some("session.event")
                && let Some(event) = value.pointer("/params/event")
            {
                if let Some(bus) = &event_bus {
                    bus.emit(
                        "foreground_turn",
                        serde_json::json!({
                            "session_id": session_id,
                            "event": event,
                        }),
                    );
                }
                let mut event = event.clone();
                if let Some(seq) = value.pointer("/params/seq") {
                    event["daemon_seq"] = seq.clone();
                }
                let frame = format!("data: {event}\n\n");
                if sender.send(frame).is_err() {
                    break;
                }
                let ty = event.get("type").and_then(Value::as_str);
                if matches!(ty, Some("done" | "error")) {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn transport(error: std::io::Error) -> DaemonError {
    DaemonError::Transport(error.to_string())
}

fn offline_snapshot(socket: &str, error: &DaemonError, since: u64) -> Value {
    json!({
        "connected": false,
        "socket": socket,
        "error": error.message(),
        "tasks": [],
        "counts": {},
        "ready": [],
        "events": [],
        "cursor": since,
    })
}
