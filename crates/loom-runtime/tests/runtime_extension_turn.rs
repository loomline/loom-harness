mod extension_support;
mod session_support;

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Message, ModelEvent,
    ModelProvider, Role,
};
use loom_ext::{
    Generation, InputDelivery, InputOutcome, InputRefusal, JobStatus, ModelCompleteRequest,
    RuntimeInputRequest,
};
use loom_runtime::{RuntimeHooks, RuntimeSession, SessionOptions};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;

use extension_support::{HangingProvider, RecordingFactory, snapshot_with_extension};
use session_support::{TestEnv, bypass_config};

fn request(trigger: &str, delivery: InputDelivery, key: &str, text: &str) -> RuntimeInputRequest {
    RuntimeInputRequest::new(trigger, delivery, key, AgentInput::text(text))
}

fn start_with(
    env: &TestEnv,
    provider: Arc<dyn ModelProvider>,
    options: SessionOptions,
) -> RuntimeSession {
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap()
}

fn optioned_with_factory(env: &TestEnv, factory: Arc<RecordingFactory>) -> SessionOptions {
    env.options()
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_factory(factory)
}

fn snapshot() -> Arc<loom_ext::ExtensionSnapshot> {
    snapshot_with_extension("fake-ext", 1, |_| {})
}

fn scripted_provider(responses: Vec<Message>) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(
        responses
            .into_iter()
            .map(|message| vec![ModelEvent::Message(message)])
            .collect(),
    ))
}

fn contains_text(message: &Message, text: &str) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text: block_text } if block_text == text))
}

fn is_plain_user_message(entry: &loom_session::SessionEntry, text: &str) -> bool {
    matches!(
        &entry.kind,
        EntryKind::Message { message }
            if message.role == Role::User && contains_text(message, text)
    )
}

#[tokio::test]
async fn steered_extension_input_reaches_next_model_call_without_duplicate_entry() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![
        Message::assistant_text("first"),
        Message::assistant_text("second"),
    ]);
    let factory = Arc::new(RecordingFactory::new(snapshot()));
    let mut session = start_with(&env, provider.clone(), optioned_with_factory(&env, factory));
    let runtime = session.extension_runtime();
    let admission = Arc::new(Mutex::new(None));
    let mut steered = false;
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                let result = runtime.admit_request(
                    "fake-ext",
                    Generation::new(1),
                    request(
                        "user-steer",
                        InputDelivery::Steer,
                        "steer-1",
                        "steered extension input",
                    ),
                );
                *admission.lock().unwrap() = Some((result.outcome, result.reason, result.wake));
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);
    assert_eq!(
        admission.lock().unwrap().clone(),
        Some((InputOutcome::Started, None, false))
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| contains_text(message, "steered extension input"))
    );
    let last = requests[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(
        last.content,
        vec![ContentBlock::text("steered extension input")]
    );

    let entries = session.load_session().unwrap().entries;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::ExtensionInput { .. }))
            .count(),
        1
    );
    assert!(
        !entries
            .iter()
            .any(|entry| is_plain_user_message(entry, "steered extension input")),
        "steered extension input must not append a duplicate plain user message"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| is_plain_user_message(entry, "start"))
            .count(),
        1
    );
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::User, Role::Assistant]
    );
    assert_eq!(
        projected[2].content,
        vec![ContentBlock::text("steered extension input")]
    );
    assert_eq!(runtime.last_trigger(), "user");
}

#[tokio::test]
async fn queued_extension_input_waits_for_follow_up_wake_turn() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![
        Message::assistant_text("first"),
        Message::assistant_text("second"),
    ]);
    let factory = Arc::new(RecordingFactory::new(snapshot()));
    let mut session = start_with(&env, provider.clone(), optioned_with_factory(&env, factory));
    let runtime = session.extension_runtime();
    let admission = Arc::new(Mutex::new(None));
    let mut queued = false;
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if !queued
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                queued = true;
                let result = runtime.admit_request(
                    "fake-ext",
                    Generation::new(1),
                    request(
                        "note",
                        InputDelivery::Queue,
                        "queue-1",
                        "queued extension input",
                    ),
                );
                *admission.lock().unwrap() = Some((result.outcome, result.reason, result.wake));
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(queued);
    assert_eq!(
        admission.lock().unwrap().clone(),
        Some((InputOutcome::Queued, None, true))
    );
    assert_eq!(provider.requests().len(), 1, "queued input must not steer");

    let wake_inputs = session.take_extension_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    assert!(wake_inputs[0].queue_only);
    let wake_input = wake_inputs[0].input.clone();
    let reason = session
        .run_wake_turn(wake_input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(runtime.last_trigger(), "extension:fake-ext");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| contains_text(message, "queued extension input"))
    );
    let wake_user_messages: Vec<_> = requests[1]
        .messages
        .iter()
        .filter(|message| {
            message.role == Role::User && contains_text(message, "queued extension input")
        })
        .collect();
    assert_eq!(wake_user_messages.len(), 1);

    let entries = session.load_session().unwrap().entries;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::ExtensionInput { .. }))
            .count(),
        1
    );
    assert!(
        !entries
            .iter()
            .any(|entry| is_plain_user_message(entry, "queued extension input")),
        "queued extension input must not append a duplicate plain user message"
    );
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::User, Role::Assistant]
    );
    assert_eq!(
        projected[2].content,
        vec![ContentBlock::text("queued extension input")]
    );
}

