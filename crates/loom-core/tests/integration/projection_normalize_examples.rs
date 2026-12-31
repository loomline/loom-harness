use loom_core::{ContentBlock, Message, Role, normalize_request_messages};
use serde_json::json;

#[test]
fn documented_normalizer_example_matches_exact_output_order() {
    let mut messages = vec![
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read_file", json!({})),
            ContentBlock::tool_call("c2", "check", json!({})),
        ]),
        Message::user("also inspect auth.rs"),
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("hook note"),
                ContentBlock::tool_result(
                    "c1",
                    Some("read_file".into()),
                    vec![ContentBlock::text("ok")],
                    false,
                ),
            ],
        ),
        Message::new(
            Role::Tool,
            vec![
                ContentBlock::tool_result(
                    "c2",
                    Some("check".into()),
                    vec![ContentBlock::text("E0308 mismatched types")],
                    true,
                ),
                ContentBlock::hint("retry hint"),
            ],
        ),
    ];

    normalize_request_messages(&mut messages);

    assert_eq!(
        messages,
        vec![
            Message::assistant(vec![
                ContentBlock::tool_call("c1", "read_file", json!({})),
                ContentBlock::tool_call("c2", "check", json!({})),
            ]),
            Message::tool_results(vec![
                ContentBlock::tool_result(
                    "c1",
                    Some("read_file".into()),
                    vec![ContentBlock::text("ok")],
                    false,
                ),
                ContentBlock::tool_result(
                    "c2",
                    Some("check".into()),
                    vec![ContentBlock::text("E0308 mismatched types")],
                    true,
                ),
            ]),
            Message::user("also inspect auth.rs"),
            Message::user("hook note"),
            Message::new(Role::User, vec![ContentBlock::hint("retry hint")]),
        ]
    );
}
