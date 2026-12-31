use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use loom_app_client::{AppClient, EventStream, ExtensionUiAction};
use loom_protocol::{PromptContent, StreamingBehavior};
use serde_json::{Value, json};
use tokio::sync::{RwLock, mpsc};
use tokio::time::timeout;

use super::scheduler::EffectScheduler;
use super::{EffectRequest, OutcomeEnvelope};
use crate::app::{RpcEffect, RpcOutcome};
use crate::run::tests::{Peer, connect_pair};

const CONNECTION: &str = "c1";

struct Fixture {
    scheduler: EffectScheduler,
    clients: Arc<RwLock<HashMap<String, AppClient>>>,
    outcomes: mpsc::UnboundedReceiver<OutcomeEnvelope>,
    peer: Peer,
    _events: EventStream,
    _client: AppClient,
}

async fn fixture() -> Fixture {
    let (client, events, peer) = connect_pair().await;
    let clients = Arc::new(RwLock::new(HashMap::from([(
        CONNECTION.to_string(),
        client.clone(),
    )])));
    let (tx, outcomes) = mpsc::unbounded_channel();
    Fixture {
        scheduler: EffectScheduler::new(clients.clone(), tx),
        clients,
        outcomes,
        peer,
        _events: events,
        _client: client,
    }
}

fn request(tab_id: u64, session_id: &str, effect: RpcEffect) -> EffectRequest {
    EffectRequest {
        tab_id,
        connection_id: CONNECTION.to_string(),
        session_id: session_id.to_string(),
        workspace: None,
        connection_gen: None,
        effect,
    }
}

fn prompt(text: &str) -> RpcEffect {
    RpcEffect::Prompt {
        prompt_id: 1,
        content: vec![PromptContent::Text {
            text: text.to_string(),
        }],
        behavior: StreamingBehavior::FollowUp,
        record_history: true,
    }
}

async fn next_request(peer: &mut Peer) -> Value {
    timeout(Duration::from_secs(5), peer.read_line())
        .await
        .expect("request was not sent while another request is pending")
        .expect("request frame")
}

async fn assert_no_request(peer: &mut Peer) {
    if let Ok(frame) = timeout(Duration::from_millis(200), peer.read_line()).await {
        panic!("unexpected request while the lane is busy: {frame:?}");
    }
}

