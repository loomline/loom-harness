use serde_json::json;

use loom_core::streaming_json::parse_partial_json;

#[test]
fn deeply_nested_truncated_arrays_return_none_without_overflow() {
    let deep = "[".repeat(10_000);
    assert_eq!(parse_partial_json(&deep), None);
}

#[test]
fn deeply_nested_truncated_objects_return_none_without_overflow() {
    let deep = r#"{"a":"#.repeat(10_000);
    assert_eq!(parse_partial_json(&deep), None);
}

#[test]
fn nesting_within_depth_limit_still_parses_partial_values() {
    let depth = 100;
    let raw = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
    assert_eq!(
        parse_partial_json(&raw),
        Some({
            let mut value = json!(1);
            for _ in 0..depth {
                value = json!([value]);
            }
            value
        })
    );

    // A truncated prefix below the limit still repairs the missing closers.
    let truncated = format!("{}1", "[".repeat(depth));
    assert_eq!(
        parse_partial_json(&truncated),
        Some({
            let mut value = json!(1);
            for _ in 0..depth {
                value = json!([value]);
            }
            value
        })
    );
}
