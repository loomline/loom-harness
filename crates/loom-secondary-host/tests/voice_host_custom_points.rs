//! Reference Voice Host fixture exercising host-registered custom gate,
//! transform, and notify points across both native Rust and out-of-process
//! JSON-RPC extensions without `loom-coding-agent` or `loom-script`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, HookDispatchTarget, HookPoint, HookRegistration, LoomError,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiCustomPointHandler, AbiExecutionScope, AbiManifest,
    CustomPointContribution, CustomPointDescriptor, CustomPointKind, CustomPointOutcome,
    ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter,
    ServiceCall, ServiceError, ServiceHandler,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, ScopedServiceRouter,
    StaticRustAdapter, current_custom_point_lease,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};
use tempfile::TempDir;

const POINT_VOICE_ADMIT: &str = "voice.input.admit";
const POINT_VOICE_NORMALIZE: &str = "voice.transcript.normalize";
const POINT_VOICE_TELEMETRY: &str = "voice.telemetry";
const CAP_VOICE_ADMIT: &str = "voice:admit";
const CAP_VOICE_NORMALIZE: &str = "voice:normalize";
const CAP_VOICE_AUDIT: &str = "voice:audit";

fn voice_scope(session_id: &str) -> AbiExecutionScope {
    AbiExecutionScope::root(session_id)
}

fn manifest(id: &str, runtime: &str, caps: &[&str]) -> AbiManifest {
    AbiManifest {
        id: id.to_string(),
        name: id.to_string(),
        version: "0.1.0".to_string(),
        api_version: ABI_API_VERSION,
        runtime: Some(runtime.to_string()),
        requires: caps.iter().map(|c| (*c).to_string()).collect(),
        ..AbiManifest::default()
    }
}

fn admit_descriptor() -> CustomPointDescriptor {
    CustomPointDescriptor {
        point: POINT_VOICE_ADMIT.to_string(),
        kind: CustomPointKind::GateFailClosed,
        input_schema: Some(json!({
            "type": "object",
            "required": ["utterance"],
            "properties": {
                "utterance": { "type": "string" }
            }
        })),
        output_schema: None,
        required_capability: Some(CAP_VOICE_ADMIT.to_string()),
        default_timeout_ms: Some(500),
    }
}

fn normalize_descriptor() -> CustomPointDescriptor {
    CustomPointDescriptor {
        point: POINT_VOICE_NORMALIZE.to_string(),
        kind: CustomPointKind::TransformFailClosed,
        input_schema: Some(json!({
            "type": "object",
            "required": ["text"],
            "properties": {
                "text": { "type": "string" }
            }
        })),
        output_schema: Some(json!({
            "type": "object",
            "required": ["text"],
            "properties": {
                "text": { "type": "string" }
            }
        })),
        required_capability: Some(CAP_VOICE_NORMALIZE.to_string()),
        default_timeout_ms: Some(500),
    }
}

struct AuditService {
    records: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ServiceHandler for AuditService {
    fn service_name(&self) -> &str {
        "voice_audit"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(CAP_VOICE_AUDIT)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let note = call
            .params
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or("empty");
        self.records
            .lock()
            .expect("audit records poisoned")
            .push(format!("{}:{note}", call.extension_id));
        Ok(json!({ "ok": true }))
    }
}

struct ClosureHandler<F>(F);

#[async_trait]
impl<F, Fut> AbiCustomPointHandler for ClosureHandler<F>
where
    F: Fn(Value, AbiExecutionScope, CancellationToken) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<Value, LoomError>> + Send,
{
    async fn invoke(
        &self,
        payload: Value,
        scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, LoomError> {
        (self.0)(payload, scope.clone(), cancel).await
    }
}

struct VoiceNativeExtension {
    id: String,
    caps: Vec<&'static str>,
    custom_points: Vec<CustomPointContribution>,
}

impl NativeExtension for VoiceNativeExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        manifest(&self.id, "native", &self.caps)
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(self.id.clone(), self.origin());
        contribution.custom_points = self.custom_points.clone();
        Ok(contribution)
    }
}