async fn reply(peer: &mut Peer, request: &Value, result: Value) {
    peer.send(&json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
        .await;
}

async fn next_outcome(outcomes: &mut mpsc::UnboundedReceiver<OutcomeEnvelope>) -> OutcomeEnvelope {
    timeout(Duration::from_secs(5), outcomes.recv())
        .await
        .expect("outcome timeout")
        .expect("outcome")
}

#[tokio::test]
async fn extension_ui_resolve_is_sent_while_command_run_awaits_it() {
    let mut fx = fixture().await;
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::RunCommand {
            name: "pick".to_string(),
            arguments: String::new(),
        },
    ));
    let run = next_request(&mut fx.peer).await;
    assert_eq!(run["method"], "command/run");

    // The server holds command/run open until the extension UI answer
    // arrives; the resolve must reach the wire while it is still pending.
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::ExtensionUiResolve {
            session_id: "s1".to_string(),
            request_id: "ui-1".to_string(),
            action: ExtensionUiAction::Submitted,
            action_id: None,
            values: BTreeMap::new(),
        },
    ));
    let resolve = next_request(&mut fx.peer).await;
    assert_eq!(resolve["method"], "extension/ui/resolve");
    assert_eq!(resolve["params"]["request_id"], "ui-1");

    reply(
        &mut fx.peer,
        &resolve,
        json!({"request_id": "ui-1", "resolved": true}),
    )
    .await;
    reply(&mut fx.peer, &run, json!({"output": "picked"})).await;

    let mut resolved = false;
    let mut ran = false;
    for _ in 0..2 {
        let envelope = next_outcome(&mut fx.outcomes).await;
        assert_eq!(envelope.tab_id, 1);
        match envelope.outcome {
            RpcOutcome::ExtensionUiResolved { result, .. } => {
                assert!(matches!(result, Ok(ack) if ack.resolved));
                resolved = true;
            }
            RpcOutcome::CommandRun {
                session_id,
                name,
                result,
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(name, "pick");
                assert_eq!(result.expect("command result").output, "picked");
                ran = true;
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert!(resolved && ran);
}

#[tokio::test]
async fn quick_switch_permission_mode_bypasses_serial_lane_while_normal_mode_waits() {
    let mut fx = fixture().await;
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::RunCommand {
            name: "pick".to_string(),
            arguments: String::new(),
        },
    ));
    let run = next_request(&mut fx.peer).await;
    assert_eq!(run["method"], "command/run");

    // Normal SetPermissionMode stays on the serial lane behind command/run.
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::SetPermissionMode {
            mode: "auto".to_string(),
            quick_switch_id: None,
        },
    ));
    assert_no_request(&mut fx.peer).await;

    // Quick-switch SetPermissionMode executes on the control lane immediately.
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::SetPermissionMode {
            mode: "edit".to_string(),
            quick_switch_id: Some(7),
        },
    ));
    let qs = next_request(&mut fx.peer).await;
    assert_eq!(qs["method"], "session/set_permission_mode");
    assert_eq!(qs["params"]["mode"], "edit");

    reply(
        &mut fx.peer,
        &qs,
        json!({"session_id": "s1", "mode": "edit"}),
    )
    .await;
    let qs_outcome = next_outcome(&mut fx.outcomes).await;
    assert!(matches!(
        qs_outcome.outcome,
        RpcOutcome::PermissionModeSet {
            session_id,
            quick_switch_id: Some(7),
            result: Ok(mode),
        } if session_id == "s1" && mode == "edit"
    ));

    // Once command/run finishes, the queued normal SetPermissionMode proceeds.
    reply(&mut fx.peer, &run, json!({"output": "done"})).await;
    let normal = next_request(&mut fx.peer).await;
    assert_eq!(normal["method"], "session/set_permission_mode");
    assert_eq!(normal["params"]["mode"], "auto");
    reply(
        &mut fx.peer,
        &normal,
        json!({"session_id": "s1", "mode": "auto"}),
    )
    .await;

    let mut saw_run = false;
    let mut saw_normal = false;
    for _ in 0..2 {
        match next_outcome(&mut fx.outcomes).await.outcome {
            RpcOutcome::CommandRun { .. } => saw_run = true,
            RpcOutcome::PermissionModeSet {
                quick_switch_id: None,
                result: Ok(mode),
                ..
            } if mode == "auto" => saw_normal = true,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert!(saw_run && saw_normal);
}

#[tokio::test]
async fn other_tab_effects_are_not_blocked_by_slow_request() {
    let mut fx = fixture().await;
    fx.scheduler
        .submit(request(1, "s1", RpcEffect::Compact { instructions: None }));
    let compact = next_request(&mut fx.peer).await;
    assert_eq!(compact["method"], "session/compact");

    fx.scheduler.submit(request(2, "s2", RpcEffect::Cancel));
    let cancel = next_request(&mut fx.peer).await;
    assert_eq!(cancel["method"], "session/cancel");
    assert_eq!(cancel["params"]["session_id"], "s2");

    fx.scheduler.submit(request(2, "s2", prompt("hello")));
    let prompt = next_request(&mut fx.peer).await;
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(prompt["params"]["session_id"], "s2");

    reply(
        &mut fx.peer,
        &prompt,
        json!({"turn_id": "t1", "queued": false}),
    )
    .await;
    let envelope = next_outcome(&mut fx.outcomes).await;
    assert_eq!(envelope.tab_id, 2);
    assert!(matches!(
        envelope.outcome,
        RpcOutcome::Prompt { result: Ok(_), .. }
    ));
}

#[tokio::test]
async fn same_tab_effects_run_in_submission_order() {
    let mut fx = fixture().await;
    fx.scheduler.submit(request(1, "s1", prompt("first")));
    fx.scheduler.submit(request(1, "s1", prompt("second")));

    let first = next_request(&mut fx.peer).await;
    assert_eq!(first["params"]["content"][0]["text"], "first");
    assert_no_request(&mut fx.peer).await;

    reply(&mut fx.peer, &first, json!({"queued": false})).await;
    let second = next_request(&mut fx.peer).await;
    assert_eq!(second["params"]["content"][0]["text"], "second");
    reply(&mut fx.peer, &second, json!({"queued": true})).await;

    for _ in 0..2 {
        let envelope = next_outcome(&mut fx.outcomes).await;
        assert!(matches!(
            envelope.outcome,
            RpcOutcome::Prompt { result: Ok(_), .. }
        ));
    }
}

#[tokio::test]
async fn closed_lane_still_completes_queued_request() {
    let mut fx = fixture().await;
    fx.scheduler.submit(request(1, "s1", prompt("queued")));
    fx.scheduler.close_lane(1);
    let sent = next_request(&mut fx.peer).await;
    assert_eq!(sent["method"], "session/prompt");
    reply(&mut fx.peer, &sent, json!({"queued": false})).await;
    let envelope = next_outcome(&mut fx.outcomes).await;
    assert_eq!(envelope.tab_id, 1);
    fx.scheduler.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn effects_queued_for_a_removed_client_report_their_own_failure_outcome() {
    let mut fx = fixture().await;
    // A disconnect removes the client while effects are still queued.
    fx.clients.write().await.clear();
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::OpenSession {
            target: crate::app::SessionTarget::Resume("s2".to_string()),
        },
    ));
    fx.scheduler
        .submit(request(1, "s1", RpcEffect::ReloadTranscript));
    fx.scheduler.submit(request(
        1,
        "s1",
        RpcEffect::LoadHistory {
            before_entry_id: Some("e1".to_string()),
        },
    ));

    let opened = next_outcome(&mut fx.outcomes).await;
    assert!(
        matches!(opened.outcome, RpcOutcome::Opened(Err(_))),
        "a queued switch must complete its switch accounting"
    );
    let reloaded = next_outcome(&mut fx.outcomes).await;
    assert!(matches!(
        reloaded.outcome,
        RpcOutcome::Reloaded { result: Err(_), .. }
    ));
    let history = next_outcome(&mut fx.outcomes).await;
    assert!(
        matches!(history.outcome, RpcOutcome::History { result: Err(_), .. }),
        "history loading must be released on the error path"
    );
}

