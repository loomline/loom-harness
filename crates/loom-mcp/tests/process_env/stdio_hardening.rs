use std::time::Duration;

use loom_core::ErrorKind;
use loom_mcp::{McpClient, StdioConfig, StdioTransport, Transport};
use serde_json::json;
use tempfile::tempdir;

#[tokio::test]
async fn stdio_applies_cwd_and_strips_parent_secrets_while_forwarding_allowlist() {
    let dir = tempdir().unwrap();
    let custom_cwd = dir.path().join("custom-cwd");
    std::fs::create_dir_all(&custom_cwd).unwrap();
    let script = dir.path().join("env_echo.py");
    std::fs::write(
        &script,
        r#"
import json, os, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "env", "version": "1"}}
    elif method == "tools/call":
        payload = {
            "cwd": os.getcwd(),
            "secret": os.environ.get("LOOM_TEST_STRIPPED_SECRET"),
            "allowed": os.environ.get("LOOM_TEST_ALLOWED_VAR"),
            "explicit": os.environ.get("LOOM_TEST_EXPLICIT_VAR"),
            "override": os.environ.get("LOOM_TEST_ALLOWED_VAR_OVERRIDE"),
        }
        result = {"content": [{"type": "text", "text": json.dumps(payload)}], "isError": False}
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    // SAFETY: single-threaded env setup scoped to unique test variable names.
    unsafe {
        std::env::set_var("LOOM_TEST_STRIPPED_SECRET", "must-not-leak");
        std::env::set_var("LOOM_TEST_ALLOWED_VAR", "allow-me");
        std::env::set_var("LOOM_TEST_ALLOWED_VAR_OVERRIDE", "from-parent");
    }

    let config = StdioConfig::new("python3", [script.to_string_lossy().into_owned()])
        .with_cwd(&custom_cwd)
        .with_env_allowlist(["LOOM_TEST_ALLOWED_VAR", "LOOM_TEST_ALLOWED_VAR_OVERRIDE"])
        .env("LOOM_TEST_EXPLICIT_VAR", "from-explicit")
        .env("LOOM_TEST_ALLOWED_VAR_OVERRIDE", "from-override")
        .with_request_timeout(Duration::from_secs(5));
    let client = McpClient::connect_stdio(config).await.unwrap();
    let res = client.call_tool("inspect", json!({})).await.unwrap();
    let text = match &res.content[0] {
        loom_core::ContentBlock::Text { text } => text.as_str(),
        other => panic!("unexpected content: {other:?}"),
    };
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();

    let got_cwd = std::fs::canonicalize(parsed["cwd"].as_str().unwrap()).unwrap();
    let expected_cwd = std::fs::canonicalize(&custom_cwd).unwrap();
    assert_eq!(got_cwd, expected_cwd);
    assert!(
        parsed["secret"].is_null(),
        "parent secret must be stripped: {parsed}"
    );
    assert_eq!(parsed["allowed"], "allow-me");
    assert_eq!(parsed["explicit"], "from-explicit");
    assert_eq!(parsed["override"], "from-override");

    unsafe {
        std::env::remove_var("LOOM_TEST_STRIPPED_SECRET");
        std::env::remove_var("LOOM_TEST_ALLOWED_VAR");
        std::env::remove_var("LOOM_TEST_ALLOWED_VAR_OVERRIDE");
    }
}

#[tokio::test]
async fn stdio_fails_closed_when_stdout_line_exceeds_limit() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("huge_line.py");
    std::fs::write(
        &script,
        r#"
import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("id") is not None:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"pad": "x" * 2048}}) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    let config = StdioConfig::new("python3", [script.to_string_lossy().into_owned()])
        .with_max_line_bytes(512)
        .with_request_timeout(Duration::from_secs(5));
    let transport = StdioTransport::connect(config).await.unwrap();
    let err = transport
        .request("initialize", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Upstream, "{err}");
    assert!(err.message.contains("exceeded maximum"), "{err}");
    assert!(transport.is_closed());
}

#[tokio::test]
async fn stdio_captures_stderr_ring_buffer_and_attaches_to_exit_error() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("crash_stderr.py");
    std::fs::write(
        &script,
        r#"
import sys
for i in range(10):
    sys.stderr.write(f"stderr-line-{i}\n")
sys.stderr.flush()
sys.exit(2)
"#,
    )
    .unwrap();

    let config = StdioConfig::new("python3", [script.to_string_lossy().into_owned()])
        .with_stderr_limits(4, 1024)
        .with_request_timeout(Duration::from_secs(5));
    let err = match McpClient::connect_stdio(config).await {
        Ok(_) => panic!("crashing server must fail initialize"),
        Err(err) => err,
    };
    assert!(err.message.contains("recent stderr:"), "{err}");
    assert!(
        !err.message.contains("stderr-line-0"),
        "ring must drop old lines: {err}"
    );
    assert!(
        err.message.contains("stderr-line-9"),
        "ring must keep latest lines: {err}"
    );
}
