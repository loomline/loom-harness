use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_artifacts::BlobStore;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{CompactionSettings, Config, MediaSettings, ModelOverride};
use loom_coding_agent::session::{
    CodingSession, build_system_prompt, build_system_prompt_sections,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ContextTrust, MediaKind,
    MediaSource, Message, MessageProvenance, ModelEvent, Role, ToolDefinition,
};
use loom_resources::ResourceSet;
use loom_runtime::{ContextReport, ContextReportObserver};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn vision_config() -> Config {
    Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn expected_plan_provenance() -> MessageProvenance {
    MessageProvenance {
        source: "coding_agent:plan".to_string(),
        trust: ContextTrust::Trusted,
        kind: "plan_context".to_string(),
    }
}

fn plan_context_messages(messages: &[Message]) -> Vec<&Message> {
    messages
        .iter()
        .filter(|message| {
            message.provenance.as_ref().is_some_and(|prov| {
                prov.source == "coding_agent:plan" && prov.kind == "plan_context"
            })
        })
        .collect()
}

struct RecordingObserver {
    reports: Mutex<Vec<ContextReport>>,
}

impl RecordingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reports: Mutex::new(Vec::new()),
        })
    }

    fn reports(&self) -> Vec<ContextReport> {
        self.reports.lock().unwrap().clone()
    }
}

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.reports.lock().unwrap().push(report.clone());
    }
}

#[test]
fn build_system_prompt_sections_omits_duplicate_tools_section() {
    let definitions = vec![
        ToolDefinition {
            name: "read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({}),
        },
        ToolDefinition {
            name: "write".to_string(),
            description: "Write a file".to_string(),
            parameters: json!({}),
        },
    ];
    let resources = ResourceSet::default();
    let workspace = Path::new("/tmp/loom-no-dup-tools");

    let sections = build_system_prompt_sections(workspace, &definitions, &resources);
    let ids: Vec<&str> = sections.sections.iter().map(|s| s.id.as_str()).collect();
    assert!(
        !ids.contains(&"tools"),
        "S0 must not contain duplicate tools section: {ids:?}"
    );
    assert_eq!(ids, vec!["role", "workspace", "guidelines"]);

    let rendered = build_system_prompt(workspace, &definitions, &resources);
    assert!(!rendered.contains("# Tools"), "{rendered}");
    assert!(!rendered.contains("- read: Read a file"), "{rendered}");
    assert!(!rendered.contains("- write: Write a file"), "{rendered}");
}

