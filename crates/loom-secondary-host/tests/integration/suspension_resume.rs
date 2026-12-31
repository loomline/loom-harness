//! Secondary-host persistent suspension resume tests (no `loom-coding-agent`
//! and no `loom-script` dependency).

use std::collections::BTreeSet;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, ExecutionRef, Hook, HookRegistry,
    InteractionResolution, LoomError, Message, ModelEvent, PermissionMode, SuspensionRequest, Tool,
    ToolCallPayload, ToolContext, ToolGate, ToolResult, canonical_arguments_digest,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    ExtensionContribution, ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec,
    ExtensionOrigin, HostCapabilities, RuntimeAdapter, RuntimeSupportMatrix,
};
use loom_ext_host::{CompositeExtensionHost, InMemoryExtensionSource};
use loom_runtime::{
    RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    catalog::fallback_model_info,
};
use loom_session::{DurabilityLevel, EntryKind, SessionStore, pending_suspensions};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};

fn resolved_stub() -> loom_runtime::ResolvedModel {
    loom_runtime::ResolvedModel {
        model: "stub".to_string(),
        provider: "stub".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("stub", "stub"),
    }
}

struct EmptyGen {
    generation: u64,
    set: ExtensionContributionSet,
}

#[async_trait]
impl AdapterGeneration for EmptyGen {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.set
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &[]
    }

    fn scoped_contributions(
        &self,
        _request: loom_ext::abi::ScopedContributionsRequest,
    ) -> ExtensionContributionSet {
        self.set.clone()
    }

    async fn dispatch_lifecycle(
        &self,
        _request: loom_ext::abi::LifecycleDispatchRequest,
    ) -> Result<(), loom_core::LoomError> {
        Ok(())
    }

    async fn dispatch_bus(
        &self,
        _request: loom_ext::abi::BusDispatchRequest,
    ) -> Result<(), loom_core::LoomError> {
        Ok(())
    }

    async fn shutdown(&self, _grace: Duration) -> Result<(), loom_core::LoomError> {
        Ok(())
    }
}

struct FakeAdapter;

#[async_trait]
impl RuntimeAdapter for FakeAdapter {
    fn runtime_kind(&self) -> &str {
        "fake-secondary"
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        RuntimeSupportMatrix::default()
    }

    async fn preview(
        &self,
        _specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, loom_core::LoomError> {
        Ok(AdapterPreview::default())
    }

    async fn load_generation(
        &self,
        request: loom_ext::abi::LoadGenerationRequest,
    ) -> Result<Box<dyn AdapterGeneration>, loom_core::LoomError> {
        let mut set = ExtensionContributionSet::new();
        for spec in &request.specs {
            set.push(ExtensionContribution::new(
                spec.id.clone(),
                spec.origin.clone(),
            ));
        }
        Ok(Box::new(EmptyGen {
            generation: request.generation,
            set,
        }))
    }
}

struct CheckpointedTool {
    seen_resumes: Arc<Mutex<Vec<Option<loom_core::ToolResumeContext>>>>,
}

#[async_trait]
impl Tool for CheckpointedTool {
    fn name(&self) -> &str {
        "host_action"
    }

    fn description(&self) -> &str {
        "suspends once with a checkpoint then finishes"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "string"}}})
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.seen_resumes.lock().unwrap().push(ctx.resume.clone());
        match ctx.resume {
            None => {
                ctx.request_credential(
                    loom_core::CredentialPrompt::new(
                        "sec-ix-1",
                        "https://host.example",
                        "need api token",
                    )
                    .with_scopes(vec!["write".to_string()])
                    .with_remaining_timeout_ms(15_000)
                    .with_checkpoint(json!({"id": args["id"], "stage": "await_token"})),
                )
                .unwrap();
                ToolResult::text("suspended")
            }
            Some(resume) => {
                assert_eq!(resume.attempt, 2);
                assert_eq!(
                    resume.checkpoint,
                    Some(json!({"id": "job-9", "stage": "await_token"}))
                );
                ToolResult::text("secondary-completed")
            }
        }
    }
}

