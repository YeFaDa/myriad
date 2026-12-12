//! `web_search`: web search with zero-config DuckDuckGo fallback and optional
//! Tavily / Brave / SearXNG backends.

use async_trait::async_trait;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING};
use serde_json::{Value, json};

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};
use crate::tools::web_fetch::{
    build_http_client, decode_html_entities, html_to_text, percent_decode, percent_encode,
    read_capped_body,
};

const DEFAULT_MAX_RESULTS: usize = 5;
const MIN_RESULTS: usize = 1;
const MAX_RESULTS: usize = 10;
const MAX_SEARCH_BYTES: usize = 1024 * 1024;

pub struct WebSearch;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchResultItem {
    title: String,
    url: String,
    snippet: String,
}

#[async_trait]
impl Tool for WebSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the web and return top titles, URLs, and snippets. Automatically uses `TAVILY_API_KEY`, `BRAVE_API_KEY`, or `SEARXNG_URL` when configured, and falls back to zero-config DuckDuckGo HTML search.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query string."
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "Maximum number of results to return (default 5, range 1..=10)."
                    }
                },
                "required": ["query"]
            }),
        }
    }

    async fn run(&self, _ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(query) = input.get("query").and_then(Value::as_str) else {
            return ToolResult::error("missing `query`");
        };
        let query = query.trim();
        if query.is_empty() {
            return ToolResult::error("`query` must not be empty");
        }
        let max_results = input
            .get("max_results")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(MIN_RESULTS, MAX_RESULTS))
            .unwrap_or(DEFAULT_MAX_RESULTS);

        let client = match build_http_client() {
            Ok(c) => c,
            Err(err) => return ToolResult::error(err),
        };

        let outcome = if let Some(key) = non_empty_env("TAVILY_API_KEY") {
            search_tavily(&client, &key, query, max_results)
                .await
                .map(|items| ("Tavily", items))
        } else if let Some(key) = non_empty_env("BRAVE_API_KEY") {
            search_brave(&client, &key, query, max_results)
                .await
                .map(|items| ("Brave", items))
        } else if let Some(base) = non_empty_env("SEARXNG_URL") {
            search_searxng(&client, &base, query, max_results)
                .await
                .map(|items| ("SearXNG", items))
        } else {
            search_duckduckgo(&client, query, max_results)
                .await
                .map(|items| ("DuckDuckGo", items))
        };

        match outcome {
            Ok((backend, items)) if !items.is_empty() => {
                ToolResult::ok(format_results(query, backend, &items))
            }
            Ok((backend, _)) => ToolResult::error(format!(
                "no search results returned via {backend} for `{query}` (if rate-limited, configure TAVILY_API_KEY, BRAVE_API_KEY, or SEARXNG_URL)"
            )),
            Err(err) => ToolResult::error(err),
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn format_results(query: &str, backend: &str, items: &[SearchResultItem]) -> String {
    let mut out = format!("Search results for \"{query}\" (via {backend}):\n");
    for (idx, item) in items.iter().enumerate() {
        out.push_str(&format!("\n{}. {}\n   {}\n", idx + 1, item.title, item.url));
        if !item.snippet.is_empty() {
            out.push_str(&format!("   {}\n", item.snippet));
        }
    }
    out
}

async fn read_json_response(resp: reqwest::Response, backend: &str) -> Result<Value, String> {
    let status = resp.status();
    let mut resp = resp;
    let (bytes, _) = read_capped_body(&mut resp, MAX_SEARCH_BYTES).await?;
    let body = String::from_utf8_lossy(&bytes);
    if !status.is_success() {
        return Err(format!("{backend} returned HTTP {status}: {body}"));
    }
    serde_json::from_str(&body)
        .map_err(|err| format!("failed to parse {backend} JSON response: {err}"))
}

async fn search_tavily(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResultItem>, String> {
    let resp = client
        .post("https://api.tavily.com/search")
        .header(ACCEPT_ENCODING, "identity")
        .json(&json!({
            "api_key": api_key,
            "query": query,
            "max_results": max_results,
            "search_depth": "basic"
        }))
        .send()
        .await
        .map_err(|err| format!("Tavily request failed: {err}"))?;
    let val = read_json_response(resp, "Tavily").await?;
    Ok(parse_tavily_results(&val, max_results))
}

async fn search_brave(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResultItem>, String> {
    let url = format!(
        "https://api.search.brave.com/res/v1/web/search?q={}&count={max_results}",
        percent_encode(query)
    );
    let resp = client
        .get(&url)
        .header("X-Subscription-Token", api_key)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|err| format!("Brave Search request failed: {err}"))?;
    let val = read_json_response(resp, "Brave").await?;
    Ok(parse_brave_results(&val, max_results))
}

async fn search_searxng(
    client: &reqwest::Client,
    base_url: &str,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResultItem>, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/search?q={}&format=json", percent_encode(query));
    let resp = client
        .get(&url)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|err| format!("SearXNG request failed: {err}"))?;
    let val = read_json_response(resp, "SearXNG").await?;
    Ok(parse_searxng_results(&val, max_results))
}

async fn search_duckduckgo(
    client: &reqwest::Client,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResultItem>, String> {
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        percent_encode(query)
    );
    let mut resp = client
        .get(&url)
        .header(ACCEPT, "text/html")
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|err| format!("DuckDuckGo request failed: {err}"))?;
    let status = resp.status();
    let (bytes, _) = read_capped_body(&mut resp, MAX_SEARCH_BYTES).await?;
    let body = String::from_utf8_lossy(&bytes);
    if !status.is_success() {
        return Err(format!(
            "DuckDuckGo returned HTTP {status} (configure TAVILY_API_KEY, BRAVE_API_KEY, or SEARXNG_URL for dedicated search)"
        ));
    }
    Ok(parse_ddg_html_results(&body, max_results))
}

