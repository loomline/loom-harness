//! Regression tests verifying `StaticAdapterGeneration::with_call_leases`
//! never mutates live generation leases or races across concurrent scopes.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{CancellationToken, HookRegistration, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::abi::{
    AbiCustomPointHandler, AbiExecutionScope, AbiManifest, AgentKind, CustomPointContribution,
    CustomPointDescriptor, CustomPointKind, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, ScopePolicy, ServiceCall, ServiceError,
    ServiceHandler, TOOL_REGISTER, ToolContribution,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, ScopedServiceRouter,
    StaticRustAdapter,
};
use serde_json::{Value, json};

const CAP_PROBE: &str = "probe:invoke";
const CAP_POINT: &str = "probe:point";
const POINT_NAME: &str = "probe.event";

struct ProbeService {
    seen_kinds: Arc<Mutex<Vec<(String, AgentKind)>>>,
}

#[async_trait]
impl ServiceHandler for ProbeService {
    fn service_name(&self) -> &str {
        "probe"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(CAP_PROBE)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.seen_kinds
            .lock()
            .expect("seen_kinds poisoned")
            .push((call.extension_id.clone(), call.scope.agent_kind.clone()));
        Ok(json!({
            "extension_id": call.extension_id,
            "agent_kind": format!("{:?}", call.scope.agent_kind),
            "session_id": call.scope.session_id,
        }))
    }
}

struct RouterProbeTool {
    name: &'static str,
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl Tool for RouterProbeTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "invokes probe service through extension router"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            ctx.cancel,
            "probe",
            "ping",
            json!({}),
        );
        match self.router.invoke(call).await {
            Ok(val) => ToolResult::text(val.to_string()),
            Err(err) => ToolResult::error(err.to_string()),
        }
    }
}

struct ProbePointHandler {
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl AbiCustomPointHandler for ProbePointHandler {
    async fn invoke(
        &self,
        _payload: Value,
        _scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, LoomError> {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            cancel,
            "probe",
            "ping",
            json!({}),
        );
        self.router
            .invoke(call)
            .await
            .map_err(|err| LoomError::config(err.to_string()))
    }
}

struct ProbeNativeExt {
    id: String,
    tool_name: &'static str,
    subscribe_point: bool,
    caps: Vec<&'static str>,
}

impl NativeExtension for ProbeNativeExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let mut m = AbiManifest::minimal(&self.id, "1.0.0");
        m.runtime = Some("native".to_string());
        m.requires = self.caps.iter().map(|s| (*s).to_string()).collect();
        m
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(0, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut c = ExtensionContribution::new(&self.id, self.origin());
        c.tools.push(ToolContribution::new(
            self.origin(),
            Arc::new(RouterProbeTool {
                name: self.tool_name,
                extension_id: self.id.clone(),
                generation,
                router: router.clone(),
            }),
        ));
        if self.subscribe_point {
            c.custom_points.push(CustomPointContribution::new(
                POINT_NAME,
                HookRegistration::new("sub"),
                Arc::new(ProbePointHandler {
                    extension_id: self.id.clone(),
                    generation,
                    router,
                }),
            ));
        }
        Ok(c)
    }
}

fn spec(ext: &ProbeNativeExt) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: ext.id.clone(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

fn first_text(res: &ToolResult) -> &str {
    res.content
        .iter()
        .find_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("expected text block")
}

fn tool_ctx(call_id: &str, tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        execution: loom_core::ExecutionRef::new("s", "a", "i"),
        attempt: 1,
        resume: None,
        context: None,
    }
}

