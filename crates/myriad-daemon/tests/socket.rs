//! Real Unix-socket integration test for `myriadd`.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[tokio::test]
async fn json_rpc_over_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("myriadd.sock");
    let db = dir.path().join("state.db");
    let home = dir.path().join("myriad-home");
    std::fs::create_dir_all(&home).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_myriadd"))
        .env("MYRIAD_HOME", &home)
        .env("MYRIAD_SOCKET", &socket)
        .env("MYRIAD_DB", &db)
        .current_dir(dir.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "socket file mode must be 0600");
    }

    let stream = UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    writer
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"task.add\",\"params\":{\"id\":\"a\",\"title\":\"first\"}}\n",
        )
        .await
        .unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["result"]["id"], "a");

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"board.delta\",\"params\":{}}\n")
        .await
        .unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    assert!(line.contains("task.added"), "{line}");

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"daemon.health\",\"params\":{}}\n")
        .await
        .unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    let health: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(health["result"]["mode"], "agent-daemon");

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session.list\",\"params\":{}}\n")
        .await
        .unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    let list: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(list["result"]["sessions"].is_array());

    // A line over the 1 MiB cap gets -32600 and the connection stays usable.
    let mut oversized = vec![b'a'; 1024 * 1024 + 16];
    oversized.push(b'\n');
    writer.write_all(&oversized).await.unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    let too_long: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(too_long["error"]["code"], -32600, "{too_long}");

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"daemon.shutdown\",\"params\":{}}\n")
        .await
        .unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    let stop: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(stop["result"]["stopping"], true);

    let status = child.wait().await.unwrap();
    assert!(status.success());
    assert!(!socket.exists());
}
