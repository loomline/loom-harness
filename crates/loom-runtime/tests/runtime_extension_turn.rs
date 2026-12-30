mod extension_support;
mod session_support;

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Message, ModelEvent,
    ModelProvider, Role,
};
use loom_ext::abi::{
    InputDelivery, InputOutcome, InputRefusal, InputRequest, SERVICE_INPUT_ADMISSION, SERVICE_JOBS,
    TransientRefusal,
};
use loom_ext_host::JobStatus;
use loom_runtime::{RuntimeHooks, RuntimeSession, SessionOptions};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{HangingProvider, TestExt, invoke_service, spec_for_ext};
use session_support::{TestEnv, bypass_config};

fn request(trigger: &str, delivery: InputDelivery, key: &str, text: &str) -> InputRequest {
    InputRequest::new(trigger, delivery, key, AgentInput::text(text))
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

fn optioned_with_ext(env: &TestEnv) -> SessionOptions {
    let ext = Arc::new(TestExt::new("fake-ext"));
    env.options()
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_spec(spec_for_ext(ext))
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
        .any(|block| matches!(block, ContentBlock::Text { text: block_text } if block_text.contains(text)))
}

fn is_plain_user_message(entry: &loom_session::SessionEntry, text: &str) -> bool {
    matches!(
        &entry.kind,
        EntryKind::Message { message }
            if message.role == Role::User && contains_text(message, text)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steered_extension_input_reaches_next_model_call_without_duplicate_entry() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![
        Message::assistant_text("first"),
        Message::assistant_text("second"),
    ]);
    let mut session = start_with(&env, provider.clone(), optioned_with_ext(&env));
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();
    let admission = Arc::new(Mutex::new(None));
    let mut steered = false;
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                let controller = controller.clone();
                let scope = scope.clone();
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async move {
                        let req = request(
                            "user-steer",
                            InputDelivery::Steer,
                            "steer-1",
                            "steered extension input",
                        );
                        let value = invoke_service(
                            &controller.host,
                            "fake-ext",
                            1,
                            scope,
                            SERVICE_INPUT_ADMISSION,
                            "request_input",
                            serde_json::to_value(&req).unwrap(),
                        )
                        .await
                        .unwrap();
                        serde_json::from_value::<InputOutcome>(value).unwrap()
                    })
                });
                *admission.lock().unwrap() = Some(result);
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);
    assert_eq!(
        admission.lock().unwrap().clone(),
        Some(InputOutcome::Admitted {
            delivery: InputDelivery::Steer
        })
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
    assert_eq!(session.last_trigger(), "user");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_extension_input_waits_for_follow_up_wake_turn() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![
        Message::assistant_text("first"),
        Message::assistant_text("second"),
    ]);
    let mut session = start_with(&env, provider.clone(), optioned_with_ext(&env));
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();
    let admission = Arc::new(Mutex::new(None));
    let mut queued = false;
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if !queued
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                queued = true;
                let controller = controller.clone();
                let scope = scope.clone();
                let result = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async move {
                        let req = request(
                            "note",
                            InputDelivery::Queue,
                            "queue-1",
                            "queued extension input",
                        );
                        let value = invoke_service(
                            &controller.host,
                            "fake-ext",
                            1,
                            scope,
                            SERVICE_INPUT_ADMISSION,
                            "request_input",
                            serde_json::to_value(&req).unwrap(),
                        )
                        .await
                        .unwrap();
                        serde_json::from_value::<InputOutcome>(value).unwrap()
                    })
                });
                *admission.lock().unwrap() = Some(result);
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(queued);
    assert_eq!(
        admission.lock().unwrap().clone(),
        Some(InputOutcome::Admitted {
            delivery: InputDelivery::Queue
        })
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
    assert_eq!(session.last_trigger(), "extension:fake-ext");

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
    let mut session = start_with(&env, provider.clone(), optioned_with_ext(&env));
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();
    let session_id = session.session_id().to_string();
    let submitted = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_JOBS,
        "submit_model_job",
        json!({
            "request": {
                "purpose": "background-summary",
                "messages": [Message::user("job input")],
                "idempotency_key": "job-1"
            }
        }),
    )
    .await
    .unwrap();
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    assert_eq!(controller.jobs.active_job_count(&session_id), 1);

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
    assert_eq!(controller.jobs.active_job_count(&session_id), 0);
    let record = controller
        .jobs
        .get_record(&session_id, &job_id)
        .expect("job record retained");
    assert_eq!(
        record.status,
        JobStatus::Cancelled,
        "turn cancellation must cancel active extension jobs"
    );

    let refused_val = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope,
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(request(
            "user",
            InputDelivery::StartIfIdle,
            "after-cancel",
            "blocked",
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    let refused: InputOutcome = serde_json::from_value(refused_val).unwrap();
    assert_eq!(
        refused,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Interrupted))
    );

    provider.set_hanging(false);
    let reason = session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(session.last_trigger(), "user");
}