#[tokio::test]
async fn dispatch_custom_point_preserves_live_generation_leases_for_all_native_extensions() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(ProbeService {
        seen_kinds: Arc::clone(&seen),
    }));

    let nonsub = Arc::new(ProbeNativeExt {
        id: "ext-nonsub".to_string(),
        tool_name: "nonsub_probe",
        subscribe_point: false,
        caps: vec![TOOL_REGISTER, CAP_PROBE],
    });
    let sub = Arc::new(ProbeNativeExt {
        id: "ext-sub".to_string(),
        tool_name: "sub_probe",
        subscribe_point: true,
        caps: vec![TOOL_REGISTER, HOOK_REGISTER, CAP_PROBE, CAP_POINT],
    });

    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(nonsub.clone());
    adapter.register(sub.clone());

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_router(router)
        .with_capabilities([TOOL_REGISTER, HOOK_REGISTER, CAP_PROBE, CAP_POINT])
        .with_custom_point(CustomPointDescriptor {
            point: POINT_NAME.to_string(),
            kind: CustomPointKind::Notify,
            input_schema: None,
            output_schema: None,
            required_capability: Some(CAP_POINT.to_string()),
            default_timeout_ms: None,
        })
        .unwrap()
        .build();

    let source = InMemoryExtensionSource::new(vec![spec(&nonsub), spec(&sub)]);
    let root_scope = AbiExecutionScope::root("sess-root");
    host.load(&source, root_scope.clone()).await.unwrap();

    // Dispatch custom point with a different scope (only `ext-sub` subscribes).
    let sub_scope = AbiExecutionScope::child(&root_scope, "sess-child");
    host.dispatch_custom_point(POINT_NAME, json!({}), sub_scope, CancellationToken::new())
        .await
        .unwrap();

    // Both non-subscribing and subscribing extensions' live generation-scoped
    // tools must STILL hold their live root generation leases afterward!
    let live = host.contributions();
    let nonsub_tool = live
        .tools()
        .find(|t| t.tool.name() == "nonsub_probe")
        .unwrap()
        .tool
        .clone();
    let sub_tool = live
        .tools()
        .find(|t| t.tool.name() == "sub_probe")
        .unwrap()
        .tool
        .clone();

    let r1 = nonsub_tool
        .execute(json!({}), tool_ctx("c1", "nonsub_probe"))
        .await;
    assert!(!r1.is_error, "non-subscriber lease wiped: {r1:?}");
    let v1: Value = serde_json::from_str(first_text(&r1)).unwrap();
    assert_eq!(v1["agent_kind"], "Root");
    assert_eq!(v1["session_id"], "sess-root");

    let r2 = sub_tool
        .execute(json!({}), tool_ctx("c2", "sub_probe"))
        .await;
    assert!(
        !r2.is_error,
        "subscriber generation lease clobbered: {r2:?}"
    );
    let v2: Value = serde_json::from_str(first_text(&r2)).unwrap();
    assert_eq!(v2["agent_kind"], "Root");
    assert_eq!(v2["session_id"], "sess-root");
}

#[tokio::test]
async fn concurrent_scoped_contributions_isolate_subagent_and_root_leases() {
    let router = Arc::new(ScopedServiceRouter::new());
    router.set_scope_policy_resolver(Arc::new(|scope| match scope.agent_kind {
        AgentKind::Root => ScopePolicy::root_unrestricted(),
        _ => ScopePolicy::subagent_default().deny(CAP_PROBE),
    }));
    let seen = Arc::new(Mutex::new(Vec::new()));
    router.register_service(Arc::new(ProbeService {
        seen_kinds: Arc::clone(&seen),
    }));

    let ext = Arc::new(ProbeNativeExt {
        id: "ext-scope".to_string(),
        tool_name: "scope_probe",
        subscribe_point: false,
        caps: vec![TOOL_REGISTER, CAP_PROBE],
    });
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(ext.clone());

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_router(router)
        .with_capabilities([TOOL_REGISTER, CAP_PROBE])
        .build();

    let source = InMemoryExtensionSource::new(vec![spec(&ext)]);
    host.load(&source, AbiExecutionScope::root("sess-root"))
        .await
        .unwrap();

    // Materialize subagent first, then root concurrently — previously the
    // second call overwrote `entry.active_lease` so the subagent tool escalated to Root!
    let root_scope = AbiExecutionScope::root("sess-root");
    let sub_contribs = host.scoped_contributions(AbiExecutionScope::child(&root_scope, "sess-sub"));
    let root_contribs = host.scoped_contributions(root_scope);

    let sub_tool = sub_contribs
        .tools()
        .find(|t| t.tool.name() == "scope_probe")
        .unwrap()
        .tool
        .clone();
    let root_tool = root_contribs
        .tools()
        .find(|t| t.tool.name() == "scope_probe")
        .unwrap()
        .tool
        .clone();

    let (sub_res, root_res) = tokio::join!(
        sub_tool.execute(json!({}), tool_ctx("cs", "scope_probe")),
        root_tool.execute(json!({}), tool_ctx("cr", "scope_probe")),
    );

    assert!(
        sub_res.is_error,
        "subagent tool must be denied by ScopePolicy instead of escalating to root: {sub_res:?}"
    );
    assert!(
        first_text(&sub_res).contains("Subagent"),
        "expected subagent denial, got: {sub_res:?}"
    );
    assert!(
        !root_res.is_error,
        "root tool must succeed with root lease: {root_res:?}"
    );
    let root_val: Value = serde_json::from_str(first_text(&root_res)).unwrap();
    assert_eq!(root_val["agent_kind"], "Root");
    assert_eq!(root_val["session_id"], "sess-root");
}
