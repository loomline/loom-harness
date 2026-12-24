use loom_protocol::*;
use serde_json::json;

#[test]
fn session_unsubscribe_method_is_advertised_and_protocol_version_stays_one() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(methods::SESSION_UNSUBSCRIBE, "session/unsubscribe");
    assert_eq!(methods::ALL.len(), 42);
    assert!(methods::ALL.contains(&methods::SESSION_UNSUBSCRIBE));
    let subscribe = methods::ALL
        .iter()
        .position(|method| *method == methods::SESSION_SUBSCRIBE)
        .unwrap();
    let unsubscribe = methods::ALL
        .iter()
        .position(|method| *method == methods::SESSION_UNSUBSCRIBE)
        .unwrap();
    assert_eq!(unsubscribe, subscribe + 1);
}

#[test]
fn session_unsubscribe_params_and_result_wire_shapes() {
    let params = SessionUnsubscribeParams {
        session_id: "s1".into(),
    };
    assert_eq!(
        serde_json::to_value(&params).unwrap(),
        json!({"session_id": "s1"})
    );
    let parsed: SessionUnsubscribeParams =
        serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(parsed, params);

    for unsubscribed in [true, false] {
        let result = SessionUnsubscribeResult {
            session_id: "s1".into(),
            unsubscribed,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({"session_id": "s1", "unsubscribed": unsubscribed})
        );
        let parsed: SessionUnsubscribeResult = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, result);
    }
}
