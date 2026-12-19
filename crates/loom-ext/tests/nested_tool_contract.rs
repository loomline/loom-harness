use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::cancellation::CancellationToken;
use loom_core::{ErrorKind, LoomError, ToolOrigin, ToolResult};
use loom_ext::*;
use serde_json::json;

mod support;
use support::*;

#[derive(Default)]
struct CaptureSink {
    requests: Mutex<Vec<(String, u64, NestedToolRequest)>>,
}

#[async_trait]
impl NestedToolExecutor for CaptureSink {
    async fn execute_tool(
        &self,
        extension_id: &str,
        generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        self.requests
            .lock()
            .unwrap()
            .push((extension_id.to_string(), generation.get(), request));
        Ok(ToolResult::text("nested ok"))
    }
}

fn context(requires: &[&str], generation: u64) -> (ExtensionContext, Arc<CaptureSink>) {
    let clock = Arc::new(GenerationClock::new(Generation::new(generation)));
    let manifest = manifest_with_requires("ext", requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::default()).unwrap();
    let context = ExtensionContext::new(
        ExtensionId::new("ext"),
        Generation::new(generation),
        grant,
        clock,
    );
    let sink = Arc::new(CaptureSink::default());
    (context.with_nested_tool_executor(sink.clone()), sink)
}

#[test]
fn execute_tool_requires_capability_executor_and_name() {
    block_on(async {
        let (ctx, _) = context(&[SESSION_WRITE], 1);
        let error = ctx.execute_tool("read", json!({}), None).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains(TOOL_EXECUTE));

        let clock = Arc::new(GenerationClock::new(Generation::new(1)));
        let manifest = manifest_with_requires("ext", &[TOOL_EXECUTE]);
        let grant =
            CapabilityGrant::from_manifest(&manifest, &HostCapabilities::default()).unwrap();
        let no_sink =
            ExtensionContext::new(ExtensionId::new("ext"), Generation::new(1), grant, clock);
        let error = no_sink
            .execute_tool("read", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no nested tool executor"));

        let (ctx, _) = context(&[TOOL_EXECUTE], 1);
        let empty = ctx.execute_tool("  ", json!({}), None).await.unwrap_err();
        assert_eq!(empty.kind, ErrorKind::InvalidRequest);
    });
}

#[test]
fn execute_tool_derives_parent_depth_and_child_cancel_from_active_call() {
    block_on(async {
        let (ctx, sink) = context(&[TOOL_EXECUTE], 1);
        let outer = CancellationToken::new();
        let ctx = ctx.with_active_tool_call("outer-call", 2, outer.clone());
        let result = ctx
            .execute_tool("read", json!({"path": "a"}), None)
            .await
            .unwrap();
        assert!(!result.is_error);
        {
            let requests = sink.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let (extension_id, generation, request) = &requests[0];
            assert_eq!(extension_id, "ext");
            assert_eq!(*generation, 1);
            assert_eq!(request.tool_name, "read");
            assert_eq!(request.arguments, json!({"path": "a"}));
            assert_eq!(request.parent_call_id.as_deref(), Some("outer-call"));
            assert_eq!(request.depth, 3);
            assert!(!request.cancel.is_cancelled());
            outer.cancel();
            assert!(request.cancel.is_cancelled());
        }
        ctx.execute_tool(
            "read",
            json!({}),
            Some(NestedToolOptions {
                parent: Some("explicit".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            sink.requests.lock().unwrap()[1].2.parent_call_id.as_deref(),
            Some("explicit")
        );
        assert_eq!(ctx.active_tool_call().unwrap().call_id, "outer-call");
        assert!(format!("{ctx:?}").contains("has_active_tool_call: true"));
    });
}

#[test]
fn execute_tool_without_active_call_starts_at_depth_one() {
    block_on(async {
        let (ctx, sink) = context(&[TOOL_EXECUTE], 1);
        ctx.execute_tool("read", json!({}), None).await.unwrap();
        let requests = sink.requests.lock().unwrap();
        assert_eq!(requests[0].2.depth, 1);
        assert_eq!(requests[0].2.parent_call_id, None);
    });
}

#[test]
fn execute_tool_fails_closed_on_stale_generation() {
    block_on(async {
        let clock = Arc::new(GenerationClock::new(Generation::new(1)));
        let manifest = manifest_with_requires("ext", &[TOOL_EXECUTE]);
        let grant =
            CapabilityGrant::from_manifest(&manifest, &HostCapabilities::default()).unwrap();
        let clock_for_context = clock.clone();
        let context = ExtensionContext::new(
            ExtensionId::new("ext"),
            Generation::new(1),
            grant,
            clock_for_context,
        )
        .with_nested_tool_executor(Arc::new(CaptureSink::default()));
        clock.begin_generation();
        let error = context
            .execute_tool("read", json!({}), None)
            .await
            .unwrap_err();
        assert!(error.message.contains("stale extension generation"));
    });
}

#[test]
fn snapshot_attributes_tools_to_their_registering_origin() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("ext-a", manifest_with_requires("ext-a", &[TOOL_REGISTER]))
            .unwrap();
        api.register_tool(tool("alpha")).unwrap();
    }
    {
        let mut api = builder
            .begin_extension(
                "builtin:core",
                manifest_with_requires("core", &[TOOL_REGISTER]),
            )
            .unwrap();
        api.register_tool(tool("beta")).unwrap();
    }
    let snapshot = builder.publish().unwrap();
    let names: Vec<String> = snapshot
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    let with_origins = snapshot.tools_with_origins();
    assert_eq!(with_origins.len(), 2);
    assert_eq!(with_origins[0].0.name(), "alpha");
    assert_eq!(with_origins[0].1, ToolOrigin::extension("ext-a"));
    assert_eq!(with_origins[1].0.name(), "beta");
    assert_eq!(with_origins[1].1, ToolOrigin::Builtin);
}
