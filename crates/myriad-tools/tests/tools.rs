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
    let confined = ctx.with_confined_reads(true);
    let result = registry
        .execute(&confined, "Read", json!({"path": "../outside.txt"}))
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

#[tokio::test]
async fn read_glob_grep_allow_other_directories_while_write_stays_confined() {
    let (_ws, ctx, registry) = setup();
    let outside = tempfile::tempdir().unwrap();
    let outside2 = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let notes_path = outside.path().join("notes.md");
    let sibling_path = outside.path().join("sibling.txt");
    std::fs::write(&notes_path, "alpha target\nbeta\n").unwrap();
    std::fs::write(&sibling_path, "sibling\n").unwrap();

    let ctx = ctx.with_scratch_dir(scratch.path());

    // 1. Unread outside file cannot be written.
    let unread_write = registry
        .execute(
            &ctx,
            "Write",
            json!({"path": &notes_path, "content": "nope"}),
        )
        .await;
    assert!(unread_write.is_error);
    assert!(unread_write.content.contains("escapes"), "{}", unread_write.content);

    // 2. Reading notes.md unlocks editing/writing notes.md, without unlocking sibling.txt.
    let read_res = registry
        .execute(&ctx, "Read", json!({"path": &notes_path}))
        .await;
    assert!(!read_res.is_error, "{}", read_res.content);
    assert!(read_res.content.contains("alpha target"));

    let edit_res = registry
        .execute(
            &ctx,
            "Edit",
            json!({"path": &notes_path, "old_string": "alpha target", "new_string": "updated target"}),
        )
        .await;
    assert!(!edit_res.is_error, "{}", edit_res.content);

    let sibling_write = registry
        .execute(
            &ctx,
            "Write",
            json!({"path": &sibling_path, "content": "still locked"}),
        )
        .await;
    assert!(sibling_write.is_error);
    assert!(sibling_write.content.contains("escapes"), "{}", sibling_write.content);

    // 3. Glob/Grep on outside unlocks writing inside that directory.
    let glob_res = registry
        .execute(&ctx, "Glob", json!({"pattern": "*.md", "path": outside.path()}))
        .await;
    assert!(!glob_res.is_error, "{}", glob_res.content);
    assert!(glob_res.content.contains("notes.md"));

    let grep_res = registry
        .execute(&ctx, "Grep", json!({"pattern": "updated", "path": outside.path()}))
        .await;
    assert!(!grep_res.is_error, "{}", grep_res.content);
    assert!(grep_res.content.contains("updated target"));

    let new_file_write = registry
        .execute(
            &ctx,
            "Write",
            json!({"path": outside.path().join("new_file.txt"), "content": "ok\n"}),
        )
        .await;
    assert!(!new_file_write.is_error, "{}", new_file_write.content);

    // 4. Scratch dir is writable for temporary scripts/artifacts.
    let scratch_script = scratch.path().join("probe.py");
    let scratch_write = registry
        .execute(&ctx, "Write", json!({"path": scratch_script, "content": "print(1)\n"}))
        .await;
    assert!(!scratch_write.is_error, "{}", scratch_write.content);

    // 5. Another unread outside directory remains locked.
    let outside_write = registry
        .execute(
            &ctx,
            "Write",
            json!({"path": outside2.path().join("blocked.txt"), "content": "nope"}),
        )
        .await;
    assert!(outside_write.is_error);
    assert!(outside_write.content.contains("escapes"), "{}", outside_write.content);
}