#[tokio::test]
async fn abort_active_turn_cancels_extension_jobs_and_clears_active_cancel() {
    let env = TestEnv::new();
    let provider = Arc::new(HangingProvider::new());
    let mut session = start_with(&env, provider.clone(), optioned_with_ext(&env));
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();
    let session_id = session.session_id().to_string();
    let submitted = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_JOBS,
        "submit_model_job",
        json!({
            "request": {
                "purpose": "background-summary",
                "messages": [Message::user("job input")],
                "idempotency_key": "job-abort"
            }
        }),
    )
    .await
    .unwrap();
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    assert_eq!(controller.jobs.active_job_count(&session_id), 1);

    let aborted = Arc::new(Mutex::new(None));
    let abort_result = aborted.clone();
    let abort_ctrl = controller.clone();
    let abort_sid = session_id.clone();
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if matches!(event, AgentEvent::MessageUpdate { .. }) {
                let aborted_now = abort_ctrl.session_control.abort_session(&abort_sid);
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
    assert_eq!(controller.jobs.active_job_count(&session_id), 0);
    let record = controller
        .jobs
        .get_record(&session_id, &job_id)
        .expect("job record retained");
    assert_eq!(record.status, JobStatus::Cancelled);
    assert!(!session.abort_active_turn());
    let refused_val = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope,
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(request(
            "user",
            InputDelivery::StartIfIdle,
            "after-abort",
            "blocked",
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    let refused: InputOutcome = serde_json::from_value(refused_val).unwrap();
    assert_eq!(
        refused,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Interrupted))
    );
}

#[tokio::test]
async fn run_wake_turn_without_extension_match_uses_background_trigger() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![Message::assistant_text("woken")]);
    let mut session = start_with(&env, provider, optioned_with_ext(&env));
    let reason = session
        .run_wake_turn(
            AgentInput::text("background wake"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(session.last_trigger(), "background");
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(roles, vec![Role::Assistant]);
}

struct ExtPrefixTransformHook;

#[async_trait::async_trait]
impl loom_core::Hook for ExtPrefixTransformHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), loom_core::LoomError> {
        for block in &mut input.content {
            if let ContentBlock::Text { text } = block {
                *text = format!("[ext-xform] {text}");
            }
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transform_input_mutating_extension_steer_keeps_extension_origin_without_duplicate_entry() {
    let env = TestEnv::new();
    let provider = scripted_provider(vec![
        Message::assistant_text("first"),
        Message::assistant_text("second"),
    ]);
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        optioned_with_ext(&env),
        RuntimeHooks::new().with_hook(Arc::new(ExtPrefixTransformHook)),
    )
    .unwrap();
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();
    let mut steered = false;
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                let controller = controller.clone();
                let scope = scope.clone();
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async move {
                        let req = request(
                            "user-steer",
                            InputDelivery::Steer,
                            "steer-xform",
                            "raw extension steer",
                        );
                        let value = invoke_service(
                            &controller.host,
                            "fake-ext",
                            1,
                            scope,
                            SERVICE_INPUT_ADMISSION,
                            "request_input",
                            serde_json::to_value(&req).unwrap(),
                        )
                        .await
                        .unwrap();
                        serde_json::from_value::<InputOutcome>(value).unwrap()
                    })
                });
                assert_eq!(
                    outcome,
                    InputOutcome::Admitted {
                        delivery: InputDelivery::Steer
                    }
                );
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(
        last.content,
        vec![ContentBlock::text("[ext-xform] raw extension steer")]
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
            .any(|entry| is_plain_user_message(entry, "[ext-xform] raw extension steer")),
        "transformed extension steer must not be misattributed as a plain user message"
    );
    assert!(
        !controller
            .admitter
            .consume_steered_message(session.session_id(), &Message::user("raw extension steer")),
        "admitter steered queue must already have been consumed via raw fallback"
    );
}
