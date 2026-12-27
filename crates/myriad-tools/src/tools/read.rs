//! `Read`: read a file range with line numbers and truncation.

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::context::ToolContext;
use crate::registry::{Tool, ToolResult, ToolSpec};

const DEFAULT_LIMIT: usize = 2000;
const MAX_LINE_LEN: usize = 2000;
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

pub struct Read;

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Read".into(),
            description:
                "Read a text file with line numbers. Supports offset/limit for large files.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path (relative to workspace or absolute/~ path)." },
                    "offset": { "type": "integer", "description": "1-based first line to return." },
                    "limit": { "type": "integer", "description": "Maximum lines to return (default 2000)." }
                },
                "required": ["path"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let Some(path) = input.get("path").and_then(Value::as_str) else {
            return ToolResult::error("missing `path`");
        };
        let path = match ctx.resolve_read(path) {
            Ok(path) => path,
            Err(error) => return ToolResult::error(error.to_string()),
        };
        // Single open + capped read: a metadata-then-read sequence races a
        // concurrently growing file past the size limit (whole file into
        // memory). Reading at most MAX+1 bytes from the opened handle makes
        // the limit hold regardless of what happens after the open.
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) => {
                return ToolResult::error(format!("cannot read `{}`: {error}", ctx.display(&path)));
            }
        };
        let mut bytes = Vec::new();
        if let Err(error) = file.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes).await {
            return ToolResult::error(format!("cannot read `{}`: {error}", ctx.display(&path)));
        }
        if bytes.len() as u64 > MAX_READ_BYTES {
            return ToolResult::error(format!(
                "cannot read `{}`: file exceeds the 16 MiB read limit",
                ctx.display(&path)
            ));
        }
        ctx.record_read_file(&path);
        if let Some((mime, dims)) = detect_image(&bytes, &path) {
            let dim_str = dims
                .map(|(w, h)| format!(", {w}x{h}"))
                .unwrap_or_default();
            return ToolResult::ok(format!(
                "Image file `{}` ({mime}, {} bytes{dim_str}). Attach images directly in the WebUI composer (paste, drop, or attach button) for visual inspection.",
                ctx.display(&path),
                bytes.len()
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        let offset = input
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let lines: Vec<&str> = text.lines().collect();
        if offset > lines.len() {
            return ToolResult::ok(format!(
                "`{}` has {} lines; offset {offset} is past the end",
                ctx.display(&path),
                lines.len()
            ));
        }
        // Saturating arithmetic: a hostile limit (u64::MAX) must not wrap
        // `end` below `offset - 1` and panic the slice.
        let end = (offset - 1).saturating_add(limit).min(lines.len());
        let mut out = String::new();
        for (index, line) in lines[offset - 1..end].iter().enumerate() {
            let number = offset + index;
            if line.len() > MAX_LINE_LEN {
                // Cut on a char boundary: byte 2000 can land inside a
                // multi-byte character.
                let mut cut = MAX_LINE_LEN;
                while cut > 0 && !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.push_str(&format!("{number:>6}\t{}\u{2026}\n", &line[..cut]));
            } else {
                out.push_str(&format!("{number:>6}\t{line}\n"));
            }
        }
        if end < lines.len() {
            out.push_str(&format!(
                "\u{2026} {} more lines (use offset={} to continue)\n",
                lines.len() - end,
                end + 1
            ));
        }
        ToolResult::ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hostile_limit_and_multibyte_line_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        // 1000 × 3-byte '€' = 3000 bytes; the 2000-byte cut lands inside a
        // char. limit = u64::MAX must saturate instead of wrapping `end`.
        std::fs::write(dir.path().join("multi.txt"), "\u{20ac}".repeat(1000)).unwrap();
        let ctx = ToolContext::new(dir.path());
        let result = Read
            .run(&ctx, json!({ "path": "multi.txt", "limit": u64::MAX }))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains('\u{2026}'), "{}", result.content);
    }

    #[tokio::test]
    async fn reads_png_header_as_metadata_instead_of_binary_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&32u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        std::fs::write(dir.path().join("shot.png"), &png).unwrap();
        let ctx = ToolContext::new(dir.path());
        let result = Read.run(&ctx, json!({ "path": "shot.png" })).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("image/png"), "{}", result.content);
        assert!(result.content.contains("64x32"), "{}", result.content);
    }
}

fn detect_image(bytes: &[u8], path: &std::path::Path) -> Option<(&'static str, Option<(u32, u32)>)> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let dims = if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some((w, h))
        } else {
            None
        };
        return Some(("image/png", dims));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", None));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let dims = if bytes.len() >= 10 {
            let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
            let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
            Some((w, h))
        } else {
            None
        };
        return Some(("image/gif", dims));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", None));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => Some(("image/png", None)),
        Some("jpg" | "jpeg") => Some(("image/jpeg", None)),
        Some("gif") => Some(("image/gif", None)),
        Some("webp") => Some(("image/webp", None)),
        _ => None,
    }
}
