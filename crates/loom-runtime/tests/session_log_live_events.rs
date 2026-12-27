//! Regression tests for live client-visible notifications emitted by
//! `session_log.append_content`.

#![cfg(feature = "extensions")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, LoomError, Role};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, CallLeaseClaims, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HostServiceRouter, SERVICE_SESSION_LOG, SESSION_WRITE, ServiceCall,
};
use loom_ext_host::{InMemoryExtensionSource, NativeExtension, StaticRustAdapter};
use loom_runtime::abi_services::RuntimeExtensionController;
use loom_session::SessionStore;
use loom_testing::MemorySessionStore;
use serde_json::{Value, json};

const EXT_ID: &str = "ext_content";

struct MinimalExtension {
    manifest: AbiManifest,
}

impl MinimalExtension {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            manifest: AbiManifest {
                id: EXT_ID.to_string(),
                name: EXT_ID.to_string(),
                version: "0.1.0".to_string(),
                api_version: 1,
                runtime: Some("native".to_string()),
                runtime_config: json!({}),
                entry: None,
                description: None,
                requires: vec![SESSION_WRITE.to_string()],
                ..AbiManifest::default()
            },
        })
    }
}

#[async_trait]
impl NativeExtension for MinimalExtension {
    fn id(&self) -> &str {
        EXT_ID
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(EXT_ID)
    }

    fn manifest(&self) -> AbiManifest {
        self.manifest.clone()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(
            EXT_ID.to_string(),
            ExtensionOrigin::extension(EXT_ID),
        ))
    }
}

async fn invoke_append_content(
    controller: &RuntimeExtensionController,
    generation: u64,
    scope: AbiExecutionScope,
    params: Value,
) -> String {
    let cancel = CancellationToken::new();
    let claims = CallLeaseClaims {
        extension_id: EXT_ID.to_string(),
        generation,
        session_id: scope.session_id.clone(),
        invocation_id: "test-call".to_string(),
        operation_id: None,
        scope: scope.clone(),
    };
    let guard = controller
        .host
        .router()
        .leases()
        .mint_guarded(claims, None, cancel.clone());
    let call = ServiceCall::new(
        EXT_ID,
        generation,
        scope,
        cancel,
        SERVICE_SESSION_LOG,
        "append_content",
        params,
    )
    .with_lease(guard.lease().clone());
    let result = controller.host.router().invoke(call).await.unwrap();
    result["entry_id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn session_log_append_content_notifies_waker_only_for_client_visible_entries() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();
    let other = store.create().unwrap();

    let adapter = Arc::new(StaticRustAdapter::new());
    let ext = MinimalExtension::new();
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .with_cache_root(None)
        .build();
    let source = InMemoryExtensionSource::new(vec![ExtensionLoadSpec {
        id: ext.id().to_string(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }]);
    let root_scope = AbiExecutionScope::root(&root.id);
    let report = controller
        .host
        .load(&source, root_scope.clone())
        .await
        .unwrap();
    assert!(
        report.load_errors.is_empty(),
        "unexpected load errors: {:?}",
        report.load_errors
    );
    let generation = report.generation;

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    controller.session_log.set_waker(Some(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    })));

    invoke_append_content(
        &controller,
        generation,
        root_scope.clone(),
        json!({
            "custom_type": "hidden_note",
            "visibility": "model_only",
            "text": "only for model"
        }),
    )
    .await;
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        0,
        "model_only append_content must not wake live clients"
    );

    let user_entry_id = invoke_append_content(
        &controller,
        generation,
        root_scope.clone(),
        json!({
            "custom_type": "user_note",
            "visibility": "user_only",
            "text": "hello user"
        }),
    )
    .await;
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "user_only append_content must wake live clients"
    );

    let both_entry_id = invoke_append_content(
        &controller,
        generation,
        root_scope.clone(),
        json!({
            "custom_type": "shared_note",
            "visibility": "both",
            "text": "hello both"
        }),
    )
    .await;
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        2,
        "both append_content must wake live clients"
    );

    let other_scope = AbiExecutionScope::child(&root_scope, &other.id);
    let other_entry_id = invoke_append_content(
        &controller,
        generation,
        other_scope,
        json!({
            "custom_type": "other_note",
            "visibility": "both",
            "text": "for other session"
        }),
    )
    .await;
    assert_eq!(wakes.load(Ordering::SeqCst), 3);

    let drained = controller
        .session_log
        .take_content_updates_for_session(&root.id);
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].0, user_entry_id);
    assert_eq!(drained[0].1.role, Role::User);
    assert_eq!(
        drained[0].1.provenance.as_ref().map(|p| p.source.as_str()),
        Some(format!("extension:{EXT_ID}").as_str())
    );
    assert_eq!(drained[0].1.content, vec![ContentBlock::text("hello user")]);
    assert_eq!(drained[1].0, both_entry_id);
    assert_eq!(drained[1].1.content, vec![ContentBlock::text("hello both")]);

    let other_drained = controller
        .session_log
        .take_content_updates_for_session(&other.id);
    assert_eq!(other_drained.len(), 1);
    assert_eq!(other_drained[0].0, other_entry_id);
    assert_eq!(
        other_drained[0].1.content,
        vec![ContentBlock::text("for other session")]
    );
}

#[tokio::test]
async fn session_log_content_updates_queue_is_bounded_dropping_oldest() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();

    let adapter = Arc::new(StaticRustAdapter::new());
    let ext = MinimalExtension::new();
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .with_cache_root(None)
        .build();
    let source = InMemoryExtensionSource::new(vec![ExtensionLoadSpec {
        id: ext.id().to_string(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }]);
    let root_scope = AbiExecutionScope::root(&root.id);
    let report = controller
        .host
        .load(&source, root_scope.clone())
        .await
        .unwrap();
    let generation = report.generation;

    let cap = 512usize;
    let total = cap + 5;
    let mut ids = Vec::with_capacity(total);
    for i in 0..total {
        let id = invoke_append_content(
            &controller,
            generation,
            root_scope.clone(),
            json!({
                "custom_type": "note",
                "visibility": "both",
                "text": format!("msg-{i}")
            }),
        )
        .await;
        ids.push(id);
    }

    let drained = controller
        .session_log
        .take_content_updates_for_session(&root.id);
    assert_eq!(
        drained.len(),
        cap,
        "pending content_updates queue must stay bounded at {cap}"
    );
    assert_eq!(
        drained.first().unwrap().0,
        ids[5],
        "oldest content updates must be evicted first"
    );
    assert_eq!(drained.last().unwrap().0, ids[total - 1]);
}
