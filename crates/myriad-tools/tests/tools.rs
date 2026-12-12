use myriad_tools::{CheckpointStore, ToolContext, ToolRegistry};
use serde_json::json;

fn setup() -> (tempfile::TempDir, ToolContext, ToolRegistry) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path())
        .with_checkpoints(CheckpointStore::new(dir.path().join("checkpoints")));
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
async fn read_rejects_files_over_the_size_cap() {
    let (dir, ctx, registry) = setup();
    std::fs::write(
        dir.path().join("huge.txt"),
        vec![b'x'; 16 * 1024 * 1024 + 1],
    )
    .unwrap();
    let result = registry
        .execute(&ctx, "Read", json!({"path": "huge.txt"}))
        .await;
    assert!(result.is_error, "{}", result.content);
    assert!(result.content.contains("16 MiB"), "{}", result.content);
    assert!(result.content.contains("huge.txt"), "{}", result.content);
}

#[tokio::test]
async fn unknown_tool_is_an_error() {
    let (_dir, ctx, registry) = setup();
    let result = registry.execute(&ctx, "Nope", json!({})).await;
    assert!(result.is_error);
}

#[tokio::test]
async fn apply_patch_add_update_move_delete_and_atomic_validation() {
    let (_dir, ctx, registry) = setup();

    // Seed two files for update+move and delete.
    registry
        .execute(
            &ctx,
            "Write",
            json!({"path": "src/old.rs", "content": "fn alpha() {\n    let x = 1;\n}\n"}),
        )
        .await;
    registry
        .execute(
            &ctx,
            "Write",
            json!({"path": "obsolete.txt", "content": "bye\n"}),
        )
        .await;

    // 1. Atomic failure: first hunk valid, second hunk fails -> nothing on disk changes.
    let failing_patch = "\
*** Begin Patch
*** Add File: created.txt
+should not exist
*** Update File: src/old.rs
@@ fn missing_anchor
-does not exist
+replacement
*** End Patch";
    let res = registry
        .execute(&ctx, "apply_patch", json!({"patch": failing_patch}))
        .await;
    assert!(res.is_error, "{}", res.content);
    assert!(!ctx.root().join("created.txt").exists());

    // 2. Path traversal rejected cleanly.
    let escape_patch = "\
*** Begin Patch
*** Add File: ../outside.txt
+nope
*** End Patch";
    let res = registry
        .execute(&ctx, "apply_patch", json!({"patch": escape_patch}))
        .await;
    assert!(res.is_error);
    assert!(res.content.contains("escapes"), "{}", res.content);

    // 3. Full multi-file patch: add + update (with fuzzy whitespace) + move + delete.
    let patch = "\
*** Begin Patch
*** Add File: docs/note.md
+# Notes
+ok
*** Update File: src/old.rs
*** Move to: src/new.rs
@@ fn alpha() {
-    let x = 1;
+    let x = 42;
*** Delete File: obsolete.txt
*** End Patch";
    let res = registry
        .execute(&ctx, "apply_patch", json!({"patch": patch}))
        .await;
    assert!(!res.is_error, "{}", res.content);
    assert!(res.content.contains("checkpoint"), "{}", res.content);
    assert!(ctx.root().join("docs/note.md").exists());
    assert!(!ctx.root().join("src/old.rs").exists());
    assert!(!ctx.root().join("obsolete.txt").exists());
    let updated = std::fs::read_to_string(ctx.root().join("src/new.rs")).unwrap();
    assert_eq!(updated, "fn alpha() {\n    let x = 42;\n}\n");
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_preserves_executable_mode() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, ctx, registry) = setup();
    let script = dir.path().join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let result = registry
        .execute(
            &ctx,
            "apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Update File: run.sh\n@@\n-#!/bin/sh\n-echo old\n+#!/bin/sh\n+echo new\n*** End Patch"
            }),
        )
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        std::fs::metadata(script).unwrap().permissions().mode() & 0o111,
        0o111
    );
}

#[tokio::test]
async fn web_tools_are_registered_and_validate_inputs() {
    let (_dir, ctx, registry) = setup();
    let names = registry.names();
    assert!(names.contains(&"web_search".to_string()));
    assert!(names.contains(&"web_fetch".to_string()));

    let fetch_err = registry
        .execute(&ctx, "web_fetch", json!({"url": "ftp://example.com"}))
        .await;
    assert!(fetch_err.is_error);

    let search_err = registry
        .execute(&ctx, "web_search", json!({"query": "   "}))
        .await;
    assert!(search_err.is_error);
}
