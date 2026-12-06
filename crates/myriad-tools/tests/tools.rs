use myriad_tools::{ToolContext, ToolRegistry};
use serde_json::json;

fn setup() -> (tempfile::TempDir, ToolContext, ToolRegistry) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let registry = ToolRegistry::core();
    (dir, ctx, registry)
}

#[tokio::test]
async fn write_read_edit_roundtrip_with_checkpoint() {
    let (_dir, ctx, registry) = setup();

    let result = registry
        .execute(
            &ctx,
            "Write",
            json!({"path": "a.txt", "content": "hello world\n"}),
        )
        .await;
    assert!(!result.is_error, "{}", result.content);

    let result = registry
        .execute(&ctx, "Read", json!({"path": "a.txt"}))
        .await;
    assert!(
        result.content.contains("1\thello world"),
        "{}",
        result.content
    );

    let result = registry
        .execute(
            &ctx,
            "Edit",
            json!({"path": "a.txt", "old_string": "world", "new_string": "rust"}),
        )
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("checkpoint"));

    let result = registry
        .execute(&ctx, "Read", json!({"path": "a.txt"}))
        .await;
    assert!(result.content.contains("hello rust"), "{}", result.content);
}

#[tokio::test]
async fn edit_rejects_ambiguous_match() {
    let (_dir, ctx, registry) = setup();
    registry
        .execute(&ctx, "Write", json!({"path": "a.txt", "content": "x\nx\n"}))
        .await;
    let result = registry
        .execute(
            &ctx,
            "Edit",
            json!({"path": "a.txt", "old_string": "x", "new_string": "y"}),
        )
        .await;
    assert!(result.is_error);
    assert!(result.content.contains("2 times"), "{}", result.content);

    let result = registry
        .execute(
            &ctx,
            "Edit",
            json!({"path": "a.txt", "old_string": "x", "new_string": "y", "replace_all": true}),
        )
        .await;
    assert!(!result.is_error);
}

#[tokio::test]
async fn glob_and_grep_find_files() {
    let (_dir, ctx, registry) = setup();
    registry
        .execute(
            &ctx,
            "Write",
            json!({"path": "src/main.rs", "content": "fn main() {}\n"}),
        )
        .await;
    registry
        .execute(
            &ctx,
            "Write",
            json!({"path": "src/lib.rs", "content": "pub fn answer() -> u32 { 42 }\n"}),
        )
        .await;
    registry
        .execute(
            &ctx,
            "Write",
            json!({"path": "README.md", "content": "# hi\n"}),
        )
        .await;

    let result = registry
        .execute(&ctx, "Glob", json!({"pattern": "**/*.rs"}))
        .await;
    assert!(result.content.contains("src/main.rs"), "{}", result.content);
    assert!(result.content.contains("src/lib.rs"), "{}", result.content);
    assert!(!result.content.contains("README.md"));

    let result = registry
        .execute(&ctx, "Grep", json!({"pattern": "answer", "glob": "*.rs"}))
        .await;
    assert!(
        result.content.contains("src/lib.rs:1:"),
        "{}",
        result.content
    );

    let result = registry
        .execute(&ctx, "Grep", json!({"pattern": "nomatch"}))
        .await;
    assert_eq!(result.content, "no matches");
}

#[tokio::test]
async fn bash_reports_output_and_exit_code() {
    let (_dir, ctx, registry) = setup();
    let result = registry
        .execute(&ctx, "Bash", json!({"command": "echo hi"}))
        .await;
    assert!(!result.is_error);
    assert!(result.content.contains("hi"), "{}", result.content);

    let result = registry
        .execute(&ctx, "Bash", json!({"command": "exit 3"}))
        .await;
    assert!(result.is_error);
    assert!(result.content.contains("exit code 3"), "{}", result.content);
}

#[tokio::test]
async fn read_rejects_escaping_path() {
    let (_dir, ctx, registry) = setup();
    let result = registry
        .execute(&ctx, "Read", json!({"path": "../outside.txt"}))
        .await;
    assert!(result.is_error);
    assert!(result.content.contains("escapes"), "{}", result.content);
}

#[tokio::test]
async fn unknown_tool_is_an_error() {
    let (_dir, ctx, registry) = setup();
    let result = registry.execute(&ctx, "Nope", json!({})).await;
    assert!(result.is_error);
}
