//! End-to-end HTTP checks against a live `serve_listener` on an ephemeral port.

use std::sync::Arc;

use myriad_web::{WebState, serve_listener};
use myriad_wire::resilience::Resilience;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

async fn spawn() -> (u16, Arc<Mutex<WebState>>) {
    let dir = tempfile::tempdir().unwrap();
    let mut state = WebState::new(dir.path(), None, None, Resilience::new());
    state.vault_dir = Some(dir.path().join("vault"));
    state.socket_path = dir.path().join("myriadd.sock");
    let state = Arc::new(Mutex::new(state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        let _ = serve_listener(listener, shared).await;
    });
    (port, state)
}

/// Minimal HTTP/1.1 client: one request, read until EOF.
async fn raw(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

fn body_of(response: &str) -> &str {
    response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("")
}

#[tokio::test]
async fn serves_the_shell_over_http() {
    let (port, _state) = spawn().await;

    let response = raw(port, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.contains("Content-Type: text/html"));
    assert!(body_of(&response).contains("Myriad Hub"));

    let response = raw(
        port,
        "GET /assets/app.css HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains("text/css"));

    let response = raw(port, "GET /api/status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    let status: Value = serde_json::from_str(body_of(&response)).unwrap();
    assert_eq!(status["mode"], "offline");

    let response = raw(port, "GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 404 Not Found"));
}

#[tokio::test]
async fn streams_sse_frames_over_http() {
    let (port, _state) = spawn().await;
    let body = r#"{"message":"hello"}"#;
    let request = format!(
        "POST /api/chat/stream HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );

    let response = raw(port, &request).await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.contains("Content-Type: text/event-stream"));
    assert!(
        !response.contains("Content-Length"),
        "SSE must not be length-delimited"
    );

    let frames: Vec<Value> = body_of(&response)
        .split("\n\n")
        .filter(|frame| !frame.trim().is_empty())
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect();
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["type"], "error");
    assert!(
        frames[0]["message"]
            .as_str()
            .unwrap()
            .contains("no provider")
    );
}
