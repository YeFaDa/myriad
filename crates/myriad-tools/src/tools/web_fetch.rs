//! `web_fetch`: fetch an HTTP/HTTPS URL and return clean readable text.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE};
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const DEFAULT_MAX_CHARS: usize = 16_000;
const MIN_MAX_CHARS: usize = 500;
const MAX_MAX_CHARS: usize = 60_000;
const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const USER_AGENT: &str = "Myriad/0.1 (coding-agent)";

pub struct WebFetch;

#[async_trait]
impl Tool for WebFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch an HTTP/HTTPS URL and return readable text (HTML stripped to clean text by default, or raw response with `raw: true`). Bounded by `max_chars`.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "HTTP or HTTPS URL to fetch."
                    },
                    "max_chars": {
                        "type": "integer",
                        "description": "Maximum characters to return (default 16000, range 500..=60000)."
                    },
                    "raw": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return raw body without HTML-to-text extraction."
                    }
                },
                "required": ["url"]
            }),
        }
    }

    async fn run(&self, _ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(url) = input.get("url").and_then(Value::as_str) else {
            return ToolResult::error("missing `url`");
        };
        let url = url.trim();
        if !is_http_url(url) {
            return ToolResult::error(format!(
                "unsupported URL scheme `{url}`: only http:// and https:// are allowed"
            ));
        }

        let max_chars = input
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(MIN_MAX_CHARS, MAX_MAX_CHARS))
            .unwrap_or(DEFAULT_MAX_CHARS);
        let raw = input.get("raw").and_then(Value::as_bool).unwrap_or(false);

        let client = match build_http_client() {
            Ok(c) => c,
            Err(err) => return ToolResult::error(err),
        };

        let mut resp = match client
            .get(url)
            .header(
                ACCEPT,
                "text/markdown, text/html, text/plain, application/json;q=0.9, */*;q=0.1",
            )
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => return ToolResult::error(format!("request failed for `{url}`: {err}")),
        };

        let final_url = resp.url().to_string();
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();

        let (bytes, byte_capped) = match read_capped_body(&mut resp, MAX_DOWNLOAD_BYTES).await {
            Ok(res) => res,
            Err(err) => return ToolResult::error(err),
        };
        let body = String::from_utf8_lossy(&bytes).into_owned();

        if !status.is_success() {
            let (preview, _) = truncate_utf8(&body, 600);
            return ToolResult::error(format!(
                "HTTP {status} for `{final_url}` ({content_type}): {preview}"
            ));
        }

        let extracted = if !raw && looks_like_html(&content_type, &body) {
            html_to_text(&body)
        } else {
            body
        };

        let (clipped, char_capped) = truncate_utf8(&extracted, max_chars);
        let mut out = format!("URL: {final_url}\nStatus: {status} ({content_type})\n\n{clipped}");
        if char_capped {
            out.push_str(&format!("\n\n\u{2026} [truncated to {max_chars} chars]"));
        } else if byte_capped {
            out.push_str("\n\n\u{2026} [response body capped at 2 MiB]");
        }
        ToolResult::ok(out)
    }
}

pub(crate) fn is_http_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub(crate) fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))
}

pub(crate) async fn read_capped_body(
    resp: &mut reqwest::Response,
    cap_bytes: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut buf = Vec::new();
    let mut capped = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| format!("failed reading response body: {err}"))?
    {
        let remaining = cap_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            capped = true;
            break;
        }
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            capped = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, capped))
}

fn looks_like_html(content_type: &str, body: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("html") || ct.contains("xhtml") {
        return true;
    }
    let head = body.trim_start();
    head.starts_with("<!DOCTYPE")
        || head.starts_with("<!doctype")
        || head.starts_with("<html")
        || head.starts_with("<HTML")
}

/// Convert HTML into clean, readable plain text.
pub(crate) fn html_to_text(html: &str) -> String {
    let title = extract_title(html);
    let cleaned = strip_ignored_blocks(html);

    let mut raw_text = String::with_capacity(cleaned.len());
    let mut chars = cleaned.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if ch == '<' {
            let mut end_idx = idx + ch.len_utf8();
            let mut terminated = false;
            for (j, c) in chars.by_ref() {
                end_idx = j + c.len_utf8();
                if c == '>' {
                    terminated = true;
                    break;
                }
            }
            if !terminated {
                // Unterminated tag at EOF: slicing `idx+1..end-1` would
                // panic or misattribute the tail. Drop it and stop.
                break;
            }
            let tag_inner = &cleaned[idx + 1..end_idx - 1];
            let tag_name = tag_inner
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches('/')
                .to_ascii_lowercase();

            match tag_name.as_str() {
                "br" | "hr" | "/p" | "/div" | "/section" | "/article" | "/main" | "/header"
                | "/footer" | "/tr" | "/h1" | "/h2" | "/h3" | "/h4" | "/h5" | "/h6" | "/li"
                | "/blockquote" | "/pre" => raw_text.push('\n'),
                "li" => raw_text.push_str("\n- "),
                "h1" => raw_text.push_str("\n# "),
                "h2" => raw_text.push_str("\n## "),
                "h3" => raw_text.push_str("\n### "),
                "p" | "div" | "blockquote" | "pre" => raw_text.push('\n'),
                _ => {}
            }
        } else {
            raw_text.push(ch);
        }
    }

    let decoded = decode_html_entities(&raw_text);
    let normalised = collapse_whitespace(&decoded);

    match title {
        Some(t) if !t.is_empty() && !normalised.starts_with(&format!("# {t}")) => {
            format!("# {t}\n\n{normalised}")
        }
        _ => normalised,
    }
}

fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = lower[after_open..].find("</title>")? + after_open;
    let raw = html[after_open..end].trim();
    let decoded = decode_html_entities(raw);
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn strip_ignored_blocks(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;

    while pos < html.len() {
        let rest_lower = &lower[pos..];
        if let Some(rel) = rest_lower.find('<') {
            out.push_str(&html[pos..pos + rel]);
            let tag_pos = pos + rel;
            let tag_rest_lower = &lower[tag_pos..];

            if tag_rest_lower.starts_with("<!--") {
                if let Some(end) = tag_rest_lower.find("-->") {
                    pos = tag_pos + end + 3;
                    continue;
                }
                break;
            }

            let ignored_end = ["script", "style", "noscript", "svg"]
                .iter()
                .find_map(|tag| {
                    let open_a = format!("<{tag}>");
                    let open_b = format!("<{tag} ");
                    if tag_rest_lower.starts_with(&open_a) || tag_rest_lower.starts_with(&open_b) {
                        let close = format!("</{tag}>");
                        Some(
                            tag_rest_lower
                                .find(&close)
                                .map(|e| tag_pos + e + close.len())
                                .unwrap_or(html.len()),
                        )
                    } else {
                        None
                    }
                });

            if let Some(next_pos) = ignored_end {
                pos = next_pos;
                continue;
            }

            out.push('<');
            pos = tag_pos + 1;
        } else {
            out.push_str(&html[pos..]);
            break;
        }
    }

    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut empty_run = 0usize;

    for raw_line in text.lines() {
        let collapsed: String = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            empty_run = 0;
            lines.push(collapsed);
        }
    }

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

pub(crate) fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';')
            && semi <= 10
        {
            let entity = &after[..semi];
            if let Some(ch) = decode_one_entity(entity) {
                out.push_str(&ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_one_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".into()),
        "lt" => Some("<".into()),
        "gt" => Some(">".into()),
        "quot" => Some("\"".into()),
        "apos" | "#39" => Some("'".into()),
        "nbsp" => Some(" ".into()),
        "mdash" => Some("—".into()),
        "ndash" => Some("–".into()),
        "hellip" => Some("…".into()),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
        }
        _ if entity.starts_with('#') => entity[1..]
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string()),
        _ => None,
    }
}

pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn truncate_utf8(text: &str, max_chars: usize) -> (String, bool) {
    for (count, (idx, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            return (text[..idx].to_string(), true);
        }
    }
    (text.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn html_to_text_tolerates_unterminated_tag() {
        // Trailing '<' with no '>' used to panic slicing idx+1..end-1.
        assert_eq!(html_to_text("hello <"), "hello");
        assert_eq!(html_to_text("hello <div class=\"x"), "hello");
        assert_eq!(html_to_text("<"), "");
    }

    #[test]
    fn html_to_text_strips_scripts_and_decodes_entities() {
        let html = r#"
            <!doctype html>
            <html>
              <head>
                <title>Rust &amp; Docs</title>
                <style>body { color: red; }</style>
                <script>alert("x")</script>
              </head>
              <body>
                <!-- hidden -->
                <h1>Overview</h1>
                <p>Hello &ldquo;world&rdquo; &mdash; 1 &lt; 2.</p>
                <ul><li>First item</li><li>Second&#39;s item</li></ul>
              </body>
            </html>
        "#;
        let text = html_to_text(html);
        assert!(text.contains("# Rust & Docs"), "{text}");
        assert!(text.contains("# Overview"), "{text}");
        assert!(text.contains("1 < 2."), "{text}");
        assert!(text.contains("- First item"), "{text}");
        assert!(text.contains("- Second's item"), "{text}");
        assert!(!text.contains("alert("), "{text}");
        assert!(!text.contains("color: red"), "{text}");
        assert!(!text.contains("hidden"), "{text}");
    }

    #[test]
    fn percent_roundtrip_and_utf8_truncation() {
        assert_eq!(percent_encode("rust async http"), "rust+async+http");
        assert_eq!(
            percent_decode("https%3A%2F%2Fexample.com%2Fa%3Fb%3D1"),
            "https://example.com/a?b=1"
        );
        let (clipped, was_clipped) = truncate_utf8("你好世界!", 3);
        assert_eq!(clipped, "你好世");
        assert!(was_clipped);
    }

    #[tokio::test]
    async fn web_fetch_reads_local_server_and_validates_scheme() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let resp = if req.starts_with("GET /missing ") {
                        "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 9\r\n\r\nnot found"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 62\r\n\r\n<html><head><title>Hi</title></head><body><p>Body</p></body></html>"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tool = WebFetch;
        let ctx = ToolContext::new(".");

        let rejected = tool.run(&ctx, json!({ "url": "file:///etc/passwd" })).await;
        assert!(rejected.is_error);

        let ok = tool
            .run(&ctx, json!({ "url": format!("http://{addr}/") }))
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("# Hi"), "{}", ok.content);
        assert!(ok.content.contains("Body"), "{}", ok.content);

        let raw = tool
            .run(
                &ctx,
                json!({ "url": format!("http://{addr}/"), "raw": true }),
            )
            .await;
        assert!(!raw.is_error, "{}", raw.content);
        assert!(raw.content.contains("<html>"), "{}", raw.content);

        let missing = tool
            .run(&ctx, json!({ "url": format!("http://{addr}/missing") }))
            .await;
        assert!(missing.is_error);
        assert!(missing.content.contains("404"), "{}", missing.content);
    }
}