#[tokio::test]
async fn secondary_host_resumes_checkpointed_tool_without_coding_agent() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(CheckpointedTool {
        seen_resumes: Arc::clone(&seen),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c-sec", "host_action", json!({"id": "job-9"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "secondary done",
        ))],
    ]));

    let cfg = RuntimeConfig::default();
    let paths = SessionPaths::new(&ws, ".secondary-state");
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .without_extensions();
    let mut session = RuntimeSession::new(
        paths,
        cfg,
        resolved_stub(),
        Some(provider.clone()),
        options,
        RuntimeHooks::new()
            .with_default_permission_mode(PermissionMode::BYPASS)
            .with_base_tools(vec![tool as Arc<dyn Tool>]),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("run", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    let loaded = store.load(session.session_id()).unwrap();
    assert_eq!(pending_suspensions(&loaded).unwrap().len(), 1);
    assert!(
        loaded
            .project()
            .unwrap()
            .iter()
            .all(|m| m.role != loom_core::Role::Tool),
        "no synthetic error ToolResult may be appended on Suspended"
    );

    assert_eq!(
        session
            .resume_suspension(
                "sec-ix-1",
                InteractionResolution::answered("tok-123"),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn all_suspension_kinds_reject_stale_generation_and_missing_extension() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let spec = ExtensionLoadSpec {
        id: "ext-live".to_string(),
        origin: ExtensionOrigin::extension("ext-live"),
        manifest: AbiManifest {
            id: "ext-live".to_string(),
            name: "ext-live".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("fake-secondary".to_string()),
            runtime_config: json!({}),
            entry: None,
            description: None,
            requires: Vec::new(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(Arc::new(FakeAdapter))
            .with_capabilities(
                HostCapabilities::default()
                    .tokens()
                    .iter()
                    .map(str::to_string),
            )
            .build(),
    );
    let source = InMemoryExtensionSource::new(vec![spec]);
    let scope = AbiExecutionScope::root("sec-gen").with_workspace(ws.clone());
    let gen1 = host.load(&source, scope.clone()).await.unwrap().generation;

    let cfg = RuntimeConfig::default();
    let paths = SessionPaths::new(&ws, ".secondary-state");
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_composite_host(host.clone());
    let session = RuntimeSession::new(
        paths.clone(),
        cfg.clone(),
        resolved_stub(),
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options.clone(),
        RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
    )
    .unwrap();
    let args = json!({"k": "v"});
    let digest = canonical_arguments_digest(&args);
    let exec = ExecutionRef::new(session.session_id(), "secondary", "inv-1")
        .with_branch(Some(session.branch_id()))
        .for_operation("op-1");

    session
        .commit_entries(
            vec![
                EntryKind::Message {
                    message: Message::assistant(vec![ContentBlock::tool_call(
                        "call-1", "ext_tool", args,
                    )]),
                },
                EntryKind::SuspensionRecord {
                    execution: exec.clone(),
                    request: SuspensionRequest::CredentialRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-cred-gen".to_string(),
                            tool_call_id: "call-1".to_string(),
                            operation_id: "op-1".to_string(),
                            attempt: 1,
                            argument_digest: Some(digest.clone()),
                            extension_id: Some("ext-live".to_string()),
                            extension_generation: Some(gen1),
                            ..loom_core::SuspensionHeader::default()
                        },
                        audience: "https://svc".to_string(),
                        scopes: vec![],
                        reason: "auth".to_string(),
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: exec,
                    request: SuspensionRequest::UserInput {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-input-missing".to_string(),
                            tool_call_id: "call-1".to_string(),
                            operation_id: "op-1".to_string(),
                            attempt: 1,
                            argument_digest: Some(digest),
                            extension_id: Some("ext-gone".to_string()),
                            extension_generation: Some(gen1),
                            ..loom_core::SuspensionHeader::default()
                        },
                        prompt: "which?".to_string(),
                        options: vec![],
                    },
                },
            ],
            DurabilityLevel::PowerLoss,
        )
        .unwrap();

    // Missing extension fails closed even while gen1 is active.
    let missing_err = session
        .prepare_suspension_resume("ix-input-missing", InteractionResolution::answered("a"))
        .unwrap_err();
    assert_eq!(missing_err.kind, ErrorKind::Conflict);
    assert_eq!(
        missing_err
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("extension_not_found")
    );

    // Reloading advances generation -> CredentialRequired fails closed with stale_extension_generation.
    let gen2 = host.load(&source, scope).await.unwrap().generation;
    assert_ne!(gen2, gen1);
    let stale_err = session
        .prepare_suspension_resume("ix-cred-gen", InteractionResolution::answered("tok"))
        .unwrap_err();
    assert_eq!(stale_err.kind, ErrorKind::Conflict);
    assert_eq!(
        stale_err
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("stale_extension_generation")
    );
}

struct CoercedSecondaryTool {
    seen_args: Arc<Mutex<Vec<(u32, Value)>>>,
}

#[async_trait]
impl Tool for CoercedSecondaryTool {
    fn name(&self) -> &str {
        "secondary_coerced"
    }

    fn description(&self) -> &str {
        "suspends once with integer parameter"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer"},
                "tag": {"type": "string"}
            },
            "required": ["n"]
        })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.seen_args
            .lock()
            .unwrap()
            .push((ctx.attempt, args.clone()));
        if ctx.resume.is_none() {
            ctx.request_confirmation(
                loom_core::ConfirmationPrompt::new(
                    "sec-coerced-ix",
                    canonical_arguments_digest(&args),
                    "confirm secondary action",
                )
                .with_remaining_timeout_ms(15_000),
            )
            .unwrap();
            return ToolResult::text("suspended");
        }
        ToolResult::text("secondary-coerced-done")
    }
}

struct SecondaryRewriteHook;

#[async_trait]
impl Hook for SecondaryRewriteHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _payload: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        Ok(ToolGate::Rewrite {
            arguments: json!({"n": "12", "tag": "rewritten"}),
        })
    }
}

#[tokio::test]
async fn secondary_host_resumes_coerced_and_rewritten_suspended_tool_without_coding_agent() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(CoercedSecondaryTool {
        seen_args: Arc::clone(&seen_args),
    });
    let mut hook_registry = HookRegistry::new();
    hook_registry.add(Arc::new(SecondaryRewriteHook));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c-sec-rw", "secondary_coerced", json!({"n": "5"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("all done"))],
    ]));

    let cfg = RuntimeConfig::default();
    let paths = SessionPaths::new(&ws, ".secondary-state");
    let options = SessionOptions::new()
        .with_session_store(store)
        .without_extensions();
    let mut session = RuntimeSession::new(
        paths,
        cfg,
        resolved_stub(),
        Some(provider.clone()),
        options,
        RuntimeHooks::new()
            .with_default_permission_mode(PermissionMode::BYPASS)
            .with_base_tools(vec![tool as Arc<dyn Tool>])
            .with_hooks(hook_registry),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("run", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    assert_eq!(
        session
            .resume_suspension(
                "sec-coerced-ix",
                InteractionResolution::approved(),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(provider.requests().len(), 2);

    let expected = json!({"n": 12, "tag": "rewritten"});
    let calls = seen_args.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], (1, expected.clone()));
    assert_eq!(calls[1], (2, expected));
}
