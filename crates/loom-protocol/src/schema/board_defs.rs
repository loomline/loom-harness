use serde_json::{Map, Value};

use super::{array, non_negative_integer, object, reference, string};

pub(super) fn add_definitions(defs: &mut Map<String, Value>) {
    let mut add = |name: &str, schema: Value| {
        defs.insert(name.to_string(), schema);
    };

    add(
        "BoardSummary",
        object(
            &["board_id", "scope_id", "title"],
            vec![
                ("board_id", string()),
                ("scope_id", string()),
                ("title", string()),
                ("latest_seq", non_negative_integer()),
                ("unread_count", non_negative_integer()),
            ],
        ),
    );
    add(
        "BoardPostDto",
        object(
            &[
                "seq",
                "post_id",
                "board_id",
                "sender",
                "body",
                "created_at_ms",
            ],
            vec![
                ("seq", non_negative_integer()),
                ("post_id", string()),
                ("board_id", string()),
                ("sender", string()),
                ("recipients", array(string())),
                ("mentions", array(string())),
                ("body", string()),
                ("reply_to", non_negative_integer()),
                ("created_at_ms", non_negative_integer()),
            ],
        ),
    );
    add(
        "BoardAdjacencyEdgeDto",
        object(
            &["from", "to", "count"],
            vec![
                ("from", string()),
                ("to", string()),
                ("count", non_negative_integer()),
            ],
        ),
    );
    add(
        "BoardListParams",
        object(&["session_id"], vec![("session_id", string())]),
    );
    add(
        "BoardListResult",
        object(&[], vec![("boards", array(reference("BoardSummary")))]),
    );
    add(
        "BoardReadParams",
        object(
            &["session_id", "board_id"],
            vec![
                ("session_id", string()),
                ("board_id", string()),
                ("member_id", string()),
                ("sender", string()),
                ("mention", string()),
                ("query", string()),
                ("after_seq", non_negative_integer()),
                ("limit", non_negative_integer()),
            ],
        ),
    );
    add(
        "BoardReadResult",
        object(
            &["board_id"],
            vec![
                ("board_id", string()),
                ("posts", array(reference("BoardPostDto"))),
                ("unread_from_seq", non_negative_integer()),
                ("unread_count", non_negative_integer()),
                ("latest_seq", non_negative_integer()),
                ("adjacency", array(reference("BoardAdjacencyEdgeDto"))),
            ],
        ),
    );
    add(
        "BoardPostParams",
        object(
            &["session_id", "board_id", "body"],
            vec![
                ("session_id", string()),
                ("board_id", string()),
                ("sender", string()),
                ("body", string()),
                ("reply_to", non_negative_integer()),
            ],
        ),
    );
    add(
        "BoardPostResult",
        object(&["post"], vec![("post", reference("BoardPostDto"))]),
    );
    add(
        "BoardMarkReadParams",
        object(
            &["session_id", "board_id", "member_id", "last_read_seq"],
            vec![
                ("session_id", string()),
                ("board_id", string()),
                ("member_id", string()),
                ("last_read_seq", non_negative_integer()),
            ],
        ),
    );
    add(
        "BoardMarkReadResult",
        object(
            &["last_read_seq"],
            vec![("last_read_seq", non_negative_integer())],
        ),
    );
    add(
        "NamedArtifactEntry",
        object(
            &[
                "id",
                "scope_id",
                "name",
                "kind",
                "artifact_id",
                "byte_len",
                "media_type",
                "version",
                "created_at_ms",
            ],
            vec![
                ("id", string()),
                ("scope_id", string()),
                ("name", string()),
                ("kind", string()),
                ("artifact_id", string()),
                ("byte_len", non_negative_integer()),
                ("media_type", string()),
                ("version", non_negative_integer()),
                ("author", string()),
                ("created_at_ms", non_negative_integer()),
            ],
        ),
    );
    add(
        "ArtifactListParams",
        object(
            &["session_id"],
            vec![
                ("session_id", string()),
                ("scope_id", string()),
                ("kind", string()),
            ],
        ),
    );
    add(
        "ArtifactListResult",
        object(
            &[],
            vec![("artifacts", array(reference("NamedArtifactEntry")))],
        ),
    );
}
