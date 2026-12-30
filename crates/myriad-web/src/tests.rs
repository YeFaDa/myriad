//! Router, SSE and swarm-proxy tests — all without binding a TCP port.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use myriad_core::agent::{Agent, AgentOptions};
use myriad_core::orchestrator::{Guardrails, Orchestrator};
use myriad_core::session::{SessionStore, TurnCheckpoint};
use myriad_tools::{FileBackup, ToolContext, ToolRegistry};
use myriad_wire::resilience::Resilience;
use myriad_wire::{
    ChatRequest, EventStream, Message, Provider, Result as WireResult, StopReason, StreamEvent,
    Usage,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Mutex;

use crate::{WebState, dispatch};

#[test]
fn event_bus_replays_backlog_and_fans_out_live_events() {
    let bus = crate::EventBus::new();
    bus.emit("status", json!({ "busy": true }));
    let (backlog, mut live) = bus.subscribe(0);
    assert_eq!(backlog.len(), 1);
    assert_eq!(backlog[0]["kind"], "status");
    bus.emit("turn", json!({ "event": { "type": "text", "text": "hi" } }));
    assert_eq!(live.try_recv().unwrap()["kind"], "turn");
    assert!(bus.subscribe(3).0.is_empty());
}

#[tokio::test]
async fn live_event_endpoint_returns_sse_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path(), None);
    state
        .lock()
        .await
        .events
        .emit("status", json!({ "busy": false }));
    let request = crate::Request::new("GET", "/api/events?since=0", Vec::new());
    let response = crate::api::route(&request, &state).await;
    assert!(matches!(response, crate::Response::Stream { .. }));
}

/// Provider that replays scripted event sequences.
struct ScriptedProvider {
    scripts: StdMutex<VecDeque<Vec<StreamEvent>>>,
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
        let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        Ok(Box::pin(futures_util::stream::iter(
            events.into_iter().map(Ok),
        )))
    }
}

fn orchestrator(scripts: Vec<Vec<StreamEvent>>, dir: &Path) -> Orchestrator {
    let provider = Arc::new(ScriptedProvider {
        scripts: StdMutex::new(scripts.into()),
    });
    let agent = Agent::new(
        provider,
        ToolRegistry::core(),
        ToolContext::new(dir),
        AgentOptions::new("test-model"),
    );
    Orchestrator::new(agent, Guardrails::default()).with_enabled(false)
}

fn state(dir: &Path, orchestrator: Option<Orchestrator>) -> Arc<Mutex<WebState>> {
    let mut state = WebState::new(dir, orchestrator, None, Resilience::new());
    // Keep tests off the real ~/.myriad store.
    state.store = myriad_core::session::SessionStore::new(dir.join("sessions"));
    state.projects = myriad_core::project::ProjectStore::open(dir.join("projects.json"));
    state.vault_dir = Some(dir.join("vault"));
    state.socket_path = dir.join("myriadd.sock");
    Arc::new(Mutex::new(state))
}

fn text_round(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta { text: text.into() },
        StreamEvent::Done {
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 7,
                output_tokens: 3,
                ..Usage::default()
            },
        },
    ]
}

fn tool_round(id: &str, name: &str, arguments: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCallStart {
            id: id.into(),
            name: name.into(),
        },
        StreamEvent::ToolCallDelta {
            id: id.into(),
            arguments_delta: arguments.into(),
        },
        StreamEvent::Done {
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        },
    ]
}

async fn call(
    method: &str,
    target: &str,
    body: Value,
    state: &Arc<Mutex<WebState>>,
) -> (String, String, Value) {
    let payload = serde_json::to_vec(&body).unwrap();
    let (status, content_type, raw) = dispatch(method, target, &payload, state).await;
    let value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status.to_string(), content_type.to_string(), value)
}

fn parse_sse(body: &str) -> Vec<Value> {
    body.split("\n\n")
        .filter(|frame| !frame.trim().is_empty())
        .map(|frame| {
            let data = frame
                .strip_prefix("data: ")
                .unwrap_or_else(|| panic!("frame must start with `data: `: {frame:?}"));
            serde_json::from_str(data).expect("frame payload is JSON")
        })
        .collect()
}

// ---------------------------------------------------------------------------
// shell + status + optimize
// ---------------------------------------------------------------------------

#[tokio::test]
async fn serves_shell_assets_and_offline_status() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path(), None);

    let (status, content_type, body) = dispatch("GET", "/", &[], &state).await;
    assert_eq!(status, "200 OK");
    assert!(content_type.contains("text/html"));
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("Myriad Hub"), "{html}");

    let (status, content_type, body) = dispatch("GET", "/assets/app.css", &[], &state).await;
    assert_eq!(status, "200 OK");
    assert!(content_type.contains("text/css"));
    assert!(!body.is_empty());

    let (status, content_type, body) = dispatch("GET", "/assets/js/app.js", &[], &state).await;
    assert_eq!(status, "200 OK");
    assert!(content_type.contains("javascript"));
    assert!(!body.is_empty());

    let (status, _, body) = dispatch("GET", "/assets/js/nope.js", &[], &state).await;
    assert_eq!(status, "404 Not Found");
    assert!(!body.is_empty());

    let (status, _, body) = dispatch("GET", "/api/status", &[], &state).await;
    assert_eq!(status, "200 OK");
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["mode"], "offline");
    assert_eq!(value["configured"], false);
    assert_eq!(value["busy"], false);
    assert!(value["workspace"].is_string());

    let (status, _, _) = dispatch("GET", "/api/nope", &[], &state).await;
    assert_eq!(status, "404 Not Found");
}

#[tokio::test]
async fn optimize_reports_tuning_compaction_and_playbook() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path(), None);

    let (status, _, value) = call("GET", "/api/optimize", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert!(value["tuning"]["suggested_max_steps"].is_number());
    assert_eq!(value["compaction"]["active_folds"], 0);
    assert_eq!(value["guardrails"]["max_steps"], 32);
    assert!(value["friction"].as_array().unwrap().len() == 4);
    assert_eq!(value["playbook"]["versions"], 0);
    assert!(value["refine_prompt_patch"].is_null());
}

