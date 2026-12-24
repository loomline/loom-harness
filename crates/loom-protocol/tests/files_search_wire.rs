use loom_protocol::*;
use serde_json::json;

#[test]
fn files_search_methods_are_advertised_and_protocol_version_stays_one() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(methods::FILES_SEARCH, "files/search");
    assert_eq!(methods::FILES_SEARCH_CANCEL, "files/search/cancel");
    assert_eq!(methods::ALL.len(), 42);
    assert!(methods::ALL.contains(&methods::FILES_SEARCH));
    assert!(methods::ALL.contains(&methods::FILES_SEARCH_CANCEL));
    let search_pos = methods::ALL
        .iter()
        .position(|method| *method == methods::FILES_SEARCH)
        .unwrap();
    assert_eq!(methods::ALL[search_pos + 1], methods::FILES_SEARCH_CANCEL);
    assert_eq!(DEFAULT_FILE_SEARCH_LIMIT, 50);
    assert_eq!(MAX_FILE_SEARCH_LIMIT, 200);
    assert_eq!(MAX_FILE_SEARCH_QUERY_BYTES, 512);
}

#[test]
fn files_search_params_roundtrip_defaults_and_validation() {
    let params = FileSearchParams {
        search_id: "s1".into(),
        query: "main".into(),
        limit: Some(10),
    };
    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(
        value,
        json!({"search_id": "s1", "query": "main", "limit": 10})
    );
    assert_eq!(
        serde_json::from_value::<FileSearchParams>(value).unwrap(),
        params
    );

    let minimal = FileSearchParams {
        search_id: "s1".into(),
        query: "main".into(),
        limit: None,
    };
    let value = serde_json::to_value(&minimal).unwrap();
    assert_eq!(value, json!({"search_id": "s1", "query": "main"}));
    let parsed: FileSearchParams = serde_json::from_value(value).unwrap();
    assert_eq!(parsed, minimal);
    assert_eq!(parsed.limit, None);

    let cancel = FileSearchCancelParams {
        search_id: "s1".into(),
    };
    let value = serde_json::to_value(&cancel).unwrap();
    assert_eq!(value, json!({"search_id": "s1"}));
    assert_eq!(
        serde_json::from_value::<FileSearchCancelParams>(value).unwrap(),
        cancel
    );

    // Required fields reject absent or mistyped values.
    assert!(serde_json::from_value::<FileSearchParams>(json!({"query": "main"})).is_err());
    assert!(serde_json::from_value::<FileSearchParams>(json!({"search_id": "s1"})).is_err());
    assert!(
        serde_json::from_value::<FileSearchParams>(
            json!({"search_id": "s1", "query": "main", "limit": "ten"})
        )
        .is_err()
    );
    assert!(serde_json::from_value::<FileSearchCancelParams>(json!({})).is_err());
}

#[test]
fn files_search_results_roundtrip_and_wire_shape() {
    let result = FileSearchResult {
        search_id: "s1".into(),
        query: "main".into(),
        matches: vec![FileSearchMatch {
            path: "src/main.rs".into(),
            score: 176,
            indices: vec![4, 5, 6, 7],
        }],
        truncated: true,
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value,
        json!({
            "search_id": "s1",
            "query": "main",
            "matches": [{"path": "src/main.rs", "score": 176, "indices": [4, 5, 6, 7]}],
            "truncated": true
        })
    );
    assert_eq!(
        serde_json::from_value::<FileSearchResult>(value).unwrap(),
        result
    );

    let empty: FileSearchResult =
        serde_json::from_value(json!({"search_id": "s1", "query": "none"})).unwrap();
    assert!(empty.matches.is_empty());
    assert!(!empty.truncated);
    let value = serde_json::to_value(&empty).unwrap();
    assert_eq!(value["matches"], json!([]));
    assert_eq!(value["truncated"], false);

    let cancel = FileSearchCancelResult {
        search_id: "s1".into(),
        cancelled: false,
    };
    let value = serde_json::to_value(&cancel).unwrap();
    assert_eq!(value, json!({"search_id": "s1", "cancelled": false}));
    assert_eq!(
        serde_json::from_value::<FileSearchCancelResult>(value).unwrap(),
        cancel
    );
}