struct LeaseAwareNativeExtension {
    id: String,
    caps: Vec<&'static str>,
    once_hits: Arc<AtomicUsize>,
    order: Arc<Mutex<Vec<String>>>,
}

impl NativeExtension for LeaseAwareNativeExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        manifest(&self.id, "native", &self.caps)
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
        let mut contribution = ExtensionContribution::new(self.id.clone(), self.origin());
        let once_hits = Arc::clone(&self.once_hits);
        let order = Arc::clone(&self.order);
        let ext_id = self.id.clone();

        contribution
            .custom_points
            .push(CustomPointContribution::new(
                POINT_VOICE_ADMIT,
                HookRegistration {
                    name: "native-once".to_string(),
                    stage: -10,
                    once: true,
                    timeout: None,
                    scope: None,
                    point: None,
                    target: HookDispatchTarget::Any,
                    matcher: None,
                },
                Arc::new(ClosureHandler(move |_payload, scope, cancel| {
                    let once_hits = Arc::clone(&once_hits);
                    let router = Arc::clone(&router);
                    let ext_id = ext_id.clone();
                    async move {
                        once_hits.fetch_add(1, Ordering::SeqCst);
                        let lease = current_custom_point_lease()
                            .expect("call lease must be active inside native custom point");
                        router
                            .invoke(ServiceCall {
                                extension_id: ext_id,
                                generation,
                                scope,
                                cancel,
                                service: "voice_audit".to_string(),
                                method: "record".to_string(),
                                params: json!({ "note": "native:admit" }),
                                lease: Some(lease),
                            })
                            .await
                            .map_err(|e| LoomError::new(ErrorKind::Permission, e.to_string()))?;
                        Ok(json!({ "action": "continue" }))
                    }
                })),
            ));
        contribution
            .custom_points
            .push(CustomPointContribution::new(
                POINT_VOICE_NORMALIZE,
                HookRegistration {
                    name: "native-early".to_string(),
                    stage: -50,
                    once: false,
                    timeout: None,
                    scope: None,
                    point: None,
                    target: HookDispatchTarget::Any,
                    matcher: None,
                },
                Arc::new(ClosureHandler(move |payload: Value, _scope, _cancel| {
                    let order = Arc::clone(&order);
                    async move {
                        order
                            .lock()
                            .expect("order poisoned")
                            .push("early".to_string());
                        let text = payload["text"].as_str().unwrap_or_default();
                        Ok(json!({ "text": text.trim().to_lowercase() }))
                    }
                })),
            ));
        contribution
            .custom_points
            .push(CustomPointContribution::new(
                POINT_VOICE_TELEMETRY,
                HookRegistration::new("notify-error"),
                Arc::new(ClosureHandler(|_, _, _| async {
                    Err(LoomError::new(ErrorKind::Internal, "telemetry boom"))
                })),
            ));
        Ok(contribution)
    }
}

fn write_rpc_voice_plugin(dir: &TempDir) -> std::path::PathBuf {
    let script = dir.path().join("voice_rpc_ext.py");
    let source = r#"import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        result = {
            "protocol_version": 1,
            "api_version": 1,
            "custom_points": [
                {
                    "point": "voice.input.admit",
                    "name": "rpc-admit",
                    "stage": 10
                },
                {
                    "point": "voice.transcript.normalize",
                    "name": "rpc-normalize",
                    "stage": 20
                }
            ]
        }
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": result}) + "\n")
        sys.stdout.flush()
    elif method == "custom_point/call":
        point = params.get("point")
        payload = params.get("payload") or {}
        lease = params.get("call_lease")
        scope = params.get("scope")
        if lease is not None:
            cb_id = "cb-" + str(req_id)
            cb = {
                "jsonrpc": "2.0",
                "id": cb_id,
                "method": "service/invoke",
                "params": {
                    "service": "voice_audit",
                    "method": "record",
                    "params": {"note": "rpc:" + str(point)},
                    "call_lease": lease,
                    "scope": scope
                }
            }
            sys.stdout.write(json.dumps(cb) + "\n")
            sys.stdout.flush()
            cb_resp = sys.stdin.readline()
            parsed = json.loads(cb_resp)
            if "error" in parsed:
                sys.stdout.write(json.dumps({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32000, "message": str(parsed["error"])}
                }) + "\n")
                sys.stdout.flush()
                continue
        if point == "voice.input.admit":
            utt = payload.get("utterance", "")
            if "BLOCK" in utt:
                out = {"action": "deny", "reason": "blocked by rpc policy"}
            else:
                out = {"action": "continue"}
        elif point == "voice.transcript.normalize":
            text = payload.get("text", "")
            if text == "bad_output":
                out = {"wrong_field": 123}
            else:
                out = {"text": text + " [rpc]"}
        else:
            out = payload
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": out}) + "\n")
        sys.stdout.flush()
    elif method == "shutdown":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": {}}) + "\n")
        sys.stdout.flush()
        break