fn parse_tavily_results(value: &Value, max_results: usize) -> Vec<SearchResultItem> {
    extract_array_items(value.get("results"), "content", max_results)
}

fn parse_searxng_results(value: &Value, max_results: usize) -> Vec<SearchResultItem> {
    extract_array_items(value.get("results"), "content", max_results)
}

fn parse_brave_results(value: &Value, max_results: usize) -> Vec<SearchResultItem> {
    extract_array_items(value.pointer("/web/results"), "description", max_results)
}

fn extract_array_items(
    arr: Option<&Value>,
    snippet_key: &str,
    max_results: usize,
) -> Vec<SearchResultItem> {
    let Some(items) = arr.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|entry| {
            let url = entry.get("url").and_then(Value::as_str)?.trim();
            if url.is_empty() {
                return None;
            }
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or(url);
            let snippet = entry
                .get(snippet_key)
                .and_then(Value::as_str)
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            Some(SearchResultItem {
                title: title.to_string(),
                url: url.to_string(),
                snippet,
            })
        })
        .take(max_results)
        .collect()
}

fn parse_ddg_html_results(html: &str, max_results: usize) -> Vec<SearchResultItem> {
    let mut results = Vec::new();
    let mut cursor = 0usize;

    while results.len() < max_results && cursor < html.len() {
        let Some(rel) = html[cursor..].find("result__a") else {
            break;
        };
        let marker_pos = cursor + rel;
        let Some(tag_start) = html[..marker_pos].rfind('<') else {
            cursor = marker_pos + 9;
            continue;
        };
        let Some(tag_end_rel) = html[marker_pos..].find('>') else {
            break;
        };
        let tag_end = marker_pos + tag_end_rel;
        let anchor_tag = &html[tag_start..=tag_end];

        let Some(close_rel) = html[tag_end + 1..].find("</a>") else {
            cursor = tag_end + 1;
            continue;
        };
        let title_raw = &html[tag_end + 1..tag_end + 1 + close_rel];
        let title = clean_inline_html(title_raw);
        let raw_href = extract_href_attr(anchor_tag).unwrap_or_default();
        let url = unwrap_ddg_href(&decode_html_entities(&raw_href));

        let next_cursor = tag_end + 1 + close_rel + 4;
        let next_result_rel = html[next_cursor..]
            .find("result__a")
            .unwrap_or(html.len() - next_cursor);
        let block = &html[next_cursor..next_cursor + next_result_rel];
        let snippet = extract_ddg_snippet(block);

        if !url.is_empty() && !title.is_empty() {
            results.push(SearchResultItem {
                title,
                url,
                snippet,
            });
        }
        cursor = next_cursor;
    }

    results
}