#[tokio::test]
async fn cancelled_turn_marks_interrupted_and_cancels_extension_jobs() {
    let env = TestEnv::new();
    let provider = Arc::new(HangingProvider::new());
    let factory = Arc::new(RecordingFactory::new(snapshot()));
    let mut session = start_with(&env, provider.clone(), optioned_with_factory(&env, factory));
    let runtime = session.extension_runtime();
    let generation = Generation::new(1);
    let job_id = runtime
        .submit_model_complete(
            "fake-ext",
            generation,
            ModelCompleteRequest {
                purpose: "background-summary".to_string(),
                system: None,
                messages: vec![Message::user("job input")],
                max_tokens: None,
                idempotency_key: Some("job-1".to_string()),
            },
        )
        .unwrap();
    assert_eq!(runtime.active_job_count(), 1);

    let cancel = CancellationToken::new();
    let cancel_in_turn = cancel.clone();
    let mut events = Vec::new();
    let reason = session
        .run_turn("start", cancel, &mut |event| {
            if matches!(event, AgentEvent::MessageUpdate { .. }) {
                cancel_in_turn.cancel();
            }
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    )));
    assert_eq!(runtime.active_job_count(), 0);
    let info = runtime
        .job_status("fake-ext", generation, &job_id)
        .unwrap()
        .expect("job record retained");
    assert_eq!(info.status, JobStatus::Cancelled);
    assert_eq!(
        info.status,
        JobStatus::Cancelled,
        "turn cancellation must cancel active extension jobs"
    );

    let refused = runtime.admit_request(
        "fake-ext",
        generation,
        request(
            "user",
            InputDelivery::StartIfIdle,
            "after-cancel",
            "blocked",
        ),
    );
    assert_eq!(refused.outcome, InputOutcome::Refused);
    assert_eq!(refused.reason, Some(InputRefusal::Interrupted));

    provider.set_hanging(false);
    let reason = session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(runtime.last_trigger(), "user");
}

#[tokio::test]
async fn abort_active_turn_cancels_extension_jobs_and_clears_active_cancel() {
    let env = TestEnv::new();
    let provider = Arc::new(HangingProvider::new());
    let factory = Arc::new(RecordingFactory::new(snapshot()));
    let mut session = start_with(&env, provider.clone(), optioned_with_factory(&env, factory));
    let runtime = session.extension_runtime();
    let generation = Generation::new(1);
    let job_id = runtime
        .submit_model_complete(
            "fake-ext",
            generation,
            ModelCompleteRequest {
                purpose: "background-summary".to_string(),
                system: None,
                messages: vec![Message::user("job input")],
                max_tokens: None,
                idempotency_key: Some("job-abort".to_string()),
            },
        )
        .unwrap();
    assert_eq!(runtime.active_job_count(), 1);

    let aborted = Arc::new(Mutex::new(None));
    let abort_result = aborted.clone();
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if matches!(event, AgentEvent::MessageUpdate { .. }) {
                let aborted_now = runtime.abort_active_turn();
                let mut slot = abort_result.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(aborted_now);
                }
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert_eq!(*aborted.lock().unwrap(), Some(true));
    assert_eq!(runtime.active_job_count(), 0);
    let info = runtime
        .job_status("fake-ext", generation, &job_id)
        .unwrap()
        .expect("job record retained");
    assert_eq!(info.status, JobStatus::Cancelled);
    assert!(!session.abort_active_turn());
    let refused = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "after-abort", "blocked"),
    );
    assert_eq!(refused.outcome, InputOutcome::Refused);
    assert_eq!(refused.reason, Some(InputRefusal::Interrupted));
}

#[tokio::test]
async fn run_wake_turn_without_extension_match_uses_background_trigger() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![Message::assistant_text("woken")]);
    let factory = Arc::new(RecordingFactory::new(snapshot()));
    let mut session = start_with(&env, provider, optioned_with_factory(&env, factory));
    let runtime = session.extension_runtime();
    let reason = session
        .run_wake_turn(
            AgentInput::text("background wake"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(runtime.last_trigger(), "background");
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(roles, vec![Role::Assistant]);
}
