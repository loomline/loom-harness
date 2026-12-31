use loom_core::ToolOrigin;
use loom_core::cancellation::CancellationToken;
use loom_core::error::ErrorKind;
use loom_core::message::{ContentBlock, ToolResult};
use loom_core::nested_tool::{
    DEFAULT_MAX_NESTED_TOOL_DEPTH, DEFAULT_MAX_NESTED_TOOL_RECORDS, NestedCallParent,
    NestedToolLimits, NestedToolRequest, NestedToolStatus, NestedToolTracker, ensure_not_cancelled,
};
use serde_json::json;

#[test]
fn default_limits_and_depth_checks() {
    assert_eq!(DEFAULT_MAX_NESTED_TOOL_DEPTH, 4);
    assert_eq!(DEFAULT_MAX_NESTED_TOOL_RECORDS, 64);
    let tracker = NestedToolTracker::new();
    assert_eq!(tracker.limits().max_depth, DEFAULT_MAX_NESTED_TOOL_DEPTH);
    assert_eq!(
        tracker.limits().max_records,
        DEFAULT_MAX_NESTED_TOOL_RECORDS
    );

    assert!(tracker.check_depth(0).is_ok());
    assert!(tracker.check_depth(3).is_ok());
    let error = tracker.check_depth(4).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("nested tool depth"));
}

#[test]
fn begin_generates_unique_parent_prefixed_ids_and_records_origin() {
    let tracker = NestedToolTracker::new();
    let first = tracker
        .begin(
            Some("root-call"),
            1,
            "read",
            json!({"path": "a"}),
            Some(ToolOrigin::Builtin),
        )
        .unwrap();
    let first_seq = first
        .call_id
        .rsplit(':')
        .next()
        .unwrap()
        .strip_prefix("nested-")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(first.call_id.starts_with("root-call:nested-"));
    assert_eq!(first.parent_call_id.as_deref(), Some("root-call"));
    assert_eq!(first.depth, 1);
    assert_eq!(first.tool_name, "read");
    assert_eq!(first.arguments, json!({"path": "a"}));

    let second = tracker.begin(None, 0, "echo", json!({}), None).unwrap();
    assert!(second.call_id.starts_with("nested-"));
    assert_ne!(first.call_id, second.call_id);
    let second_seq = second
        .call_id
        .trim_start_matches("nested-")
        .parse::<u64>()
        .unwrap();
    assert!(second_seq > first_seq);

    let records = tracker.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].call_id, first.call_id);
    assert_eq!(records[0].origin, Some(ToolOrigin::Builtin));
    assert_eq!(records[0].status, NestedToolStatus::Started);
    assert!(!records[0].is_error);
    assert_eq!(records[1].parent_call_id, None);
}

#[test]
fn begin_rejects_depth_at_or_beyond_limit() {
    let tracker = NestedToolTracker::new();
    let error = tracker.begin(None, 4, "read", json!({}), None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("nested tool depth"));

    let limited = NestedToolTracker::with_limits(NestedToolLimits {
        max_depth: 2,
        max_records: 8,
        max_preview_chars: 16,
    });
    assert!(limited.begin(None, 1, "read", json!({}), None).is_ok());
    assert!(limited.begin(None, 2, "read", json!({}), None).is_err());
}

#[test]
fn finish_records_status_preview_and_structured_output() {
    let tracker = NestedToolTracker::with_limits(NestedToolLimits {
        max_depth: 4,
        max_records: 8,
        max_preview_chars: 8,
    });
    let call = tracker.begin(None, 1, "read", json!({}), None).unwrap();
    let long = ToolResult::text("0123456789abcdef").with_structured_output(json!({"n": 1}));
    assert!(tracker.finish(&call.call_id, &long));
    let record = tracker.record(&call.call_id).unwrap();
    assert_eq!(record.status, NestedToolStatus::Completed);
    assert!(!record.is_error);
    assert_eq!(record.result_preview.as_deref(), Some("01234567..."));
    assert_eq!(record.structured_output, Some(json!({"n": 1})));

    let failed_call = tracker.begin(None, 1, "write", json!({}), None).unwrap();
    assert!(tracker.finish(&failed_call.call_id, &ToolResult::error("boom")));
    let record = tracker.record(&failed_call.call_id).unwrap();
    assert_eq!(record.status, NestedToolStatus::Failed);
    assert!(record.is_error);
    assert_eq!(record.result_preview.as_deref(), Some("boom"));

    let cancelled_call = tracker.begin(None, 1, "bash", json!({}), None).unwrap();
    let cancelled = ToolResult::error_kind(ErrorKind::Cancelled, "cancelled");
    assert!(tracker.finish(&cancelled_call.call_id, &cancelled));
    let record = tracker.record(&cancelled_call.call_id).unwrap();
    assert_eq!(record.status, NestedToolStatus::Cancelled);
    assert!(record.is_error);

    assert!(
        tracker.cancel(
            &tracker
                .begin(None, 1, "x", json!({}), None)
                .unwrap()
                .call_id
        )
    );
    assert!(!tracker.finish("missing", &ToolResult::text("x")));
}

#[test]
fn records_are_bounded_and_drop_oldest() {
    let tracker = NestedToolTracker::with_limits(NestedToolLimits {
        max_depth: 4,
        max_records: 3,
        max_preview_chars: 32,
    });
    let mut ids = Vec::new();
    for index in 0..5 {
        ids.push(
            tracker
                .begin(None, 1, format!("tool_{index}"), json!({}), None)
                .unwrap()
                .call_id,
        );
    }
    let records = tracker.records();
    assert_eq!(records.len(), 3);
    let names: Vec<&str> = records
        .iter()
        .map(|record| record.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["tool_2", "tool_3", "tool_4"]);
    assert!(tracker.record(&ids[0]).is_none());
    assert!(tracker.record(&ids[4]).is_some());
}

