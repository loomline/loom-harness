use loom_protocol::board::{
    ArtifactListParams, ArtifactListResult, BoardAdjacencyEdgeDto, BoardListParams,
    BoardListResult, BoardMarkReadParams, BoardMarkReadResult, BoardPostDto, BoardPostParams,
    BoardPostResult, BoardReadParams, BoardReadResult, BoardSummary, NamedArtifactEntry,
};
use loom_protocol::events::SessionEvent;
use loom_protocol::results::CommandActionKind;
use loom_protocol::{methods, protocol_schema};
use serde_json::json;

#[test]
fn board_and_artifact_wire_types_roundtrip() {
    let post = BoardPostDto {
        seq: 2,
        post_id: "post-2".to_string(),
        board_id: "team-a".to_string(),
        sender: "worker-1".to_string(),
        recipients: vec!["reviewer-1".to_string()],
        mentions: vec!["@reviewer-1".to_string()],
        body: "@reviewer-1 please check".to_string(),
        reply_to: Some(1),
        created_at_ms: 1_700_000_000_000,
    };
    let encoded = serde_json::to_value(&post).unwrap();
    let decoded: BoardPostDto = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, post);

    let list_params = BoardListParams {
        session_id: "s1".to_string(),
    };
    assert_eq!(
        serde_json::from_value::<BoardListParams>(serde_json::to_value(&list_params).unwrap())
            .unwrap(),
        list_params
    );

    let list_result = BoardListResult {
        boards: vec![BoardSummary {
            board_id: "team-a".to_string(),
            scope_id: "scope-1".to_string(),
            title: "Team A".to_string(),
            latest_seq: 2,
            unread_count: 1,
        }],
    };
    assert_eq!(
        serde_json::from_value::<BoardListResult>(serde_json::to_value(&list_result).unwrap())
            .unwrap(),
        list_result
    );

    let read_params = BoardReadParams {
        session_id: "s1".to_string(),
        board_id: "team-a".to_string(),
        member_id: Some("user".to_string()),
        sender: Some("worker-1".to_string()),
        mention: Some("reviewer-1".to_string()),
        query: Some("check".to_string()),
        after_seq: Some(1),
        limit: Some(25),
    };
    assert_eq!(
        serde_json::from_value::<BoardReadParams>(serde_json::to_value(&read_params).unwrap())
            .unwrap(),
        read_params
    );

    let read_result = BoardReadResult {
        board_id: "team-a".to_string(),
        posts: vec![post.clone()],
        unread_from_seq: Some(2),
        unread_count: 1,
        latest_seq: 2,
        adjacency: vec![BoardAdjacencyEdgeDto {
            from: "worker-1".to_string(),
            to: "reviewer-1".to_string(),
            count: 3,
        }],
    };
    assert_eq!(
        serde_json::from_value::<BoardReadResult>(serde_json::to_value(&read_result).unwrap())
            .unwrap(),
        read_result
    );

    let post_params = BoardPostParams {
        session_id: "s1".to_string(),
        board_id: "team-a".to_string(),
        sender: Some("user".to_string()),
        body: "looks good".to_string(),
        reply_to: Some(2),
    };
    assert_eq!(
        serde_json::from_value::<BoardPostParams>(serde_json::to_value(&post_params).unwrap())
            .unwrap(),
        post_params
    );
    let post_result = BoardPostResult { post: post.clone() };
    assert_eq!(
        serde_json::from_value::<BoardPostResult>(serde_json::to_value(&post_result).unwrap())
            .unwrap(),
        post_result
    );

    let mark_params = BoardMarkReadParams {
        session_id: "s1".to_string(),
        board_id: "team-a".to_string(),
        member_id: "user".to_string(),
        last_read_seq: 2,
    };
    assert_eq!(
        serde_json::from_value::<BoardMarkReadParams>(serde_json::to_value(&mark_params).unwrap())
            .unwrap(),
        mark_params
    );
    let mark_result = BoardMarkReadResult { last_read_seq: 2 };
    assert_eq!(
        serde_json::from_value::<BoardMarkReadResult>(serde_json::to_value(&mark_result).unwrap())
            .unwrap(),
        mark_result
    );

    let entry = NamedArtifactEntry {
        id: "ms-1".to_string(),
        scope_id: "scope-1".to_string(),
        name: "report.md".to_string(),
        kind: "milestone".to_string(),
        artifact_id: "a".repeat(64),
        byte_len: 42,
        media_type: "text/markdown".to_string(),
        version: 2,
        author: Some("worker-1".to_string()),
        created_at_ms: 1_700_000_000_123,
    };
    let artifact_ref = entry.artifact_ref();
    assert_eq!(artifact_ref.id, entry.artifact_id);
    assert_eq!(artifact_ref.bytes, 42);
    assert_eq!(
        artifact_ref.sha256.as_deref(),
        Some(entry.artifact_id.as_str())
    );

    let artifact_params = ArtifactListParams {
        session_id: "s1".to_string(),
        scope_id: Some("scope-1".to_string()),
        kind: Some("milestone".to_string()),
    };
    assert_eq!(
        serde_json::from_value::<ArtifactListParams>(
            serde_json::to_value(&artifact_params).unwrap()
        )
        .unwrap(),
        artifact_params
    );
    let artifact_result = ArtifactListResult {
        artifacts: vec![entry],
    };
    assert_eq!(
        serde_json::from_value::<ArtifactListResult>(
            serde_json::to_value(&artifact_result).unwrap()
        )
        .unwrap(),
        artifact_result
    );

    let event = SessionEvent::BoardPosted {
        board_id: "team-a".to_string(),
        post,
    };
    assert!(event.is_transient());
    let event_json = serde_json::to_value(&event).unwrap();
    assert_eq!(event_json["type"], "board_posted");
    assert_eq!(
        serde_json::from_value::<SessionEvent>(event_json).unwrap(),
        event
    );

    assert_eq!(
        serde_json::to_value(CommandActionKind::InspectBoard).unwrap(),
        json!("inspect_board")
    );
    assert_eq!(
        serde_json::to_value(CommandActionKind::InspectArtifacts).unwrap(),
        json!("inspect_artifacts")
    );

    let schema = protocol_schema();
    for method in [
        methods::BOARD_LIST,
        methods::BOARD_READ,
        methods::BOARD_POST,
        methods::BOARD_MARK_READ,
        methods::ARTIFACT_LIST,
    ] {
        assert!(
            schema["methods"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m == method),
            "schema missing {method}"
        );
    }
    for def in [
        "BoardSummary",
        "BoardPostDto",
        "BoardAdjacencyEdgeDto",
        "BoardListParams",
        "BoardListResult",
        "BoardReadParams",
        "BoardReadResult",
        "BoardPostParams",
        "BoardPostResult",
        "BoardMarkReadParams",
        "BoardMarkReadResult",
        "NamedArtifactEntry",
        "ArtifactListParams",
        "ArtifactListResult",
    ] {
        assert!(schema["definitions"].get(def).is_some(), "missing {def}");
    }
}