// ---------------------------------------------------------------------------
// chat: blocking + SSE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn blocking_chat_returns_reply_tools_and_usage() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let orchestrator = orchestrator(
        vec![
            tool_round("c1", "Read", r#"{"path":"a.txt"}"#),
            text_round("The file says hello."),
        ],
        dir.path(),
    );
    let state = state(dir.path(), Some(orchestrator));

    let (status, _, value) = call(
        "POST",
        "/api/chat",
        json!({ "message": "read a.txt" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["reply"], "The file says hello.");
    assert_eq!(value["mode"], "execute");
    assert_eq!(value["model"], "test-model");
    assert_eq!(value["stop_reason"], "end_turn");
    assert_eq!(value["usage"]["input_tokens"], 7);
    assert_eq!(value["tools"][0], "Read -> ok (13 bytes)");

    let (status, _, value) = call("POST", "/api/chat", json!({ "message": "  " }), &state).await;
    assert_eq!(status, "400 Bad Request");
    assert_eq!(value["error"], "empty message");
}

#[tokio::test]
async fn streams_turn_events_over_sse() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let orchestrator = orchestrator(
        vec![
            tool_round("c1", "Read", r#"{"path":"a.txt"}"#),
            text_round("done"),
        ],
        dir.path(),
    );
    let state = state(dir.path(), Some(orchestrator));

    let (status, _, choices) = dispatch("GET", "/api/routes", &[], &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(
        serde_json::from_slice::<Value>(&choices).unwrap()["choices"],
        json!(myriad_core::routing::CHOICES)
    );
    let payload = serde_json::to_vec(&json!({ "message": "/route solo read a.txt" })).unwrap();
    let (status, content_type, body) = dispatch("POST", "/api/chat/stream", &payload, &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(content_type, "text/event-stream");
    let text = String::from_utf8(body).unwrap();
    assert!(text.ends_with("\n\n"), "stream must end with a frame break");

    let events = parse_sse(&text);
    assert_eq!(events[1]["route"]["source"], "Manual");
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "mode",
            "routing",
            "usage",
            "tool_started",
            "tool_finished",
            "text",
            "usage",
            "mode",
            "done"
        ],
        "{events:?}"
    );
    assert_eq!(events[1]["route"]["label"], "Solo");
    assert_eq!(events[1]["route"]["phase"], "Execute");
    assert_eq!(events[0]["mode"], "execute");
    assert_eq!(events[2]["type"], "usage");
    assert_eq!(events[2]["input_tokens"], 0);
    assert_eq!(events[3]["name"], "Read");
    assert_eq!(events[3]["summary"], "Read(a.txt)");
    assert_eq!(events[4]["is_error"], false);
    assert!(events[4]["preview"].as_str().unwrap().contains("hello"));
    assert_eq!(events[5]["text"], "done");
    assert_eq!(events[6]["input_tokens"], 7);
    assert_eq!(events[7]["mode"], "execute");
    assert_eq!(events[8]["stop_reason"], "end_turn");
}

#[tokio::test]
async fn plan_prefix_switches_mode_and_streams_diff_events() {
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = orchestrator(
        vec![
            tool_round(
                "c1",
                "Edit",
                r#"{"path":"a.rs","old_string":"one\ntwo","new_string":"one\n2"}"#,
            ),
            text_round("planned"),
        ],
        dir.path(),
    );
    let state = state(dir.path(), Some(orchestrator));

    let payload = serde_json::to_vec(&json!({ "message": "/plan fix a.rs" })).unwrap();
    let (_, _, body) = dispatch("POST", "/api/chat/stream", &payload, &state).await;
    let events = parse_sse(&String::from_utf8(body).unwrap());

    assert_eq!(events[0]["type"], "mode");
    assert_eq!(events[0]["mode"], "execute", "mode before the turn");
    let started = events
        .iter()
        .find(|event| event["type"] == "tool_started")
        .unwrap();
    assert_eq!(started["summary"], "Edit(a.rs) +2 \u{2212}2");
    let finished = events
        .iter()
        .find(|event| event["type"] == "tool_finished")
        .unwrap();
    assert_eq!(
        finished["is_error"], true,
        "write tools are blocked in plan mode"
    );
    let last_mode = events
        .iter()
        .rev()
        .find(|event| event["type"] == "mode")
        .unwrap();
    assert_eq!(last_mode["mode"], "plan", "plan() keeps plan mode");
}

#[tokio::test]
async fn free_mode_matches_status_and_stream_even_with_role_slots() {
    let dir = tempfile::tempdir().unwrap();
    let mut orch = orchestrator(vec![text_round("done")], dir.path()).with_enabled(true);
    orch.set_free_mode(true);
    let state = state(dir.path(), Some(orch));
    let (_, _, status) = call("GET", "/api/status", json!({}), &state).await;
    assert_eq!(status["mode"], "free");
    assert_eq!(status["orch_enabled"], false);
    let payload = serde_json::to_vec(&json!({"message":"read the project"})).unwrap();
    let (_, _, body) = dispatch("POST", "/api/chat/stream", &payload, &state).await;
    let events = parse_sse(&String::from_utf8(body).unwrap());
    let modes: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "mode")
        .map(|e| e["mode"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["free", "free"]);
}

#[tokio::test]
async fn orch_enabled_always_routes_user_messages_to_planner() {
    let dir = tempfile::tempdir().unwrap();
    let planner = Arc::new(ScriptedProvider {
        scripts: StdMutex::new(
            vec![
                tool_round("c1", "exit_plan_mode", r#"{"plan":"step 1"}"#),
                text_round("handing off"),
                text_round("planner reply 2"),
            ]
            .into(),
        ),
    });
    let executor = Arc::new(ScriptedProvider {
        scripts: StdMutex::new(vec![text_round("executor done")].into()),
    });
    let agent = Agent::new(
        planner.clone(),
        ToolRegistry::core(),
        ToolContext::new(dir.path()),
        AgentOptions::new("planner-m"),
    );
    let orch = Orchestrator::new(agent, Guardrails::default()).with_roles(
        myriad_core::orchestrator::ModelSlot::new(planner, "planner-m"),
        myriad_core::orchestrator::ModelSlot::new(executor, "executor-m"),
    );
    let state = state(dir.path(), Some(orch));

    let (_, _, resp1) = call(
        "POST",
        "/api/chat",
        json!({ "message": "build feature" }),
        &state,
    )
    .await;
    assert_eq!(resp1["reply"], "executor done");
    assert_eq!(resp1["mode"], "plan", "returns to plan mode after execute");

    let (_, _, resp2) = call(
        "POST",
        "/api/chat",
        json!({ "message": "follow up" }),
        &state,
    )
    .await;
    assert_eq!(resp2["reply"], "planner reply 2");
    assert_eq!(resp2["model"], "planner-m");
}

#[tokio::test]
async fn streaming_without_a_provider_reports_an_error_event() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path(), None);

    let payload = serde_json::to_vec(&json!({ "message": "hello" })).unwrap();
    let (status, content_type, body) = dispatch("POST", "/api/chat/stream", &payload, &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(content_type, "text/event-stream");
    let events = parse_sse(&String::from_utf8(body).unwrap());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "error");
    assert!(
        events[0]["message"]
            .as_str()
            .unwrap()
            .contains("no provider")
    );
}