#[tokio::test]
async fn editing_plan_file_between_turns_keeps_s0_and_epoch_unchanged_while_updating_request_context()
 {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("turn 1"),
        assistant_text("turn 2"),
        assistant_text("turn 3"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    session.set_plan_mode(true);
    let observer = RecordingObserver::new();
    session.set_context_report_observer(Some(observer.clone()));

    let plan_path = session.plan_path().to_path_buf();
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    std::fs::write(&plan_path, "# Plan v1\n- initial step").unwrap();

    assert_eq!(
        session
            .run_turn("first", CancellationToken::new(), &mut |_: &AgentEvent| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    // Edit the plan file between turns.
    std::fs::write(&plan_path, "# Plan v2\n- updated step").unwrap();
    assert_eq!(
        session
            .run_turn("second", CancellationToken::new(), &mut |_: &AgentEvent| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    // Write a large multi-byte plan (> 2000 chars) to verify S3 preview cap + file pointer.
    let large_plan = format!("头{}", "é".repeat(2_500));
    std::fs::write(&plan_path, &large_plan).unwrap();
    assert_eq!(
        session
            .run_turn("third", CancellationToken::new(), &mut |_: &AgentEvent| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let reports = observer.reports();
    assert_eq!(reports.len(), 3, "{reports:?}");
    assert_eq!(reports[0].context_epoch, 1);
    assert_eq!(reports[1].context_epoch, 1);
    assert_eq!(reports[2].context_epoch, 1);
    assert_eq!(reports[0].system_digest, reports[1].system_digest);
    assert_eq!(reports[1].system_digest, reports[2].system_digest);
    assert_eq!(reports[1].first_unexpected_divergence, None);
    assert_eq!(reports[2].first_unexpected_divergence, None);
    assert_eq!(reports[1].epoch_switch_reason, None);
    assert_eq!(reports[2].epoch_switch_reason, None);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].system, requests[1].system);
    assert_eq!(requests[1].system, requests[2].system);
    let system = requests[0].system.as_deref().unwrap();
    assert!(!system.contains("# Plan"), "{system}");
    assert!(!system.contains("Plan v1"), "{system}");
    assert!(!system.contains("Plan v2"), "{system}");

    // Turn 1 S3 ephemeral_tail carries plan v1 and path handle (S1+S2 stays clean).
    assert!(plan_context_messages(&requests[0].messages).is_empty());
    let plan_msgs_1 = plan_context_messages(&requests[0].ephemeral_tail);
    assert_eq!(plan_msgs_1.len(), 1, "{:?}", requests[0].ephemeral_tail);
    assert_eq!(plan_msgs_1[0].role, Role::User);
    assert_eq!(
        plan_msgs_1[0].provenance.as_ref(),
        Some(&expected_plan_provenance())
    );
    let text1 = message_text(plan_msgs_1[0]);
    assert!(text1.contains(&plan_path.display().to_string()), "{text1}");
    assert!(text1.contains("# Plan v1\n- initial step"), "{text1}");

    // Turn 2 S3 ephemeral_tail carries updated plan v2 (not stale v1).
    assert!(plan_context_messages(&requests[1].messages).is_empty());
    let plan_msgs_2 = plan_context_messages(&requests[1].ephemeral_tail);
    assert_eq!(plan_msgs_2.len(), 1);
    let text2 = message_text(plan_msgs_2[0]);
    assert!(text2.contains(&plan_path.display().to_string()), "{text2}");
    assert!(text2.contains("# Plan v2\n- updated step"), "{text2}");
    assert!(!text2.contains("Plan v1"), "{text2}");

    // Turn 3 caps inline preview at 2,000 chars and points at the plan path.
    assert!(plan_context_messages(&requests[2].messages).is_empty());
    let plan_msgs_3 = plan_context_messages(&requests[2].ephemeral_tail);
    assert_eq!(plan_msgs_3.len(), 1);
    let text3 = message_text(plan_msgs_3[0]);
    assert!(text3.contains(&plan_path.display().to_string()), "{text3}");
    assert!(text3.contains("truncated"), "{text3}");
    assert!(
        !text3.contains(&"é".repeat(2_001)),
        "plan preview must be capped at 2,000 chars: len={}",
        text3.chars().count()
    );
}

#[tokio::test]
async fn active_plan_mode_injects_read_only_constraint_into_request_context_before_plan_file_exists()
 {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("planning")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    session.set_plan_mode(true);
    assert!(session.plan_contents().is_none());

    assert_eq!(
        session
            .run_turn(
                "start planning",
                CancellationToken::new(),
                &mut |_: &AgentEvent| {}
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap();
    assert!(
        !system.contains("Plan mode is active"),
        "S0 stays stable without mutable plan constraint: {system}"
    );

    assert!(plan_context_messages(&requests[0].messages).is_empty());
    let plan_msgs = plan_context_messages(&requests[0].ephemeral_tail);
    assert_eq!(plan_msgs.len(), 1, "{:?}", requests[0].ephemeral_tail);
    assert!(
        message_text(plan_msgs[0]).contains("Plan mode is active"),
        "S3 request_context carries plan constraint: {:?}",
        plan_msgs[0]
    );
    assert_eq!(plan_msgs[0].role, Role::User);
    assert_eq!(
        plan_msgs[0].provenance.as_ref(),
        Some(&expected_plan_provenance())
    );
    let text = message_text(plan_msgs[0]);
    assert!(
        text.contains("Plan mode is active (read-only): inspect with read-only tools"),
        "{text}"
    );
}

#[tokio::test]
async fn post_compaction_reprojection_omits_excess_artifact_media_with_ref_id_and_resolves_kept() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let blob_store =
        FileBlobStore::for_layout(&loom_coding_agent::config::workspace_layout(&workspace));
    let older_artifact = blob_store.put(b"older-image-bytes".to_vec()).await.unwrap();
    let newer_artifact = blob_store.put(b"newer-image-bytes".to_vec()).await.unwrap();

    let older_media = Message::new(
        Role::User,
        vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            source: MediaSource::Artifact(older_artifact.clone()),
            name: Some("older.png".to_string()),
        }],
    );
    let newer_media = Message::new(
        Role::User,
        vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            source: MediaSource::Artifact(newer_artifact.clone()),
            name: Some("newer.png".to_string()),
        }],
    );

    let mut config = vision_config();
    config.media = MediaSettings {
        max_context_images: Some(1),
        media_hysteresis_slack: Some(0),
        read_max_image_bytes: None,
        read_max_image_dimension: None,
        read_max_image_base64_bytes: None,
    };
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(3),
        keep_recent_tokens: None,
    });

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(loom_core::LoomError::context_overflow(
            "context window exceeded",
        ))],
        assistant_text("overflow summary"),
        assistant_text("recovered answer"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        older_media,
        Message::assistant_text("a2"),
        newer_media,
        Message::assistant_text("a3"),
    ] {
        store.append(&id, EntryKind::Message { message }).unwrap();
    }

    assert_eq!(
        session
            .run_turn("u4", CancellationToken::new(), &mut |_: &AgentEvent| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let retried = &requests[2].messages;
    assert_eq!(
        retried[0],
        Message::user("[compaction summary]\noverflow summary")
    );

    // The older kept artifact image must be omitted by RuntimeRequestProjector
    // with its original artifact ref_id preserved (not "ref inline").
    let omitted_text = message_text(&retried[1]);
    assert!(
        omitted_text.contains("image omitted"),
        "expected omitted image placeholder, got: {omitted_text:?}"
    );
    assert!(
        omitted_text.contains(&format!("ref {}", older_artifact.id)),
        "expected preserved artifact ref_id `{}`, got: {omitted_text}",
        older_artifact.id
    );
    assert!(
        !omitted_text.contains("ref inline"),
        "artifact must not have been eagerly inlined before limit_context_media: {omitted_text}"
    );

    // The newest kept artifact image must be resolved to Base64 by MediaMiddleware.
    match &retried[3].content[0] {
        ContentBlock::Media {
            source: MediaSource::Base64 { data },
            ..
        } => assert_eq!(*data, STANDARD.encode(b"newer-image-bytes")),
        other => panic!("expected kept artifact resolved to base64, got {other:?}"),
    }
}

#[tokio::test]
async fn coding_compaction_handler_preserves_artifact_media_sources() {
    use loom_coding_agent::compaction::{CodingCompactionHandler, ProviderSummarizer};
    use loom_compaction::{CompactionHandler, CompactionRequest};
    use loom_core::{CancellationToken, CompactionTrigger, ModelParams};
    use loom_session::CompactionConfig;

    let dir = tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let blob_store = FileBlobStore::for_dir(dir.path().join("blobs"));
    let artifact = blob_store
        .put(b"raw-artifact-bytes".to_vec())
        .await
        .unwrap();
    let session = store.create().unwrap();
    let id = session.id.clone();

    let media_msg = Message::new(
        Role::User,
        vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            source: MediaSource::Artifact(artifact.clone()),
            name: Some("kept.png".to_string()),
        }],
    );
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        media_msg,
        Message::assistant_text("a2"),
    ] {
        store.append(&id, EntryKind::Message { message }).unwrap();
    }

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary text")]));
    let summarizer: Arc<dyn loom_session::Summarizer> = Arc::new(ProviderSummarizer::new(
        provider,
        "test-model",
        ModelParams::default(),
    ));
    let config = CompactionConfig {
        reserve_ratio: 0.2,
        keep_turns: 1,
        keep_recent_tokens: 20_000,
        ..CompactionConfig::new(100)
    };
    let handler = CodingCompactionHandler::new(store, id, config, summarizer);
    let cancel = CancellationToken::new();
    let replacement = handler
        .compact(CompactionRequest::new(
            CompactionTrigger::Overflow { attempt: 1 },
            &cancel,
        ))
        .await
        .unwrap()
        .expect("compaction occurred");
    assert_eq!(replacement.len(), 3);
    match &replacement[1].content[0] {
        ContentBlock::Media {
            source: MediaSource::Artifact(kept),
            ..
        } => assert_eq!(*kept, artifact),
        other => panic!("CodingCompactionHandler must return Artifact intact, got {other:?}"),
    }
}
