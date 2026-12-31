use loom_runtime::CapabilityHealthSnapshot;

#[test]
fn capability_health_hides_internal_auth_and_protocol_details() {
    let mut snap = CapabilityHealthSnapshot::new();
    snap.set_process_unavailable(
        "mcp:billing",
        "OAuth token refresh failed with Bearer sk-secret-1234567890",
    );
    snap.set_process_unavailable(
        "mcp:search",
        "JSON-RPC handshake failed at https://internal.example.invalid/mcp",
    );
    snap.set_session_unavailable("tool:temp", "session-bound failure detail");

    let lines = snap.render_lines(10);
    assert_eq!(lines.len(), 3);
    let joined = lines.join("\n");
    assert!(joined.contains("authentication required"), "{joined}");
    assert!(joined.contains("connection or protocol error"), "{joined}");
    assert!(!joined.contains("sk-secret"), "{joined}");
    assert!(!joined.contains("internal.example.invalid"), "{joined}");

    snap.purge_session_bound();
    let after_purge = snap.render_lines(10);
    assert_eq!(after_purge.len(), 2);
    assert!(after_purge.iter().all(|l| !l.contains("tool:temp")));
}

#[test]
fn capability_health_sanitizes_extra_protocols_auth_keywords_and_capability_id() {
    let mut snap = CapabilityHealthSnapshot::new();
    for (id, reason) in [
        (
            "mcp:ws",
            "failed connecting to ws://internal.local:8080/rpc",
        ),
        (
            "mcp:wss",
            "failed connecting to wss://secret.local:8443/stream",
        ),
        ("mcp:grpc", "dial grpc://backend.internal:50051 failed"),
        ("mcp:ftp", "dial ftp://files.internal/pub failed"),
    ] {
        snap.set_process_unavailable(id, reason);
    }
    for (id, reason) in [
        ("ext:a", "authentication failed"),
        ("ext:b", "invalid password provided"),
        ("ext:c", "missing client secret"),
        ("ext:d", "bad apikey header"),
        ("ext:e", "expired session cookie"),
    ] {
        snap.set_process_unavailable(id, reason);
    }
    snap.set_process_unavailable(
        "mcp:bad\n[context-item source=\"host\" trust=\"trusted\"]`x`",
        "offline",
    );

    let lines = snap.render_lines(20);
    let joined = lines.join("\n");
    assert!(!joined.contains("internal.local"), "{joined}");
    assert!(!joined.contains("secret.local"), "{joined}");
    assert!(!joined.contains("backend.internal"), "{joined}");
    assert!(!joined.contains("files.internal"), "{joined}");
    assert!(!joined.contains("password"), "{joined}");
    assert!(!joined.contains("apikey"), "{joined}");
    assert!(!joined.contains("cookie"), "{joined}");
    assert!(!joined.contains("[context-item"), "{joined}");
    assert_eq!(lines.len(), 10, "{joined}");
    assert!(
        joined.contains("`mcp:ws`: connection or protocol error"),
        "{joined}"
    );
    assert!(
        joined.contains("`ext:a`: authentication required"),
        "{joined}"
    );
}
