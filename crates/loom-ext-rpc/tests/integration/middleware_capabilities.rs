//! Negative regression tests verifying RPC middleware capability enforcement
//! during `AbiInitializeResult::validate`.

use std::collections::BTreeSet;

use loom_ext::abi::{CONTEXT_READ, MIDDLEWARE_REGISTER, MODEL_REQUEST, TOOL_INTERCEPT};
use loom_ext_rpc::adapter::AbiInitializeResult;
use serde_json::json;

fn caps(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn rpc_initialize_rejects_missing_middleware_data_plane_capabilities() {
    let cases = [
        ("model_call", MODEL_REQUEST, CONTEXT_READ),
        ("tool_call", TOOL_INTERCEPT, CONTEXT_READ),
    ];
    for (point, required, decoy) in cases {
        let init: AbiInitializeResult = serde_json::from_value(json!({
            "middlewares": [{ "id": "mw", "points": [point] }],
            "protocol_version": 1,
            "api_version": 1
        }))
        .unwrap();
        let err = init
            .validate("rpc-mw", &caps(&[MIDDLEWARE_REGISTER, decoy]))
            .expect_err(&format!("expected {point} without {required} to fail"));
        assert!(
            err.message.contains(required),
            "expected {required} for {point}, got: {}",
            err.message
        );
        init.validate("rpc-mw", &caps(&[MIDDLEWARE_REGISTER, required]))
            .unwrap_or_else(|e| panic!("expected {point} with {required} to pass: {}", e.message));
    }

    for point in ["compaction", "system_prompt"] {
        let init: AbiInitializeResult = serde_json::from_value(json!({
            "middlewares": [{ "id": "mw", "points": [point] }],
            "protocol_version": 1,
            "api_version": 1
        }))
        .unwrap();
        let err = init
            .validate("rpc-mw", &caps(&[MIDDLEWARE_REGISTER, CONTEXT_READ]))
            .expect_err(&format!("expected host-only {point} to fail over RPC"));
        assert!(
            err.message.contains("host-only"),
            "expected host-only rejection for {point}, got: {}",
            err.message
        );
    }

    // Bare middleware id (no declared points) fails closed requiring all points.
    let bare: AbiInitializeResult = serde_json::from_value(json!({
        "middlewares": ["bare-mw"],
        "protocol_version": 1,
        "api_version": 1
    }))
    .unwrap();
    let err = bare
        .validate(
            "rpc-bare",
            &caps(&[MIDDLEWARE_REGISTER, CONTEXT_READ, TOOL_INTERCEPT]),
        )
        .expect_err("bare RPC middleware must fail closed without model:request");
    assert!(
        err.message.contains(MODEL_REQUEST),
        "unexpected error: {}",
        err.message
    );
}