// ---------------------------------------------------------------------------
// sessions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sessions_expose_branches_and_fork_moves_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = orchestrator(vec![text_round("first"), text_round("second")], dir.path());
    let state = state(dir.path(), Some(orchestrator));

    let (_, _, value) = call("GET", "/api/sessions", json!({}), &state).await;
    assert_eq!(value["configured"], true);
    assert_eq!(value["nodes"].as_array().unwrap().len(), 0, "empty session");
    assert_eq!(value["branches"].as_array().unwrap().len(), 0);

    call("POST", "/api/chat", json!({ "message": "hello" }), &state).await;

    let (_, _, value) = call("GET", "/api/sessions", json!({}), &state).await;
    let nodes = value["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2, "user + assistant: {value}");
    assert_eq!(nodes[0]["role"], "user");
    assert_eq!(nodes[0]["depth"], 0);
    assert_eq!(nodes[1]["role"], "assistant");
    assert_eq!(nodes[1]["active"], true);
    let branches = value["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0]["active"], true);
    assert_eq!(branches[0]["label"], "hello");

    let root = nodes[0]["id"].as_str().unwrap().to_string();
    let (_, _, value) = call(
        "POST",
        "/api/session/fork",
        json!({ "node_id": root.clone() }),
        &state,
    )
    .await;
    assert_eq!(value["cursor"], root, "cursor rewound to the root");
    assert_eq!(value["branches"].as_array().unwrap().len(), 1);

    let (status, _, value) = call(
        "POST",
        "/api/session/fork",
        json!({ "node_id": "missing" }),
        &state,
    )
    .await;
    assert_eq!(status, "400 Bad Request");
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("unknown session node")
    );

    let (status, _, value) = call("POST", "/api/session/clear", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["ok"], true);
    let (_, _, value) = call("GET", "/api/sessions", json!({}), &state).await;
    assert_eq!(value["cursor"], Value::Null);
}

#[tokio::test]
async fn attached_orch_forwards_effort_before_acknowledging_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path().join("sessions"));
    let tree = store.new_session_in(Some(dir.path())).unwrap();
    let id = tree.id().to_string();
    let mut orch = orchestrator(vec![], dir.path());
    orch.replace_session(tree);
    let state = state(dir.path(), Some(orch));
    let socket = state.lock().await.socket_path.clone();
    state.lock().await.daemon_attached = true;
    let listener = UnixListener::bind(socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let line = BufReader::new(read)
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["method"], "session.orch");
        assert_eq!(req["params"]["session_id"], id);
        assert_eq!(req["params"]["executor"]["reasoning_effort"], "high");
        assert!(store.open(&id).is_ok());
        write
            .write_all(b"{\"id\":1,\"error\":{\"code\":-32000,\"message\":\"busy\"}}\n")
            .await
            .unwrap();
    });
    let (status, _, _) = call(
        "POST",
        "/api/orch",
        json!({"enabled":true,"executor":{"model":"test-model","reasoning_effort":"high"}}),
        &state,
    )
    .await;
    assert_ne!(status, "200 OK");
    assert!(
        !state
            .lock()
            .await
            .orchestrator
            .lock()
            .await
            .as_ref()
            .unwrap()
            .is_enabled()
    );
    server.await.unwrap();
}

#[tokio::test]
async fn orch_switches_mode_and_reports_busy_state() {
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = orchestrator(vec![text_round("ok")], dir.path());
    let state = state(dir.path(), Some(orchestrator));

    let (status, _, value) = call("POST", "/api/orch", json!({ "mode": "plan" }), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["mode"], "plan");

    let (status, _, value) = call("POST", "/api/orch", json!({ "mode": "bogus" }), &state).await;
    assert_eq!(status, "400 Bad Request");
    assert!(value["error"].as_str().unwrap().contains("unknown mode"));

    let (status, _, value) = call(
        "POST",
        "/api/orch",
        json!({ "model": "other-model" }),
        &state,
    )
    .await;
    assert_eq!(
        status, "503 Service Unavailable",
        "no provider config: {value}"
    );
}

// ---------------------------------------------------------------------------
// swarm proxy
// ---------------------------------------------------------------------------

/// Minimal `myriadd` stand-in answering the JSON-RPC surface used by the hub.
async fn fake_daemon(socket: PathBuf) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                    let method = request["method"].as_str().unwrap_or_default().to_string();
                    let params = request["params"].clone();
                    let response = match fake_result(&method, &params) {
                        Ok(result) => json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": result,
                        }),
                        Err((code, message)) => json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "error": { "code": code, "message": message },
                        }),
                    };
                    let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
                    let _ = writer.flush().await;
                }
            });
        }
    })
}

fn fake_result(method: &str, params: &Value) -> Result<Value, (i64, String)> {
    let task_id = params["task_id"].as_str().unwrap_or_default();
    Ok(match method {
        "swarm.status" => json!({ "tasks": 1, "counts": { "running": 1 }, "ready": ["b"] }),
        "task.list" => json!([{
            "id": "a",
            "title": "first",
            "deps": [],
            "status": "running",
            "worker": "worker-a",
            "worktree": "/tmp/wt",
        }]),
        "board.delta" => json!([
            { "seq": 1, "kind": "task.added", "task_id": "a", "message": "first" },
            { "seq": 2, "kind": "worker.spawned", "task_id": "a", "message": "branch worker/a" },
        ]),
        "swarm.log" if task_id == "missing" => {
            return Err((-32000, format!("no worker for task `{task_id}`")));
        }
        "swarm.log" => json!({
            "lines": ["line 1", "line 2"],
            "model": "model-x",
            "paused": false,
        }),
        "swarm.diff" => json!({ "diff": "--- a/x.rs\n+++ b/x.rs\n@@\n+hi\n" }),
        "swarm.steer" => json!({ "delivered": true, "instruction": params["instruction"] }),
        "swarm.pause" => json!({ "paused": true }),
        "swarm.resume" => json!({ "resumed": true }),
        "swarm.set_model" => json!({ "updated": true, "model": params["model"] }),
        "swarm.kill" => json!({ "killed": task_id }),
        "swarm.spawn" => json!({ "task_id": task_id, "branch": "worker/a" }),
        "swarm.verify" => json!({
            "passed": true,
            "diff_non_empty": true,
            "diff_stat": "1 file changed",
            "checks": [],
        }),
        "task.add" => json!({ "id": params["id"] }),
        "task.transition" => json!({ "id": params["id"], "status": params["status"] }),
        other => return Err((-32601, format!("method not found: {other}"))),
    })
}