#[tokio::test]
async fn publish_reconnected_client_never_exposes_client_before_gen_update() {
    let mut fx = fixture().await;
    let (client2, _events2, mut peer2) = connect_pair().await;
    fx.scheduler.set_connection_gen(CONNECTION, 1).await;
    fx.clients.write().await.clear();

    let gens = fx.scheduler.connection_gens_for_test();
    {
        let gen_guard = gens.write().await;
        let mut publish = std::pin::pin!(crate::run::reconnect::publish_reconnected_client(
            &fx.scheduler,
            &fx.clients,
            CONNECTION,
            2,
            client2,
        ));
        let waker = futures_util_noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(
            publish.as_mut().poll(&mut cx).is_pending(),
            "publish must await generation lock before inserting replacement client"
        );
        assert!(
            !fx.clients.read().await.contains_key(CONNECTION),
            "replacement client must not be inserted while generation update is pending"
        );
        drop(gen_guard);
        publish.await;
    }
    assert!(fx.clients.read().await.contains_key(CONNECTION));
    assert_eq!(gens.read().await.get(CONNECTION).copied(), Some(2));

    let mut stale_req = request(1, "s1", prompt("old-gen"));
    stale_req.connection_gen = Some(1);
    fx.scheduler.submit(stale_req);
    let outcome = next_outcome(&mut fx.outcomes).await;
    match outcome.outcome {
        RpcOutcome::Prompt {
            result: Err(error), ..
        } => {
            assert!(
                error.to_string().contains("stale generation"),
                "expected stale generation error, got {error}"
            );
        }
        other => panic!("expected stale generation prompt error, got {other:?}"),
    }
    assert_no_request(&mut peer2).await;
}

fn futures_util_noop_waker() -> std::task::Waker {
    use std::task::{RawWaker, RawWakerVTable, Waker};
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn wake(_: *const ()) {}
    unsafe fn wake_by_ref(_: *const ()) {}
    unsafe fn drop_waker(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);
    // SAFETY: vtable functions are no-ops and do not dereference the null data pointer.
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}
