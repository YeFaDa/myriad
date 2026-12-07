//! Embedded static assets: one binary, no bundler, no CDN, no external fonts.
//!
//! `index.html` loads `app.css` and the ES modules under `assets/js/`; every
//! file is compiled into the binary with `include_str!`.

/// Application shell (`GET /`).
pub const INDEX_HTML: &str = include_str!("../assets/index.html");
/// Design tokens, layout and component styles.
pub const APP_CSS: &str = include_str!("../assets/app.css");
/// Shell controller: state, rendering and event wiring.
pub const APP_JS: &str = include_str!("../assets/js/app.js");
/// Fetch helpers and the SSE turn client.
pub const API_JS: &str = include_str!("../assets/js/api.js");
/// Minimal markdown renderer for assistant text.
pub const MARKDOWN_JS: &str = include_str!("../assets/js/markdown.js");
/// Unified-diff renderer for tool cards and the inspector.
pub const DIFF_JS: &str = include_str!("../assets/js/diff.js");
/// Brand mark used for the favicon.
pub const FAVICON_SVG: &str = include_str!("../assets/favicon.svg");

/// ES module lookup for `GET /assets/js/<name>`.
pub fn script(name: &str) -> Option<&'static str> {
    match name {
        "app.js" => Some(APP_JS),
        "api.js" => Some(API_JS),
        "markdown.js" => Some(MARKDOWN_JS),
        "diff.js" => Some(DIFF_JS),
        _ => None,
    }
}