#[tokio::test]
async fn swarm_proxy_endpoints_talk_to_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path(), None);
    let socket = state.lock().await.socket_path.clone();
    let daemon = fake_daemon(socket).await;

    // snapshot: tasks + counts + board delta + cursor
    let (status, _, value) = call("GET", "/api/swarm/snapshot?since=0", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["connected"], true);
    assert_eq!(value["tasks"][0]["id"], "a");
    assert_eq!(value["counts"]["running"], 1);
    assert_eq!(value["ready"][0], "b");
    assert_eq!(value["events"].as_array().unwrap().len(), 2);
    assert_eq!(value["cursor"], 2);

    // log + diff
    let (status, _, value) =
        call("GET", "/api/swarm/worker/a/log?since=1", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["lines"].as_array().unwrap().len(), 2);
    assert_eq!(value["next"], 3);
    assert_eq!(value["model"], "model-x");
    assert_eq!(value["paused"], false);

    let (status, _, value) = call("GET", "/api/swarm/worker/a/diff", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert!(value["diff"].as_str().unwrap().contains("+hi"));

    // actions
    let (status, _, value) = call(
        "POST",
        "/api/swarm/worker/a/steer",
        json!({ "instruction": "focus on tests" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["result"]["delivered"], true);

    for (action, expected) in [
        ("pause", "paused"),
        ("resume", "resumed"),
        ("kill", "killed"),
    ] {
        let (status, _, value) = call(
            "POST",
            &format!("/api/swarm/worker/a/{action}"),
            json!({}),
            &state,
        )
        .await;
        assert_eq!(status, "200 OK", "{action}");
        assert!(value["result"][expected].is_string() || value["result"][expected].is_boolean());
    }

    let (status, _, value) = call(
        "POST",
        "/api/swarm/worker/a/model",
        json!({ "model": "model-y" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["result"]["model"], "model-y");

    let (status, _, value) = call(
        "POST",
        "/api/swarm/worker/a/verify",
        json!({ "target": "main" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["result"]["passed"], true);

    let (status, _, value) = call(
        "POST",
        "/api/swarm/worker/a/spawn",
        json!({ "command": "cargo test" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["result"]["branch"], "worker/a");

    let (status, _, value) = call(
        "POST",
        "/api/swarm/task",
        json!({ "id": "b", "title": "second", "deps": ["a"] }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["id"], "b");

    // daemon-side errors surface as 502 with the daemon message
    let (status, _, value) = call("GET", "/api/swarm/worker/missing/log", json!({}), &state).await;
    assert_eq!(status, "502 Bad Gateway");
    assert!(value["error"].as_str().unwrap().contains("no worker"));

    // validation happens before the socket call
    let (status, _, value) = call("POST", "/api/swarm/worker/a/steer", json!({}), &state).await;
    assert_eq!(status, "400 Bad Request");
    assert!(value["error"].as_str().unwrap().contains("instruction"));

    let (status, _, _) = call("POST", "/api/swarm/worker/a/nope", json!({}), &state).await;
    assert_eq!(status, "404 Not Found");

    daemon.abort();
}

#[tokio::test]
async fn swarm_reports_offline_when_the_daemon_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path(), None);

    let (status, _, value) = call("GET", "/api/swarm/snapshot", json!({}), &state).await;
    assert_eq!(status, "200 OK", "offline must not be an error page");
    assert_eq!(value["connected"], false);
    assert_eq!(value["tasks"].as_array().unwrap().len(), 0);
    assert!(value["error"].as_str().unwrap().contains("myriadd"));

    let (status, _, value) = call("POST", "/api/swarm/worker/a/pause", json!({}), &state).await;
    assert_eq!(status, "503 Service Unavailable");
    assert_eq!(value["connected"], false);

    let (_, _, value) = call("GET", "/api/swarm", json!({}), &state).await;
    assert_eq!(value["connected"], false);
}

// ---------------------------------------------------------------------------
// compaction
// ---------------------------------------------------------------------------

#[tokio::test]
async fn compaction_fold_and_unfold_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = orchestrator(vec![text_round("ok")], dir.path());
    let state = state(dir.path(), Some(orchestrator));

    call("POST", "/api/chat", json!({ "message": "hello" }), &state).await;

    let (status, _, value) = call(
        "POST",
        "/api/compaction/pin",
        json!({"index":0,"enabled":true}),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["compaction"]["pinned"], json!([0]));
    let (status, _, _) = call(
        "POST",
        "/api/compaction/fold",
        json!({"start":0,"end":1}),
        &state,
    )
    .await;
    assert_eq!(status, "400 Bad Request");
    let (status, _, _) = call(
        "POST",
        "/api/compaction/pin",
        json!({"index":0,"enabled":false}),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");

    let (status, _, value) = call(
        "POST",
        "/api/compaction/fold",
        json!({ "start": 0, "end": 1, "summary": "greeting" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["fold_id"], "f0001");
    assert_eq!(value["compaction"]["active_folds"], 1);

    let (status, _, value) = call(
        "POST",
        "/api/compaction/unfold",
        json!({ "fold_id": "f0001" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["compaction"]["active_folds"], 0);

    let (status, _, _) = call(
        "POST",
        "/api/compaction/fold",
        json!({ "start": 0, "end": 99 }),
        &state,
    )
    .await;
    assert_eq!(status, "400 Bad Request");
}

#[tokio::test]
async fn session_new_resume_rename_delete_and_transcript_hydration() {
    let dir = tempfile::tempdir().unwrap();
    let store = myriad_core::session::SessionStore::new(dir.path().join("sessions"));
    let s1 = store.new_session_in(Some(dir.path())).unwrap();
    let mut orch = orchestrator(
        vec![text_round("first reply"), text_round("second reply")],
        dir.path(),
    );
    orch.replace_session(s1);
    let state = state(dir.path(), Some(orch));

    let (status, _, _) = call(
        "POST",
        "/api/chat",
        json!({ "message": "first question" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    let (_, _, sess1) = call("GET", "/api/sessions", json!({}), &state).await;
    let id1 = sess1["session_id"].as_str().unwrap().to_string();
    assert_eq!(sess1["transcript"].as_array().unwrap().len(), 3);
    assert_eq!(sess1["transcript"][2]["type"], "turn_footer");

    let (status, _, renamed) = call(
        "POST",
        "/api/session/rename",
        json!({ "session_id": id1, "title": "Renamed Session" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(renamed["summary"]["title"], "Renamed Session");

    let (status, _, created) = call("POST", "/api/session/new", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    let id2 = created["session_id"].as_str().unwrap().to_string();
    assert_ne!(id1, id2);
    assert!(created["transcript"].as_array().unwrap().is_empty());

    // Calling /api/session/new again while already in an empty session reuses it.
    let (status, _, reused) = call("POST", "/api/session/new", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(reused["session_id"], id2);

    let (status, _, resumed) = call(
        "POST",
        "/api/session/resume",
        json!({ "session_id": id1 }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(resumed["session_id"], id1);
    assert_eq!(resumed["title"], "Renamed Session");
    assert_eq!(resumed["transcript"].as_array().unwrap().len(), 3);
    assert_eq!(resumed["transcript"][2]["type"], "turn_footer");

    let (status, _, deleted) = call(
        "POST",
        "/api/session/delete",
        json!({ "session_id": id1 }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(deleted["deleted"], true);
}

#[tokio::test]
async fn separates_projects_from_standalone_sessions_and_rebinds_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let proj_dir = dir.path().join("alpha-repo");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let store = myriad_core::session::SessionStore::new(dir.path().join("sessions"));
    let standalone_tree = store.new_session_in(None).unwrap();
    let mut orch = orchestrator(vec![text_round("ok"), text_round("ok")], dir.path());
    orch.replace_session(standalone_tree);
    let state = state(dir.path(), Some(orch));
    {
        let mut guard = state.lock().await;
        guard.session_workspace = None;
    }

    // Create a standalone session explicitly.
    let (status, _, s_res) = call(
        "POST",
        "/api/session/new",
        json!({ "workspace": null }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert!(s_res["active_workspace"].is_null());
    let standalone_id = s_res["session_id"].as_str().unwrap().to_string();

    // Add a project and create a workspace-bound session in it.
    let (status, _, p_added) = call(
        "POST",
        "/api/projects",
        json!({ "path": proj_dir.display().to_string(), "name": "Alpha" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(p_added["project"]["name"], "Alpha");

    let (status, _, p_res) = call(
        "POST",
        "/api/session/new",
        json!({ "workspace": proj_dir.display().to_string() }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(p_res["active_project_name"], "Alpha");
    let proj_session_id = p_res["session_id"].as_str().unwrap().to_string();
    assert_ne!(standalone_id, proj_session_id);

    // Resuming the standalone session unbinds the workspace cleanly.
    let (status, _, resumed) = call(
        "POST",
        "/api/session/resume",
        json!({ "session_id": standalone_id }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert!(resumed["active_workspace"].is_null());
    assert_eq!(resumed["standalone_sessions"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["projects"].as_array().unwrap().len(), 1);
    assert_eq!(
        resumed["projects"][0]["sessions"].as_array().unwrap().len(),
        1
    );

    let (status, _, st) = call("GET", "/api/status", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert!(st["session_workspace"].is_null());

    let (status, _, listed) = call("GET", "/api/projects", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
    let project_id = listed["projects"][0]["id"].as_str().unwrap().to_string();

    let (status, _, renamed) = call(
        "POST",
        "/api/projects/rename",
        json!({ "id": project_id, "name": "Beta" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(renamed["project"]["name"], "Beta");

    let (status, _, dirs) = call(
        "GET",
        &format!("/api/fs/dirs?path={}", dir.path().display()),
        json!({}),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert!(
        dirs["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "alpha-repo")
    );

    let (status, _, deleted) = call(
        "POST",
        "/api/projects/delete",
        json!({ "id": project_id }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(deleted["removed"], true);
}

#[tokio::test]
async fn orch_toggle_planner_executor_and_agent_switch_persist_in_session() {
    let dir = tempfile::tempdir().unwrap();
    let agents_dir = dir.path().join(".myriad/agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("reviewer.md"),
        "---\ndescription: Code reviewer\n---\nReview carefully.",
    )
    .unwrap();

    let store = myriad_core::session::SessionStore::new(dir.path().join("sessions"));
    let s1 = store.new_session_in(Some(dir.path())).unwrap();
    let mut orch = orchestrator(vec![text_round("ok")], dir.path());
    orch.replace_session(s1);
    let state = state(dir.path(), Some(orch));

    let (status, _, toggled) = call("POST", "/api/orch", json!({ "enabled": true }), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(toggled["orch_enabled"], true);
    assert_eq!(toggled["mode"], "plan");

    let (status, _, switched) =
        call("POST", "/api/orch", json!({ "agent": "reviewer" }), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(switched["agent"], "reviewer");

    let (_, _, st) = call("GET", "/api/status", json!({}), &state).await;
    assert_eq!(st["orch_enabled"], true);
    assert_eq!(st["agent"], "reviewer");
    assert!(st["agents"].as_array().unwrap().len() >= 2);
}

#[tokio::test]
async fn in_process_swarm_monitor_populates_snapshot_when_daemon_offline() {
    let dir = tempfile::tempdir().unwrap();
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider {
        scripts: StdMutex::new(VecDeque::new()),
    });
    let swarm_tool = myriad_swarm::SwarmTool::new(
        dir.path(),
        provider,
        "test-model",
        vec![],
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    let monitor = swarm_tool.monitor();
    let state = state(dir.path(), None);
    state
        .lock()
        .await
        .swarm_monitor
        .lock()
        .unwrap()
        .replace(monitor);

    // Trigger task_add via SwarmTool so the monitor has a non-empty snapshot.
    use myriad_tools::registry::Tool;
    let ctx = ToolContext::new(dir.path());
    let _ = swarm_tool
        .run(
            &ctx,
            json!({ "action": "task_add", "task_id": "t1", "title": "Inspect API" }),
        )
        .await;

    let (status, _, snap) = call("GET", "/api/swarm/snapshot?since=0", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(snap["connected"], true);
    assert_eq!(snap["source"], "session");
    assert_eq!(snap["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(snap["tasks"][0]["id"], "t1");

    // In-process worker log, diff, and steer work without a daemon.
    let (status, _, log_body) =
        call("GET", "/api/swarm/worker/t1/log?since=0", json!({}), &state).await;
    assert_eq!(status, "200 OK", "{log_body}");
    let (status, _, diff_body) = call("GET", "/api/swarm/worker/t1/diff", json!({}), &state).await;
    assert_eq!(status, "200 OK", "{diff_body}");
    let (status, _, steer_body) = call(
        "POST",
        "/api/swarm/worker/t1/steer",
        json!({ "instruction": "focus on tests" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK", "{steer_body}");
    assert_eq!(steer_body["ok"], true);
}

#[tokio::test]
async fn daemon_session_swarm_routes_snapshot_log_diff_and_action() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("myriadd.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let result = match method {
                    "session.swarm" => json!({
                        "workers": [{
                            "id": "w1",
                            "title": "Audit core",
                            "model": "gpt-5",
                            "status": "running",
                            "worktree": "in-place",
                            "paused": false,
                            "log": ["step 1", "step 2"],
                            "log_cursor": 2,
                            "diff": "--- a/x\n+++ b/x\n+ok\n",
                        }],
                        "board": [{ "seq": 1, "kind": "worker.spawned", "task_id": "w1", "message": "started" }],
                    }),
                    "session.swarm.action" => {
                        assert_eq!(req["params"]["task_id"], "w1");
                        assert_eq!(req["params"]["action"], "steer");
                        assert_eq!(req["params"]["instruction"], "hurry");
                        json!({ "delivered": true })
                    }
                    other => panic!("unexpected rpc method: {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                writer
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    });

    let orch = orchestrator(vec![], dir.path());
    let state = state(dir.path(), Some(orch));
    {
        let mut guard = state.lock().await;
        guard.daemon_attached = true;
        guard.socket_path = sock;
    }

    let (status, _, snap) = call("GET", "/api/swarm/snapshot?since=0", json!({}), &state).await;
    assert_eq!(status, "200 OK", "{snap}");
    assert_eq!(snap["source"], "daemon-session");
    assert_eq!(snap["tasks"][0]["id"], "w1");
    assert_eq!(snap["events"].as_array().unwrap().len(), 1);

    let (status, _, log_body) =
        call("GET", "/api/swarm/worker/w1/log?since=0", json!({}), &state).await;
    assert_eq!(status, "200 OK", "{log_body}");
    assert_eq!(log_body["lines"], json!(["step 1", "step 2"]));
    assert_eq!(log_body["next"], 2);

    let (status, _, diff_body) = call("GET", "/api/swarm/worker/w1/diff", json!({}), &state).await;
    assert_eq!(status, "200 OK", "{diff_body}");
    assert!(diff_body["diff"].as_str().unwrap().contains("+ok"));

    let (status, _, act_body) = call(
        "POST",
        "/api/swarm/worker/w1/steer",
        json!({ "instruction": "hurry" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK", "{act_body}");
    assert_eq!(act_body["result"]["delivered"], true);

    server.await.unwrap();
}

#[tokio::test]
async fn fork_clone_and_revert_unrevert_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("demo.txt");
    std::fs::write(&target, "v1").unwrap();

    let store = myriad_core::session::SessionStore::new(dir.path().join("sessions"));
    let s1 = store.new_session_in(Some(dir.path())).unwrap();
    let mut orch = orchestrator(
        vec![
            tool_round(
                "c1",
                "Write",
                &json!({ "path": "demo.txt", "content": "v2" }).to_string(),
            ),
            text_round("wrote v2"),
        ],
        dir.path(),
    );
    orch.replace_session(s1);
    let state = state(dir.path(), Some(orch));

    let (status, _, _) = call(
        "POST",
        "/api/chat",
        json!({ "message": "write v2" }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2");

    let (_, _, sess) = call("GET", "/api/sessions", json!({}), &state).await;
    let orig_id = sess["session_id"].as_str().unwrap().to_string();
    assert_eq!(sess["turns"].as_array().unwrap().len(), 1);
    let context = &sess["turns"][0]["context"];
    assert_eq!(context["files"], json!(["Write  demo.txt"]));
    assert_eq!(context["suggestion"][0], "Verify changes");
    let reply_id = sess["turns"][0]["reply_node_id"]
        .as_str()
        .expect("reply_node_id")
        .to_string();

    let (status, _, forked) = call(
        "POST",
        "/api/session/fork-clone",
        json!({ "node_id": reply_id }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    let fork_id = forked["session_id"].as_str().unwrap().to_string();
    assert_ne!(orig_id, fork_id);
    assert_eq!(forked["transcript"].as_array().unwrap().len(), 4);
    assert_eq!(forked["transcript"][3]["type"], "turn_footer");

    let (status, _, retry) = call(
        "POST",
        "/api/session/fork-clone",
        json!({ "before_node": forked["turns"][0]["node_id"] }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK");
    assert_eq!(retry["prefill_prompt"], "write v2");
    assert_eq!(retry["turns"], json!([]));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2");

    // Resume original session and test /revert + /unrevert
    call(
        "POST",
        "/api/session/resume",
        json!({ "session_id": orig_id }),
        &state,
    )
    .await;
    let (status, _, rev) = call("POST", "/api/session/revert", json!({ "steps": 1 }), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(rev["prefill_prompt"], "write v2");
    assert_eq!(rev["can_unrevert"], true);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v1");

    let (status, _, unrev) = call("POST", "/api/session/unrevert", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(unrev["can_unrevert"], false);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2");
}

#[tokio::test]
async fn session_diff_aggregates_checkpoint_changes_with_per_file_stats() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Tester"],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(ws)
                .args(&args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    std::fs::write(ws.join("a.txt"), "one\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["add", "-A"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["commit", "-m", "init"])
            .output()
            .unwrap()
            .status
            .success()
    );

    let scratch = ws.join(".myriad/checkpoints");
    let base = myriad_tools::CheckpointStore::capture_git_tree(ws, &scratch).expect("base tree");
    let store = myriad_core::session::SessionStore::for_workspace(ws);
    let mut tree = store.new_session().unwrap();
    let user = tree
        .append(myriad_wire::Message::user("edit a.txt"))
        .unwrap();
    tree.record_checkpoint(myriad_core::session::TurnCheckpoint {
        user_node_id: user,
        timestamp_ms: 0,
        git_tree: Some(base),
        files: Vec::new(),
        ..TurnCheckpoint::default()
    })
    .unwrap();
    let mut orch = orchestrator(vec![], ws);
    orch.replace_session(tree);
    let state = state(ws, Some(orch));

    std::fs::write(ws.join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(ws.join("b.txt"), "new\n").unwrap();

    let (status, _, value) = call("GET", "/api/session/diff", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["source"], "git_tree");
    assert!(value["diff"].as_str().unwrap().contains("+two"), "{value}");
    assert!(value["diff"].as_str().unwrap().contains("+new"), "{value}");
    let files = value["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{value}");
    let a = files.iter().find(|f| f["path"] == "a.txt").unwrap();
    assert_eq!(a["added"], 1);
    assert_eq!(a["removed"], 0);
    let b = files.iter().find(|f| f["path"] == "b.txt").unwrap();
    assert_eq!(b["status"], "added");
    assert!(value["stat"].as_str().unwrap().contains("2 files changed"));
}

#[tokio::test]
async fn session_and_status_payloads_expose_reasoning_effort() {
    let dir = tempfile::tempdir().unwrap();
    let mut orch = orchestrator(vec![], dir.path());
    orch.agent_mut().set_reasoning_effort(Some(" HIGH ".into()));
    let state = state(dir.path(), Some(orch));

    let (status, _, sessions) = call("GET", "/api/sessions", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(sessions["model_effort"], "high");
    assert!(sessions.get("model_provider").is_some());
    assert!(sessions.get("planner_effort").is_some());
    assert!(sessions.get("executor_effort").is_some());
    assert!(sessions.get("planner_provider").is_some());
    assert!(sessions.get("executor_provider").is_some());

    let (status, _, status_body) = call("GET", "/api/status", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(status_body["model_effort"], "high");
    assert!(status_body.get("model_provider").is_some());
    assert!(status_body.get("planner_effort").is_some());
    assert!(status_body.get("executor_effort").is_some());
    assert!(status_body.get("planner_provider").is_some());
    assert!(status_body.get("executor_provider").is_some());
}

#[tokio::test]
async fn session_diff_handles_empty_and_binary_files_without_misreporting() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    // Backups must live under a checkpoints root (workspace-local here).
    let backups = ws.join(".myriad").join("checkpoints");
    std::fs::create_dir_all(&backups).unwrap();

    std::fs::write(ws.join("empty.txt"), "now nonempty").unwrap();
    std::fs::write(backups.join("empty.txt"), "").unwrap();
    std::fs::write(ws.join("bin.dat"), [0xff, 0x00]).unwrap();
    std::fs::write(backups.join("bin.dat"), [0xfe, 0x00]).unwrap();
    std::fs::write(ws.join("new-empty.txt"), "local sample\n").unwrap();
    std::fs::write(backups.join("gone.txt"), "old").unwrap();

    let store = SessionStore::for_workspace(ws);
    let mut tree = store.new_session().unwrap();
    let user = tree.append(Message::user("edit files")).unwrap();
    tree.record_checkpoint(TurnCheckpoint {
        user_node_id: user,
        timestamp_ms: 0,
        git_tree: None,
        files: vec![
            FileBackup {
                rel_path: "empty.txt".into(),
                backup: Some(backups.join("empty.txt")),
            },
            FileBackup {
                rel_path: "bin.dat".into(),
                backup: Some(backups.join("bin.dat")),
            },
            FileBackup {
                rel_path: "new-empty.txt".into(),
                backup: None,
            },
            FileBackup {
                rel_path: "gone.txt".into(),
                backup: Some(backups.join("gone.txt")),
            },
        ],
        ..TurnCheckpoint::default()
    })
    .unwrap();
    let mut orch = orchestrator(vec![], ws);
    orch.replace_session(tree);
    let state = state(ws, Some(orch));

    let (status, _, value) = call("GET", "/api/session/diff", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    assert_eq!(value["source"], "checkpoint");
    let files = value["files"].as_array().unwrap();
    let file = |path: &str| files.iter().find(|file| file["path"] == path).unwrap();
    assert_eq!(file("empty.txt")["status"], "modified");
    assert_eq!(file("bin.dat")["status"], "modified");
    assert_eq!(file("new-empty.txt")["status"], "added");
    assert_eq!(file("new-empty.txt")["added"], 1);
    assert_eq!(file("new-empty.txt")["removed"], 0);
    assert_eq!(file("gone.txt")["status"], "deleted");
    assert_eq!(file("gone.txt")["added"], 0);
    assert_eq!(file("gone.txt")["removed"], 1);
    assert!(value["diff"].as_str().unwrap().contains("+local sample"));
    assert!(value["diff"].as_str().unwrap().contains("-old"));
}

#[tokio::test]
async fn session_diff_rejects_traversal_and_foreign_backups_and_counts_full_changes() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let backups = ws.join(".myriad").join("checkpoints");
    std::fs::create_dir_all(&backups).unwrap();

    // Legitimate entry: backup under the checkpoints root, 300 appended
    // lines (past the 240-line render truncation, counts must stay exact).
    let mut old = String::from("head\n");
    let mut new = String::from("head\n");
    for i in 0..300 {
        new.push_str(&format!("line{i}\n"));
    }
    old.truncate(5);
    std::fs::write(ws.join("big.txt"), &new).unwrap();
    std::fs::write(backups.join("big.txt"), &old).unwrap();

    // Traversal rel_path must be rejected outright.
    std::fs::write(backups.join("evil.txt"), "secret\n").unwrap();
    std::fs::write(dir.path().join("evil.txt"), "changed\n").unwrap();

    // Backup outside any checkpoints root must be rejected.
    std::fs::write(ws.join("foreign.txt"), "new\n").unwrap();
    std::fs::write(ws.join("outside.txt"), "old\n").unwrap();

    // Oversized backup: listed, but content skipped with a note.
    std::fs::write(ws.join("huge.txt"), "tiny\n").unwrap();
    let huge = "x".repeat(2 * 1024 * 1024 + 1);
    std::fs::write(backups.join("huge.txt"), &huge).unwrap();

    let store = SessionStore::for_workspace(ws);
    let mut tree = store.new_session().unwrap();
    let user = tree.append(Message::user("edit files")).unwrap();
    tree.record_checkpoint(TurnCheckpoint {
        user_node_id: user,
        timestamp_ms: 0,
        git_tree: None,
        files: vec![
            FileBackup {
                rel_path: "big.txt".into(),
                backup: Some(backups.join("big.txt")),
            },
            FileBackup {
                rel_path: "../evil.txt".into(),
                backup: Some(backups.join("evil.txt")),
            },
            FileBackup {
                rel_path: "foreign.txt".into(),
                backup: Some(ws.join("outside.txt")),
            },
            FileBackup {
                rel_path: "huge.txt".into(),
                backup: Some(backups.join("huge.txt")),
            },
        ],
        ..TurnCheckpoint::default()
    })
    .unwrap();
    let mut orch = orchestrator(vec![], ws);
    orch.replace_session(tree);
    let state = state(ws, Some(orch));

    let (status, _, value) = call("GET", "/api/session/diff", json!({}), &state).await;
    assert_eq!(status, "200 OK");
    let files = value["files"].as_array().unwrap();
    let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
    assert!(paths.contains(&"big.txt"), "{value}");
    assert!(!paths.contains(&"../evil.txt"), "{value}");
    assert!(!paths.contains(&"foreign.txt"), "{value}");
    let big = files.iter().find(|f| f["path"] == "big.txt").unwrap();
    assert_eq!(big["added"], 300, "{value}");
    assert_eq!(big["removed"], 0, "{value}");
    let huge_file = files.iter().find(|f| f["path"] == "huge.txt").unwrap();
    assert_eq!(huge_file["status"], "modified");
    assert_eq!(huge_file["added"], 0);
    assert!(value["diff"].as_str().unwrap().contains("2 MiB"), "{value}");
}

#[tokio::test]
async fn reopening_dual_model_session_preserves_independent_efforts_and_auto() {
    let dir = tempfile::tempdir().unwrap();
    let store = myriad_core::session::SessionStore::new(dir.path().join("sessions"));
    let mut tree = store.new_session_in(Some(dir.path())).unwrap();
    tree.flush_meta().unwrap();
    let id = tree.meta().id.clone();
    let mut orch = orchestrator(vec![], dir.path());
    orch.replace_session(tree);
    let state = state(dir.path(), Some(orch));
    {
        let mut guard = state.lock().await;
        guard.provider_config = Some(myriad_core::config::ProviderConfig {
            kind: myriad_core::config::ProviderKind::OpenAi,
            base_url: "https://api.example.com".into(),
            api_key_env: "PATH".into(),
            model: "same".into(),
            headers: Default::default(),
        });
        guard.catalog = vec![
            myriad_wire::ModelInfo::new("same").with_reasoning_efforts(["low", "high", "max"]),
        ];
    }
    let configure = |payload| call("POST", "/api/orch", payload, &state);
    let (_, _, single) =
        configure(json!({"model":{"model":"same","reasoning_effort":"high"}})).await;
    assert_eq!(single["model_effort"], "high");
    assert!(single.get("context_limit").is_some(), "{single}");
    let (_, _, dual) = configure(json!({"enabled":true,
        "planner":{"model":"same","reasoning_effort":"low"},
        "executor":{"model":"same","reasoning_effort":null}}))
    .await;
    assert_eq!(dual["planner_levels"], json!(["low", "high", "max"]));
    assert_eq!(dual["planner_effort"], "low");
    let (_, _, exec) = configure(json!({"mode":"execute"})).await;
    assert!(exec["model_effort"].is_null());
    let disk = store.open_readonly(&id).unwrap();
    let meta = disk.meta();
    assert_eq!(
        meta.model.as_ref().unwrap().reasoning_effort.as_deref(),
        Some("high")
    );
    assert_eq!(
        meta.planner.as_ref().unwrap().reasoning_effort.as_deref(),
        Some("low")
    );
    assert_eq!(meta.executor.as_ref().unwrap().reasoning_effort, None);
    let (status, _, resumed) = call(
        "POST",
        "/api/session/resume",
        json!({"session_id":id}),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK", "{resumed}");
    assert_eq!(resumed["model_effort"], "low");
    let (_, _, restored) = configure(json!({"enabled":false})).await;
    assert_eq!(restored["model_effort"], "high");
    assert!(restored["executor_effort"].is_null());
}

#[tokio::test]
async fn single_model_switch_records_model_and_effort_in_session_meta() {
    let dir = tempfile::tempdir().unwrap();
    let orch = orchestrator(vec![], dir.path());
    let state = state(dir.path(), Some(orch));
    {
        let mut guard = state.lock().await;
        guard.provider_config = Some(myriad_core::config::ProviderConfig {
            kind: myriad_core::config::ProviderKind::OpenAi,
            base_url: "https://api.example.com".into(),
            api_key_env: "PATH".into(),
            model: "gpt-5".into(),
            headers: Default::default(),
        });
    }

    let (status, _, body) = call(
        "POST",
        "/api/orch",
        json!({
            "model": {
                "model": "gpt-5",
                "reasoning_effort": "medium"
            }
        }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK", "{body}");
    assert_eq!(body["model"], "gpt-5");
    assert_eq!(body["model_effort"], "medium");

    // Switching effort to Auto (`reasoning_effort: null`) clears effort in meta too.
    let (status, _, body) = call(
        "POST",
        "/api/orch",
        json!({
            "model": {
                "model": "gpt-5",
                "reasoning_effort": null
            }
        }),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK", "{body}");
    assert_eq!(body["model"], "gpt-5");
    assert!(body["model_effort"].is_null(), "{body}");

    let guard = state.lock().await;
    let slot = guard.orchestrator.lock().await;
    let saved_meta = slot
        .as_ref()
        .unwrap()
        .agent()
        .session()
        .meta()
        .model
        .clone();
    assert_eq!(saved_meta.as_ref().map(|m| m.model.as_str()), Some("gpt-5"));
    assert_eq!(
        saved_meta
            .as_ref()
            .and_then(|m| m.reasoning_effort.as_deref()),
        None
    );
}

#[tokio::test]
async fn fs_dirs_filters_and_ranks_matches_with_total_count() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["alpha-repo", "my-alpha", "Alpha", "beta"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    let state = state(dir.path(), None);

    let (status, _, body) = call(
        "GET",
        &format!("/api/fs/dirs?path={}&q=alpha", dir.path().display()),
        json!({}),
        &state,
    )
    .await;
    assert_eq!(status, "200 OK", "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(body["truncated"], false);
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    // Exact match ("Alpha") first, then prefix ("alpha-repo"), then substring ("my-alpha").
    assert_eq!(names, vec!["Alpha", "alpha-repo", "my-alpha"]);
}