"#;
    std::fs::write(&script, source).expect("write rpc voice plugin");
    script
}

fn rpc_spec(id: &str, script: &std::path::Path, caps: &[&str]) -> ExtensionLoadSpec {
    let mut m = manifest(id, RPC_RUNTIME_KIND, caps);
    m.runtime_config = json!({
        "command": ["python3", script.to_string_lossy()],
        "timeout_ms": 5000
    });
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: m,
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn voice_host_rejects_closed_hook_collision_unregistered_points_and_missing_caps() {
    let host = CompositeExtensionHost::builder()
        .with_adapter(Arc::new(StaticRustAdapter::new()))
        .with_capabilities([HOOK_REGISTER, CAP_VOICE_ADMIT])
        .build();

    let err = host
        .register_custom_point(CustomPointDescriptor {
            point: HookPoint::ToolBefore.as_str().to_string(),
            kind: CustomPointKind::GateFailClosed,
            input_schema: None,
            output_schema: None,
            required_capability: None,
            default_timeout_ms: None,
        })
        .expect_err("collision with HookPoint must fail");
    assert_eq!(err.kind, ErrorKind::Config);

    let err = host
        .register_custom_point(CustomPointDescriptor {
            point: "session_start".to_string(),
            kind: CustomPointKind::Notify,
            input_schema: None,
            output_schema: None,
            required_capability: None,
            default_timeout_ms: None,
        })
        .expect_err("collision with lifecycle event must fail");
    assert_eq!(err.kind, ErrorKind::Config);

    let native = Arc::new(StaticRustAdapter::new());
    native.register(Arc::new(VoiceNativeExtension {
        id: "unregistered-sub".to_string(),
        caps: vec![HOOK_REGISTER],
        custom_points: vec![CustomPointContribution::new(
            "voice.does.not.exist",
            HookRegistration::new("bad"),
            Arc::new(ClosureHandler(|_, _, _| async {
                Ok(json!({"action": "continue"}))
            })),
        )],
    }));
    native.register(Arc::new(VoiceNativeExtension {
        id: "missing-cap".to_string(),
        caps: vec![HOOK_REGISTER],
        custom_points: vec![CustomPointContribution::new(
            POINT_VOICE_ADMIT,
            HookRegistration::new("no-cap"),
            Arc::new(ClosureHandler(|_, _, _| async {
                Ok(json!({"action": "continue"}))
            })),
        )],
    }));

    let host = CompositeExtensionHost::builder()
        .with_adapter(native)
        .with_capabilities([HOOK_REGISTER, CAP_VOICE_ADMIT])
        .with_custom_point(admit_descriptor())
        .expect("register custom point on builder")
        .build();

    let source = InMemoryExtensionSource::new(vec![
        ExtensionLoadSpec {
            id: "unregistered-sub".to_string(),
            origin: ExtensionOrigin::extension("unregistered-sub"),
            manifest: manifest("unregistered-sub", "native", &[HOOK_REGISTER]),
            root_dir: None,
            config: json!({}),
            consented_capabilities: None,
        },
        ExtensionLoadSpec {
            id: "missing-cap".to_string(),
            origin: ExtensionOrigin::extension("missing-cap"),
            manifest: manifest("missing-cap", "native", &[HOOK_REGISTER]),
            root_dir: None,
            config: json!({}),
            consented_capabilities: None,
        },
    ]);

    let report = host
        .load(&source, voice_scope("voice-load-errors"))
        .await
        .expect("partial load returns per-extension errors");
    assert!(report.loaded_extension_ids.is_empty());
    assert!(
        report
            .load_errors
            .iter()
            .any(|e| e.extension_id == "unregistered-sub" && e.message.contains("not registered"))
    );
    assert!(
        report
            .load_errors
            .iter()
            .any(|e| e.extension_id == "missing-cap" && e.message.contains(CAP_VOICE_ADMIT))
    );
}

#[tokio::test]
async fn voice_host_composes_native_and_rpc_custom_points_with_leases_schemas_and_lifecycle() {
    let temp = TempDir::new().expect("tempdir");
    let script = write_rpc_voice_plugin(&temp);
    let audit_records = Arc::new(Mutex::new(Vec::new()));
    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(AuditService {
        records: Arc::clone(&audit_records),
    }));

    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let once_hits = Arc::new(AtomicUsize::new(0));

    let native = Arc::new(StaticRustAdapter::new());
    native.register(Arc::new(LeaseAwareNativeExtension {
        id: "native-voice".to_string(),
        caps: vec![
            HOOK_REGISTER,
            CAP_VOICE_ADMIT,
            CAP_VOICE_NORMALIZE,
            CAP_VOICE_AUDIT,
        ],
        once_hits: Arc::clone(&once_hits),
        order: Arc::clone(&order),
    }));

    let host = CompositeExtensionHost::builder()
        .with_adapter(native)
        .with_adapter(Arc::new(RpcRuntimeAdapter::new()))
        .with_router(router)
        .with_capabilities([
            HOOK_REGISTER,
            CAP_VOICE_ADMIT,
            CAP_VOICE_NORMALIZE,
            CAP_VOICE_AUDIT,
        ])
        .with_custom_point(admit_descriptor())
        .expect("register admit")
        .with_custom_point(normalize_descriptor())
        .expect("register normalize")
        .with_custom_point(CustomPointDescriptor {
            point: POINT_VOICE_TELEMETRY.to_string(),
            kind: CustomPointKind::Notify,
            input_schema: None,
            output_schema: None,
            required_capability: None,
            default_timeout_ms: None,
        })
        .expect("register telemetry")
        .build();

    let source = InMemoryExtensionSource::new(vec![
        ExtensionLoadSpec {
            id: "native-voice".to_string(),
            origin: ExtensionOrigin::extension("native-voice"),
            manifest: manifest(
                "native-voice",
                "native",
                &[
                    HOOK_REGISTER,
                    CAP_VOICE_ADMIT,
                    CAP_VOICE_NORMALIZE,
                    CAP_VOICE_AUDIT,
                ],
            ),
            root_dir: None,
            config: json!({}),
            consented_capabilities: None,
        },
        rpc_spec(
            "rpc-voice",
            &script,
            &[
                HOOK_REGISTER,
                CAP_VOICE_ADMIT,
                CAP_VOICE_NORMALIZE,
                CAP_VOICE_AUDIT,
            ],
        ),
    ]);

    let scope = voice_scope("voice-s1");
    let report = host
        .load(&source, scope.clone())
        .await
        .expect("load voice extensions");
    assert_eq!(report.load_errors, vec![], "unexpected load errors");

    let outcome = host
        .dispatch_custom_point(
            POINT_VOICE_ADMIT,
            json!({ "utterance": "hello world" }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("admit allowed");
    assert_eq!(outcome, CustomPointOutcome::Allowed);

    let blocked = host
        .dispatch_custom_point(
            POINT_VOICE_ADMIT,
            json!({ "utterance": "please BLOCK this" }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("admit returns blocked outcome");
    assert_eq!(
        blocked,
        CustomPointOutcome::Blocked {
            reason: "blocked by rpc policy".to_string()
        }
    );
    assert_eq!(once_hits.load(Ordering::SeqCst), 1);

    let recorded = audit_records.lock().expect("audit lock").clone();
    assert!(recorded.iter().any(|r| r == "native-voice:native:admit"));
    assert!(
        recorded
            .iter()
            .any(|r| r == "rpc-voice:rpc:voice.input.admit")
    );

    let transformed = host
        .dispatch_custom_point(
            POINT_VOICE_NORMALIZE,
            json!({ "text": "  Hello Voice  " }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("transform succeeds");
    assert_eq!(
        transformed,
        CustomPointOutcome::Transformed(json!({ "text": "hello voice [rpc]" }))
    );
    assert_eq!(
        *order.lock().expect("order lock"),
        vec!["early".to_string()]
    );

    let input_err = host
        .dispatch_custom_point(
            POINT_VOICE_ADMIT,
            json!({ "missing": true }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect_err("input schema mismatch must fail closed");
    assert_eq!(input_err.kind, ErrorKind::InvalidRequest);

    let output_err = host
        .dispatch_custom_point(
            POINT_VOICE_NORMALIZE,
            json!({ "text": "BAD_OUTPUT" }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect_err("output schema mismatch must fail closed");
    assert_eq!(output_err.kind, ErrorKind::InvalidRequest);

    let notified = host
        .dispatch_custom_point(
            POINT_VOICE_TELEMETRY,
            json!({ "latency_ms": 12 }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("notify swallows handler errors");
    assert_eq!(notified, CustomPointOutcome::Notified);

    host.register_custom_point(CustomPointDescriptor {
        point: POINT_VOICE_TELEMETRY.to_string(),
        kind: CustomPointKind::Notify,
        input_schema: Some(json!({
            "type": "object",
            "required": ["ok"]
        })),
        output_schema: None,
        required_capability: None,
        default_timeout_ms: Some(250),
    })
    .expect("replace custom point descriptor");
    assert!(
        host.dispatch_custom_point(
            POINT_VOICE_TELEMETRY,
            json!({ "missing": true }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .is_err(),
        "replaced descriptor schema must take effect"
    );
    assert!(
        host.unregister_custom_point(POINT_VOICE_TELEMETRY)
            .is_some()
    );
    assert!(
        host.dispatch_custom_point(
            POINT_VOICE_TELEMETRY,
            json!({ "ok": true }),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .is_err(),
        "disabled custom point must reject dispatch"
    );

    host.shutdown(scope).await.expect("shutdown voice host");
}

#[tokio::test]
async fn voice_host_enforces_timeout_and_cancellation() {
    let native = Arc::new(StaticRustAdapter::new());
    native.register(Arc::new(VoiceNativeExtension {
        id: "slow-voice".to_string(),
        caps: vec![HOOK_REGISTER],
        custom_points: vec![CustomPointContribution::new(
            "voice.slow",
            HookRegistration::new("slow"),
            Arc::new(ClosureHandler(|_, _, cancel: CancellationToken| async move {
                tokio::select! {
                    _ = cancel.cancelled() => Err(LoomError::new(ErrorKind::Cancelled, "cancelled")),
                    _ = tokio::time::sleep(Duration::from_millis(500)) => Ok(json!({"action": "continue"})),
                }
            })),
        )],
    }));
    let host = CompositeExtensionHost::builder()
        .with_adapter(native)
        .with_capabilities([HOOK_REGISTER])
        .with_custom_point(CustomPointDescriptor {
            point: "voice.slow".to_string(),
            kind: CustomPointKind::GateFailClosed,
            input_schema: None,
            output_schema: None,
            required_capability: None,
            default_timeout_ms: Some(25),
        })
        .expect("register slow point")
        .build();
    let source = InMemoryExtensionSource::new(vec![ExtensionLoadSpec {
        id: "slow-voice".to_string(),
        origin: ExtensionOrigin::extension("slow-voice"),
        manifest: manifest("slow-voice", "native", &[HOOK_REGISTER]),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }]);
    let scope = voice_scope("voice-timeout");
    host.load(&source, scope.clone()).await.expect("load slow");

    let timeout_err = host
        .dispatch_custom_point(
            "voice.slow",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect_err("slow handler must time out");
    assert_eq!(timeout_err.kind, ErrorKind::Timeout);

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancel_err = host
        .dispatch_custom_point("voice.slow", json!({}), scope, cancel)
        .await
        .expect_err("cancelled token must fail closed");
    assert_eq!(cancel_err.kind, ErrorKind::Cancelled);
}

#[tokio::test]
async fn voice_host_does_not_burn_once_handler_on_timeout_or_error_and_cancels_child_token() {
    let attempt = Arc::new(AtomicUsize::new(0));
    let captured_cancel = Arc::new(Mutex::new(None::<CancellationToken>));
    let attempt_cb = Arc::clone(&attempt);
    let captured_cancel_cb = Arc::clone(&captured_cancel);

    let native = Arc::new(StaticRustAdapter::new());
    native.register(Arc::new(VoiceNativeExtension {
        id: "flaky-once".to_string(),
        caps: vec![HOOK_REGISTER],
        custom_points: vec![CustomPointContribution::new(
            "voice.flaky",
            HookRegistration {
                name: "flaky-once".to_string(),
                stage: 0,
                once: true,
                timeout: Some(Duration::from_millis(25)),
                scope: None,
                point: None,
                target: HookDispatchTarget::Any,
                matcher: None,
            },
            Arc::new(ClosureHandler(move |_, _, cancel: CancellationToken| {
                let n = attempt_cb.fetch_add(1, Ordering::SeqCst);
                let slot = Arc::clone(&captured_cancel_cb);
                async move {
                    match n {
                        0 => {
                            *slot.lock().expect("captured cancel lock") = Some(cancel);
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            Ok(json!({ "action": "continue" }))
                        }
                        1 => Err(LoomError::new(ErrorKind::Internal, "transient failure")),
                        _ => Ok(json!({ "action": "continue" })),
                    }
                }
            })),
        )],
    }));

    let host = CompositeExtensionHost::builder()
        .with_adapter(native)
        .with_capabilities([HOOK_REGISTER])
        .with_custom_point(CustomPointDescriptor {
            point: "voice.flaky".to_string(),
            kind: CustomPointKind::GateFailClosed,
            input_schema: None,
            output_schema: None,
            required_capability: None,
            default_timeout_ms: None,
        })
        .unwrap()
        .build();
    let source = InMemoryExtensionSource::new(vec![ExtensionLoadSpec {
        id: "flaky-once".to_string(),
        origin: ExtensionOrigin::extension("flaky-once"),
        manifest: manifest("flaky-once", "native", &[HOOK_REGISTER]),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }]);
    let scope = voice_scope("voice-once-retry");
    host.load(&source, scope.clone()).await.unwrap();

    // Attempt 0: times out and cancels child token; `once` must NOT be burned.
    let err1 = host
        .dispatch_custom_point(
            "voice.flaky",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect_err("first call must time out");
    assert_eq!(err1.kind, ErrorKind::Timeout);
    assert!(
        captured_cancel
            .lock()
            .expect("captured cancel lock")
            .as_ref()
            .expect("cancel token captured")
            .is_cancelled(),
        "timed-out handler's child CancellationToken must be cancelled"
    );

    // Attempt 1: returns error; `once` must STILL not be burned.
    let err2 = host
        .dispatch_custom_point(
            "voice.flaky",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect_err("second call must fail");
    assert_eq!(err2.kind, ErrorKind::Internal);

    // Attempt 2: succeeds and NOW burns `once`.
    let ok = host
        .dispatch_custom_point(
            "voice.flaky",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("third call must succeed");
    assert_eq!(ok, CustomPointOutcome::Allowed);
    assert_eq!(attempt.load(Ordering::SeqCst), 3);

    // Attempt 3: skipped because `once` was burned after success.
    let skipped = host
        .dispatch_custom_point("voice.flaky", json!({}), scope, CancellationToken::new())
        .await
        .expect("fourth call must skip already-fired once handler");
    assert_eq!(skipped, CustomPointOutcome::Allowed);
    assert_eq!(attempt.load(Ordering::SeqCst), 3);
}