fn extract_ddg_snippet(block: &str) -> String {
    let Some(pos) = block.find("result__snippet") else {
        return String::new();
    };
    let Some(gt_rel) = block[pos..].find('>') else {
        return String::new();
    };
    let start = pos + gt_rel + 1;
    let end = block[start..]
        .find("</a>")
        .or_else(|| block[start..].find("</div>"))
        .or_else(|| block[start..].find("</span>"))
        .map(|e| start + e)
        .unwrap_or(block.len());
    clean_inline_html(&block[start..end])
}

fn clean_inline_html(raw: &str) -> String {
    html_to_text(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_href_attr(tag: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("href={quote}");
        if let Some(pos) = tag.find(&needle) {
            let start = pos + needle.len();
            if let Some(end) = tag[start..].find(quote) {
                return Some(tag[start..start + end].to_string());
            }
        }
    }
    None
}

fn unwrap_ddg_href(href: &str) -> String {
    let href = href.trim();
    if let Some(pos) = href.find("uddg=") {
        let rest = &href[pos + 5..];
        let encoded = rest.split('&').next().unwrap_or(rest);
        let decoded = percent_decode(encoded);
        if !decoded.is_empty() {
            return decoded;
        }
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    href.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_tavily_brave_and_searxng_payloads() {
        let tavily = json!({
            "results": [
                { "title": "Rust", "url": "https://www.rust-lang.org", "content": "Systems\n language" }
            ]
        });
        let items = parse_tavily_results(&tavily, 5);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].snippet, "Systems language");

        let brave = json!({
            "web": {
                "results": [
                    { "title": "Tokio", "url": "https://tokio.rs", "description": "Async runtime" }
                ]
            }
        });
        assert_eq!(parse_brave_results(&brave, 5)[0].url, "https://tokio.rs");

        let searxng = json!({
            "results": [
                { "title": "A", "url": "https://a.test", "content": "one" },
                { "title": "B", "url": "https://b.test", "content": "two" }
            ]
        });
        assert_eq!(parse_searxng_results(&searxng, 1).len(), 1);
    }

    #[test]
    fn parses_duckduckgo_html_and_unwraps_uddg() {
        let html = r##"
            <div class="result">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Freqwest&amp;rut=123">reqwest &amp; docs</a>
              <a class="result__snippet" href="#">An ergonomic <b>HTTP</b> Client for Rust.</a>
            </div>
        "##;
        let items = parse_ddg_html_results(html, 5);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "reqwest & docs");
        assert_eq!(items[0].url, "https://docs.rs/reqwest");
        assert_eq!(items[0].snippet, "An ergonomic HTTP Client for Rust.");
    }

    #[tokio::test]
    async fn search_searxng_hits_local_mock_server_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"results":[{"title":"Myriad","url":"https://example.org","content":"Rust agent"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = build_http_client().unwrap();
        let items = search_searxng(&client, &format!("http://{addr}"), "myriad", 5)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        let formatted = format_results("myriad", "SearXNG", &items);
        assert!(formatted.contains("1. Myriad"), "{formatted}");
        assert!(formatted.contains("https://example.org"), "{formatted}");
    }
}
