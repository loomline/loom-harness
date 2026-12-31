use serde_json::{Value, json};

use loom_core::streaming_json::{StreamingJsonParser, parse_partial_json};

#[test]
fn empty_and_whitespace_buffers_yield_none_and_finish_errors() {
    let parser = StreamingJsonParser::new();
    assert_eq!(parser.partial_value(), None);
    assert!(parse_partial_json("").is_none());
    assert!(parse_partial_json("   \n\t").is_none());
    assert!(parser.finish().is_err());

    let mut parser = StreamingJsonParser::new();
    parser.push_str("  ");
    assert!(parser.partial_value().is_none());
}

#[test]
fn nested_object_streams_every_chunk_prefix() {
    let full =
        r#"{"path":"src/main.rs","options":{"line":42,"flags":["a","b"],"ok":true},"note":null}"#;
    let mut parser = StreamingJsonParser::new();
    let mut last: Option<Value> = None;
    for (offset, ch) in full.char_indices() {
        let end = offset + ch.len_utf8();
        parser.push_str(&full[offset..end]);
        let partial = parser.partial_value();
        if let Some(partial) = &partial {
            assert!(partial.is_object() || partial.is_null());
            last = Some(partial.clone());
        }
    }
    assert_eq!(
        last,
        Some(json!({
            "path": "src/main.rs",
            "options": {"line": 42, "flags": ["a", "b"], "ok": true},
            "note": null
        }))
    );
    assert_eq!(
        parser.finish().unwrap(),
        json!({
            "path": "src/main.rs",
            "options": {"line": 42, "flags": ["a", "b"], "ok": true},
            "note": null
        })
    );
}

