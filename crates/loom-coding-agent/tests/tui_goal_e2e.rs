#![cfg(feature = "scripting")]

mod tui_goal_support;
mod tui_support;

use std::time::Duration;

use serde_json::json;
use tui_goal_support::{GoalResponder, request_has_tools, request_text, wait_for_responder};
use tui_support::{PtyChild, PtyHarness};

fn spawn_tui(harness: &PtyHarness) -> PtyChild {
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    PtyChild::spawn(
        harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    )
}

fn quit_and_assert_restored(pty: &mut PtyChild) {
    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom exited with {status:?}\nraw tail:\n{}",
        String::from_utf8_lossy(&pty.raw)
    );
    let raw = String::from_utf8_lossy(&pty.raw);
    assert!(
        raw.contains("\x1b[?1049h"),
        "TUI did not enter the alternate screen"
    );
    assert!(
        raw.contains("\x1b[?1049l"),
        "TUI did not leave the alternate screen before exit"
    );
}

#[tokio::test]
async fn tui_goal_set_auto_continuation_and_verifier_completion() {
    let responder = GoalResponder::new();
    // Delay the first tool call so the active goal footer is observable before
    // the verifier round trip.
    responder.push_agent_tool_call_delayed(
        "call-get-goal",
        "get_goal",
        &json!({}),
        (4, 1),
        Duration::from_millis(500),
    );
    responder.push_agent_text("working on release", (2, 1));
    responder.push_agent_text("release complete", (3, 1));
    responder.push_verifier_text(
        r#"{"passed":false,"next_action":"VERIFY_NEXT_ACTION"}"#,
        (5, 2),
    );
    responder.push_verifier_text(r#"{"passed":true}"#, (2, 1));

    let (harness, _server) = PtyHarness::new_with_responder(responder.clone(), "").await;
    let mut pty = spawn_tui(&harness);
    pty.wait_for_screen("mock-model");

    pty.send(b"/goal set ship the release\r");
    pty.wait_for_screen("Goal set: ship the release");
    pty.wait_for_screen("goal: active");
    pty.wait_for_screen("working on release");
    pty.wait_for_screen("release complete");
    pty.wait_for_screen("goal: complete 22 tok 5t");

    assert_eq!(responder.agent_count(), 3);
    assert_eq!(responder.verifier_count(), 2);
    let agent_requests = responder.agent_requests();
    assert!(
        agent_requests.iter().all(request_has_tools),
        "agent turns must carry tools"
    );
    let first_text = request_text(&agent_requests[0]);
    assert!(first_text.contains("ship the release"));
    assert!(first_text.contains("Continue working toward the active goal."));
    let continuation_text = request_text(&agent_requests[2]);
    assert!(
        continuation_text.contains("VERIFY_NEXT_ACTION"),
        "automatic continuation must carry the verifier next_action:\n{continuation_text}"
    );
    assert!(continuation_text.contains("Verifier next action"));
    for request in responder.verifier_requests() {
        assert!(!request_has_tools(&request), "verifier must be tool-less");
        assert!(request_text(&request).contains("ship the release"));
    }

    quit_and_assert_restored(&mut pty);
}

#[tokio::test]
async fn tui_goal_cancel_pauses_and_resume_completes() {
    let responder = GoalResponder::new();
    responder.push_agent_text_delayed("never delivered", (1, 1), Duration::from_secs(2));
    responder.push_agent_text("resumed work", (2, 1));
    responder.push_verifier_text(r#"{"passed":true}"#, (1, 1));

    let (harness, _server) = PtyHarness::new_with_responder(responder.clone(), "").await;
    let mut pty = spawn_tui(&harness);
    pty.wait_for_screen("mock-model");

    pty.send(b"/goal set pause goal\r");
    pty.wait_for_screen("Goal set: pause goal");
    pty.wait_for_screen("goal: active");
    pty.wait_for_screen("working");
    wait_for_responder(
        &mut pty,
        "delayed agent request",
        |responder| responder.agent_count() >= 1,
        &responder,
    );

    // Esc cancels the active turn; Ctrl+C only clears input or arms quit.
    pty.send(&[0x1b]);
    pty.wait_until("goal paused and idle after cancel", |screen| {
        screen.contains("goal: paused") && !screen.contains("working")
    });
    assert!(
        pty.screen_text().contains("goal: paused 0 tok 1t"),
        "screen:\n{}",
        pty.screen_text()
    );
    assert_eq!(responder.agent_count(), 1);
    assert_eq!(responder.verifier_count(), 0);

    // Resume must clear the host's post-interrupt gate and start a new turn.
    pty.send(b"/goal resume\r");
    pty.wait_for_screen("Goal resumed.");
    pty.wait_for_screen("resumed work");
    pty.wait_for_screen("goal: complete 5 tok 3t");

    assert_eq!(responder.agent_count(), 2);
    assert_eq!(responder.verifier_count(), 1);
    let agent_requests = responder.agent_requests();
    assert!(agent_requests.iter().all(request_has_tools));
    let continuation_text = request_text(&agent_requests[1]);
    assert!(continuation_text.contains("pause goal"));
    assert!(continuation_text.contains("Continue working toward the active goal."));
    let verifier_requests = responder.verifier_requests();
    assert!(!request_has_tools(&verifier_requests[0]));
    assert!(request_text(&verifier_requests[0]).contains("pause goal"));

    quit_and_assert_restored(&mut pty);
}

#[tokio::test]
async fn tui_goal_budget_limit_stops_and_resume_after_budget_increase_completes() {
    let responder = GoalResponder::new();
    responder.push_agent_tool_call(
        "call-create-goal",
        "create_goal",
        &json!({"objective": "budget goal", "token_budget": 3}),
        (1, 1),
    );
    responder.push_agent_text("budget work done", (2, 2));
    responder.push_agent_text("budget resumed", (2, 1));
    responder.push_verifier_text(r#"{"passed":true}"#, (1, 1));

    let (harness, _server) = PtyHarness::new_with_responder(responder.clone(), "").await;
    let mut pty = spawn_tui(&harness);
    pty.wait_for_screen("mock-model");

    pty.send(b"start a budget goal\r");
    pty.wait_for_screen("budget work done");
    pty.wait_for_screen("goal: budget_limited 4/3 tok 1t budget");
    pty.wait_until("budget-limited goal idle", |screen| {
        screen.contains("goal: budget_limited") && !screen.contains("working")
    });
    pty.drain(Duration::from_millis(250));
    assert_eq!(responder.agent_count(), 2);
    assert_eq!(responder.verifier_count(), 0);
    assert!(pty.screen_text().contains("goal: budget_limited"));

    pty.send(b"/goal budget 100\r");
    pty.wait_for_screen("Goal budget set to 100; budget_limited 4/100 tok 1t budget");
    pty.send(b"/goal resume\r");
    pty.wait_for_screen("Goal resumed.");
    pty.wait_for_screen("budget resumed");
    pty.wait_for_screen("goal: complete 9/100 tok 3t");

    assert_eq!(responder.agent_count(), 3);
    assert_eq!(responder.verifier_count(), 1);
    let agent_requests = responder.agent_requests();
    assert!(agent_requests.iter().all(request_has_tools));
    let continuation_text = request_text(&agent_requests[2]);
    assert!(continuation_text.contains("budget goal"));
    assert!(continuation_text.contains("Continue working toward the active goal."));
    let verifier_requests = responder.verifier_requests();
    assert!(!request_has_tools(&verifier_requests[0]));
    assert!(request_text(&verifier_requests[0]).contains("budget goal"));

    quit_and_assert_restored(&mut pty);
}