#[test]
fn request_helper_increments_parent_depth_and_enforces_override_limit() {
    let tracker = NestedToolTracker::new();
    let call = tracker
        .begin_request(NestedToolRequest {
            name: "read".into(),
            arguments: json!({}),
            parent_call_id: None,
            parent_depth: 0,
            max_depth: None,
            origin: None,
        })
        .unwrap();
    assert_eq!(call.depth, 1);
    assert_eq!(call.parent_call_id, None);

    // A child of a depth-3 call would be depth 4, beyond the tracker limit.
    let error = tracker
        .begin_request(NestedToolRequest {
            name: "read".into(),
            arguments: json!({}),
            parent_call_id: Some(call.call_id.clone()),
            parent_depth: 3,
            max_depth: None,
            origin: None,
        })
        .unwrap_err();
    assert!(error.message.contains("nested tool depth"));

    // Request-level max_depth can narrow but not widen the tracker limit.
    let narrowed = tracker
        .begin_request(NestedToolRequest {
            name: "read".into(),
            arguments: json!({}),
            parent_call_id: Some(call.call_id.clone()),
            parent_depth: 1,
            max_depth: Some(3),
            origin: None,
        })
        .unwrap();
    assert_eq!(narrowed.depth, 2);
    assert_eq!(
        narrowed.parent_call_id.as_deref(),
        Some(call.call_id.as_str())
    );
    assert!(
        tracker
            .begin_request(NestedToolRequest {
                name: "read".into(),
                arguments: json!({}),
                parent_call_id: Some(call.call_id.clone()),
                parent_depth: 1,
                max_depth: Some(2),
                origin: None,
            })
            .is_err()
    );
    assert!(
        tracker
            .begin_request(NestedToolRequest {
                name: "read".into(),
                arguments: json!({}),
                parent_call_id: Some(call.call_id.clone()),
                parent_depth: 1,
                max_depth: Some(10),
                origin: None,
            })
            .is_ok()
    );
    let parent = NestedCallParent {
        call_id: call.call_id.clone(),
        depth: call.depth,
    };
    assert_eq!(parent.depth, 1);
}

#[test]
fn cancellation_helper_reports_cancelled_and_records_round_trip_serde() {
    let token = CancellationToken::new();
    assert!(ensure_not_cancelled(&token).is_ok());
    token.cancel();
    let error = ensure_not_cancelled(&token).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);

    let tracker = NestedToolTracker::new();
    let call = tracker
        .begin(
            Some("p"),
            1,
            "read",
            json!({"x": 1}),
            Some(ToolOrigin::Mcp("s".into())),
        )
        .unwrap();
    tracker.finish(&call.call_id, &ToolResult::text("ok"));
    let record = tracker.record(&call.call_id).unwrap();
    let value = serde_json::to_value(&record).unwrap();
    assert_eq!(value["status"], json!("completed"));
    let back = serde_json::from_value(value).unwrap();
    assert_eq!(record, back);
    let call_value = serde_json::to_value(&call).unwrap();
    let call_back = serde_json::from_value(call_value).unwrap();
    assert_eq!(call, call_back);
    let preview_status: NestedToolStatus = serde_json::from_value(json!("failed")).unwrap();
    assert_eq!(preview_status, NestedToolStatus::Failed);
    let _ = ContentBlock::text("unused");
}

#[test]
fn active_depth_survives_record_eviction_and_prevents_depth_reset() {
    let tracker = NestedToolTracker::with_limits(NestedToolLimits {
        max_depth: 4,
        max_records: 2,
        max_preview_chars: 32,
    });
    tracker.register_active_call("root-call", 0);
    assert_eq!(tracker.active_depth("root-call"), Some(0));

    let c1 = tracker
        .begin_for_parent(Some("root-call"), 0, "t1", json!({}), None)
        .unwrap();
    assert_eq!(c1.depth, 1);
    let c2 = tracker
        .begin_for_parent(Some(&c1.call_id), 0, "t2", json!({}), None)
        .unwrap();
    assert_eq!(c2.depth, 2);
    let c3 = tracker
        .begin_for_parent(Some(&c2.call_id), 0, "t3", json!({}), None)
        .unwrap();
    assert_eq!(c3.depth, 3);

    // Evict c1/c2/c3 from the bounded history ring.
    let _filler_a = tracker.begin(None, 1, "fa", json!({}), None).unwrap();
    let _filler_b = tracker.begin(None, 1, "fb", json!({}), None).unwrap();
    assert!(tracker.record(&c3.call_id).is_none());

    // Even after history eviction, c3's active depth is still enforced.
    assert_eq!(tracker.active_depth(&c3.call_id), Some(3));
    let err = tracker
        .begin_for_parent(Some(&c3.call_id), 0, "t4", json!({}), None)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("nested tool depth"));

    // begin_request cannot lower depth below the active parent depth.
    let spoof_err = tracker
        .begin_request(NestedToolRequest {
            name: "t4".into(),
            arguments: json!({}),
            parent_call_id: Some(c3.call_id.clone()),
            parent_depth: 0,
            max_depth: None,
            origin: None,
        })
        .unwrap_err();
    assert_eq!(spoof_err.kind, ErrorKind::InvalidRequest);

    // Finishing clears active depth even when the history record was evicted.
    tracker.finish(&c3.call_id, &ToolResult::text("done"));
    assert_eq!(tracker.active_depth(&c3.call_id), None);
    tracker.cancel(&c2.call_id);
    assert_eq!(tracker.active_depth(&c2.call_id), None);
    tracker.unregister_active_call("root-call");
    assert_eq!(tracker.active_depth("root-call"), None);
}