#[test]
fn intermediate_partial_values_close_strings_and_drop_incomplete_members() {
    let mut parser = StreamingJsonParser::new();
    parser.push_str(r#"{"na"#);
    assert_eq!(parser.partial_value(), Some(json!({})));

    parser.push_str(r#"me":"loom"#);
    assert_eq!(parser.partial_value(), Some(json!({"name": "loom"})));

    parser.push_str(r#"","count":1"#);
    assert_eq!(
        parser.partial_value(),
        Some(json!({"name": "loom", "count": 1}))
    );

    parser.push_str(r#","nested":{"a":[1,2"#);
    assert_eq!(
        parser.partial_value(),
        Some(json!({"name": "loom", "count": 1, "nested": {"a": [1, 2]}}))
    );

    parser.push_str(r#"]},"empty_obj":{"#);
    assert_eq!(
        parser.partial_value(),
        Some(json!({
            "name": "loom",
            "count": 1,
            "nested": {"a": [1, 2]},
            "empty_obj": {}
        }))
    );
}

#[test]
fn arrays_stream_partial_and_final_values() {
    let mut parser = StreamingJsonParser::new();
    parser.push_str("[");
    assert_eq!(parser.partial_value(), Some(json!([])));
    parser.push_str("1, ");
    assert_eq!(parser.partial_value(), Some(json!([1])));
    parser.push_str("\"two");
    assert_eq!(parser.partial_value(), Some(json!([1, "two"])));
    parser.push_str("\", {\"k\":");
    // A nested object that has only opened its first member repairs to an
    // empty object until the value arrives.
    assert_eq!(parser.partial_value(), Some(json!([1, "two", {}])));
    parser.push_str("false}]");
    assert_eq!(
        parser.partial_value(),
        Some(json!([1, "two", {"k": false}]))
    );
    assert_eq!(parser.finish().unwrap(), json!([1, "two", {"k": false}]));
}

#[test]
fn incomplete_string_escapes_are_truncated_gracefully() {
    let mut parser = StreamingJsonParser::new();
    parser.push_str(r#"{"text":"line\n"#);
    assert_eq!(parser.partial_value(), Some(json!({"text": "line\n"})));

    let mut escaped = StreamingJsonParser::new();
    escaped.push_str(r#"{"text":"quote: \" and slash: \\"#);
    assert_eq!(
        escaped.partial_value(),
        Some(json!({"text": "quote: \" and slash: \\"}))
    );

    let mut utf8 = StreamingJsonParser::new();
    utf8.push_str(r#"{"text":"héllo"#);
    assert_eq!(utf8.partial_value(), Some(json!({"text": "héllo"})));

    let mut unicode = StreamingJsonParser::new();
    unicode.push_str(r#"{"text":"a\u00"#);
    assert_eq!(unicode.partial_value(), Some(json!({"text": "a"})));
    unicode.push_str(r#"41b"#);
    assert_eq!(unicode.partial_value(), Some(json!({"text": "aAb"})));
}

#[test]
fn unicode_surrogate_pair_becomes_scalar() {
    let mut parser = StreamingJsonParser::new();
    parser.push_str(r#"{"emoji":"\ud83d"#);
    assert_eq!(parser.partial_value(), Some(json!({"emoji": ""})));
    parser.push_str(r#"\ude0"#);
    assert_eq!(parser.partial_value(), Some(json!({"emoji": ""})));
    parser.push_str(r#"0"}"#);
    assert_eq!(parser.partial_value(), Some(json!({"emoji": "😀"})));
    assert_eq!(parser.finish().unwrap(), json!({"emoji": "😀"}));
}

#[test]
fn partial_numbers_and_literals() {
    assert_eq!(parse_partial_json("-"), None);
    assert_eq!(parse_partial_json("-12"), Some(json!(-12)));
    assert_eq!(parse_partial_json("12."), Some(json!(12)));
    assert_eq!(parse_partial_json("12.5"), Some(json!(12.5)));
    assert_eq!(parse_partial_json("1e"), Some(json!(1)));
    assert_eq!(parse_partial_json("1e+"), Some(json!(1)));
    assert_eq!(parse_partial_json("1e2"), Some(json!(100.0)));
    assert_eq!(parse_partial_json("tru"), Some(json!(true)));
    assert_eq!(parse_partial_json("fals"), Some(json!(false)));
    assert_eq!(parse_partial_json("nul"), Some(json!(null)));
    assert_eq!(parse_partial_json(r#"{"n": -"#), Some(json!({})));
    assert_eq!(
        parse_partial_json(r#"{"n": 12,"ok": tru"#),
        Some(json!({"n": 12, "ok": true}))
    );
    assert_eq!(parse_partial_json("{"), Some(json!({})));
    assert_eq!(parse_partial_json(r#"{"a":1,"#), Some(json!({"a": 1})));
}

#[test]
fn invalid_json_returns_none_without_panicking() {
    for raw in [
        "}",
        "[1 2]",
        r#"{"a" 1}"#,
        r#"{"a":}"#,
        r#"{1:2}"#,
        r#"{"a":1,}"#,
        "[1,]",
        "truex",
        "trux",
        r#""bad \q escape""#,
        "garbage",
        r#"{"a": 1} trailing"#,
    ] {
        assert!(
            parse_partial_json(raw).is_none(),
            "expected None for {raw:?}, got {:?}",
            parse_partial_json(raw)
        );
    }

    let mut parser = StreamingJsonParser::new();
    parser.push_str(r#"{"a": 1}"#);
    parser.push_str("oops");
    assert_eq!(parser.partial_value(), None);
    assert!(parser.finish().is_err());
}

#[test]
fn finish_requires_complete_json() {
    let mut parser = StreamingJsonParser::new();
    parser.push_str(r#"{"a": 1"#);
    assert_eq!(parser.partial_value(), Some(json!({"a": 1})));
    assert!(parser.finish().is_err());

    let mut parser = StreamingJsonParser::new();
    parser.push_str(r#"{"a": 1}"#);
    assert_eq!(parser.finish().unwrap(), json!({"a": 1}));
}

#[test]
fn malformed_strings_and_surrogates_are_not_completed() {
    assert!(parse_partial_json("\"a\nb\"").is_none());
    assert!(parse_partial_json("\"a\u{0001}b\"").is_none());
    assert!(parse_partial_json(r#""\uDC00""#).is_none());
    assert!(parse_partial_json(r#""\uD800A""#).is_none());
    assert!(parse_partial_json("{\u{00A0}}").is_none());

    // A truncated second escape after a high surrogate is an incomplete
    // streaming prefix, not a replacement character.
    assert_eq!(parse_partial_json(r#""\uD83D\"#), Some(json!("")));
    assert_eq!(parse_partial_json(r#""\uD83D\u"#), Some(json!("")));
}
