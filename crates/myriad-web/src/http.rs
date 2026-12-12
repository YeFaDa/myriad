//! Minimal HTTP/1.1 plumbing: request parsing plus buffered and streaming
//! (Server-Sent Events) responses.
//!
//! One request per connection and `Connection: close` on every response, so a
//! slow or wedged reader can never block the accept loop.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

/// Largest request body accepted (the UI only ever posts small JSON).
pub const MAX_BODY: usize = 4 * 1024 * 1024;
/// Longest a client may take to finish sending request headers and body.
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest a single socket write may stall before the client is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on request headers read before the connection is abandoned.
const MAX_HEADERS: usize = 128;

/// Failure while reading and parsing an incoming HTTP request.
#[derive(Debug)]
pub enum ReadError {
    Timeout,
    PayloadTooLarge,
    Io(anyhow::Error),
}

/// One parsed request line, query string and body.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// Build a request from raw parts (`target` may carry a query string).
    pub fn new(method: impl Into<String>, target: &str, body: Vec<u8>) -> Self {
        let (path, query) = split_target(target);
        Self {
            method: method.into(),
            path,
            query,
            body,
        }
    }

    /// Body decoded as JSON, or `null` when it is not valid JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// First value of a query parameter.
    pub fn query_str(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Query parameter parsed as an unsigned integer.
    pub fn query_u64(&self, name: &str) -> Option<u64> {
        self.query_str(name).and_then(|value| value.parse().ok())
    }
}

/// Split `path?query` and percent-decode both halves.
pub fn split_target(target: &str) -> (String, Vec<(String, String)>) {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let pairs = query
        .map(|query| {
            query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| match pair.split_once('=') {
                    Some((key, value)) => (percent_decode(key), percent_decode(value)),
                    None => (percent_decode(pair), String::new()),
                })
                .collect()
        })
        .unwrap_or_default();
    (percent_decode(path), pairs)
}

/// Percent-decoded, non-empty path segments (`/api/status` -> `["api","status"]`).
pub fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode)
        .collect()
}

/// Decode `%XX` escapes; malformed escapes are kept verbatim.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Read one request from `stream`; `None` when the peer closed immediately.
pub async fn read_request(stream: &mut TcpStream) -> Result<Option<Request>, ReadError> {
    read_request_with_timeout(stream, READ_TIMEOUT).await
}

/// Read one request from `stream` with an explicit overall `timeout`.
pub async fn read_request_with_timeout(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<Option<Request>, ReadError> {
    let read_op = async {
        let mut reader = BufReader::new(&mut *stream);
        let mut request_line = String::new();
        if reader
            .read_line(&mut request_line)
            .await
            .map_err(|err| ReadError::Io(err.into()))?
            == 0
        {
            return Ok(None);
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("GET").to_string();
        let target = parts.next().unwrap_or("/").to_string();

        let mut content_length = 0usize;
        for _ in 0..MAX_HEADERS {
            let mut header = String::new();
            if reader
                .read_line(&mut header)
                .await
                .map_err(|err| ReadError::Io(err.into()))?
                == 0
            {
                break;
            }
            if header == "\r\n" || header == "\n" || header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }

        if content_length > MAX_BODY {
            return Err(ReadError::PayloadTooLarge);
        }

        let mut body = vec![0u8; content_length];
        if !body.is_empty() {
            reader
                .read_exact(&mut body)
                .await
                .map_err(|err| ReadError::Io(err.into()))?;
        }
        let (path, query) = split_target(&target);
        Ok(Some(Request {
            method,
            path,
            query,
            body,
        }))
    };

    match tokio::time::timeout(timeout, read_op).await {
        Ok(res) => res,
        Err(_) => Err(ReadError::Timeout),
    }
}

/// A response is either fully buffered or a live chunk stream (SSE).
pub enum Response {
    Full {
        status: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    },
    Stream {
        status: &'static str,
        content_type: &'static str,
        chunks: mpsc::UnboundedReceiver<String>,
    },
}

impl Response {
    pub fn full(
        status: &'static str,
        content_type: &'static str,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self::Full {
            status,
            content_type,
            body: body.into(),
        }
    }

    /// JSON response body.
    pub fn json(status: &'static str, value: Value) -> Self {
        Self::full(
            status,
            "application/json; charset=utf-8",
            serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
        )
    }

    /// Error-shaped JSON response (`{"error": "..."}`).
    pub fn error(status: &'static str, message: impl Into<String>) -> Self {
        Self::json(status, serde_json::json!({ "error": message.into() }))
    }

    /// Chunked response; the connection closes when `chunks` is exhausted.
    pub fn stream(
        status: &'static str,
        content_type: &'static str,
        chunks: mpsc::UnboundedReceiver<String>,
    ) -> Self {
        Self::Stream {
            status,
            content_type,
            chunks,
        }
    }
}

/// One Server-Sent Events frame carrying a single JSON payload.
pub fn sse_frame<T: Serialize>(payload: &T) -> String {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{\"type\":\"error\"}".into());
    format!("data: {data}\n\n")
}

/// Write a response and close the connection.
///
/// Streaming responses have no `Content-Length`; a stalled write aborts the
/// connection so a slow client can never hold a worker thread hostage.
pub async fn write_response(stream: &mut TcpStream, response: Response) -> anyhow::Result<()> {
    match response {
        Response::Full {
            status,
            content_type,
            body,
        } => {
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let write = async {
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(&body).await?;
                stream.flush().await
            };
            match tokio::time::timeout(WRITE_TIMEOUT, write).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => return Ok(()),
            }
        }
        Response::Stream {
            status,
            content_type,
            mut chunks,
        } => {
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).await?;
            while let Some(chunk) = chunks.recv().await {
                let write = async {
                    stream.write_all(chunk.as_bytes()).await?;
                    stream.flush().await
                };
                match tokio::time::timeout(WRITE_TIMEOUT, write).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return Err(error.into()),
                    // Client is not draining the socket: drop the connection.
                    Err(_) => break,
                }
            }
        }
    }
    let _ = stream.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_decodes_targets() {
        let (path, query) = split_target("/api/swarm/worker/a%20b/log?since=12&flag");
        assert_eq!(path, "/api/swarm/worker/a b/log");
        assert_eq!(query[0], ("since".into(), "12".into()));
        assert_eq!(query[1], ("flag".into(), String::new()));
        assert_eq!(segments("/api/status/"), vec!["api", "status"]);
        assert_eq!(percent_decode("a%2Fb%zz"), "a/b%zz");
    }

    #[test]
    fn sse_frames_are_single_line_and_terminated() {
        let frame = sse_frame(&serde_json::json!({"type": "text", "text": "a\nb"}));
        assert!(frame.starts_with("data: {"));
        assert!(frame.ends_with("\n\n"));
        assert_eq!(
            frame.matches('\n').count(),
            2,
            "payload must stay on one line"
        );
    }

    #[tokio::test]
    async fn read_request_times_out_on_stalled_peer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let (mut server_stream, _) = listener.accept().await.unwrap();

        let err = read_request_with_timeout(&mut server_stream, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, ReadError::Timeout));
    }

    #[tokio::test]
    async fn read_request_rejects_oversized_content_length() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (mut server_stream, _) = listener.accept().await.unwrap();

        client
            .write_all(b"POST /api/chat HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n")
            .await
            .unwrap();
        client.flush().await.unwrap();

        let err = read_request_with_timeout(&mut server_stream, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, ReadError::PayloadTooLarge));
    }
}
