//! Regression tests ensuring RPC `service/invoke` resolves callers strictly
//! from explicit `call_lease` / wire `call_id` with zero ambient scope or
//! deepest-active-call fallback heuristics.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ToolContext};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, CONTEXT_READ, CallLease,
    EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter,
    MIDDLEWARE_REGISTER, MODEL_REQUEST, RuntimeAdapter, ServiceCall, ServiceError, TOOL_INTERCEPT,
    TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};
use tokio::sync::Notify;

const STANDARD_CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    EVENT_SUBSCRIBE,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    CONTEXT_READ,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
    "custom:echo",
];

fn standard_caps() -> BTreeSet<String> {
    STANDARD_CAPS.iter().map(|s| (*s).to_string()).collect()
}

fn v2_spec(id: &str) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": ["--v2"],
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 300,
                    "max_stderr_line_bytes": 4096
                }
            }),
            requires: STANDARD_CAPS.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    }
}

type StrictCallRecord = (String, String, Option<String>, Option<String>);
type OverlapCallRecord = (String, Option<String>, Option<String>);

struct StrictRecordingRouter {
    calls: Mutex<Vec<StrictCallRecord>>,
}

impl StrictRecordingRouter {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take_calls(&self) -> Vec<StrictCallRecord> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl HostServiceRouter for StrictRecordingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let parent_id = call
            .params
            .get("options")
            .and_then(|opts| opts.get("parent_call_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        self.calls.lock().unwrap().push((
            call.scope.session_id.clone(),
            call.service.clone(),
            call.lease.as_ref().map(|l| l.as_str().to_string()),
            parent_id.clone(),
        ));
        Ok(json!({
            "seen_session_id": call.scope.session_id,
            "parent_call_id": parent_id,
        }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["custom".to_string(), "nested_tool".to_string()]
    }
}

#[tokio::test]
async fn service_invoke_fails_closed_on_missing_wrong_or_expired_call_lease() {
    let scope = AbiExecutionScope::root("sess-strict");
    let lease = CallLease::new("lease-live");
    let host_caps = standard_caps();
    let router = Arc::new(StrictRecordingRouter::new());
    let generation = RpcRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![v2_spec("v2-strict")],
            host_caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let tool = generation
        .scoped_contributions(
            loom_ext::abi::ScopedContributionsRequest::new(scope).with_lease("v2-strict", lease),
        )
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();

    // 1. Missing call_lease on a leased call fails closed.
    let missing_lease = tool
        .execute(
            json!({
                "service": "custom",
                "method": "echo",
                "params": {},
                "omit_call_lease": true
            }),
            ToolContext {
                call_id: "strict-missing".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(missing_lease.is_error);
    assert_eq!(
        missing_lease.structured_output().unwrap()["service_error"]["data"]["code"],
        json!("lease_invalid")
    );

    // 2. Wrong/foreign call_lease fails closed.
    let wrong_lease = tool
        .execute(
            json!({
                "service": "custom",
                "method": "echo",
                "params": {},
                "override_lease": "lease-foreign"
            }),
            ToolContext {
                call_id: "strict-wrong".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(wrong_lease.is_error);
    assert_eq!(
        wrong_lease.structured_output().unwrap()["service_error"]["data"]["code"],
        json!("lease_invalid")
    );

    // 3. Omitting both call_id and call_lease fails closed.
    let neither = tool
        .execute(
            json!({
                "service": "custom",
                "method": "echo",
                "params": {},
                "omit_call_id": true,
                "omit_call_lease": true
            }),
            ToolContext {
                call_id: "strict-neither".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(neither.is_error);
    assert_eq!(
        neither.structured_output().unwrap()["service_error"]["data"]["code"],
        json!("lease_invalid")
    );

    // 4. Unknown call_id fails closed even when carrying a valid lease.
    let unknown_id = tool
        .execute(
            json!({
                "service": "custom",
                "method": "echo",
                "params": {},
                "spoof_call_id": "inactive-call-id"
            }),
            ToolContext {
                call_id: "strict-unknown".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(unknown_id.is_error);
    assert_eq!(
        unknown_id.structured_output().unwrap()["service_error"]["data"]["code"],
        json!("lease_invalid")
    );

    assert!(router.take_calls().is_empty());

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn concurrent_sessions_and_overlapping_same_session_calls_never_cross_contaminate() {
    struct OverlapRouter {
        both_entered: Arc<Notify>,
        release: Arc<Notify>,
        entered: Mutex<usize>,
        calls: Mutex<Vec<OverlapCallRecord>>,
    }

    #[async_trait]
    impl HostServiceRouter for OverlapRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            let parent_id = call
                .params
                .get("options")
                .and_then(|opts| opts.get("parent_call_id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let wait_for_peer = call.params.get("barrier").and_then(Value::as_bool) == Some(true);
            if wait_for_peer {
                let notify_now = {
                    let mut count = self.entered.lock().unwrap();
                    *count += 1;
                    *count == 2
                };
                if notify_now {
                    self.both_entered.notify_waiters();
                } else {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(3), self.both_entered.notified())
                            .await;
                }
                let _ = tokio::time::timeout(Duration::from_secs(3), self.release.notified()).await;
            }
            self.calls.lock().unwrap().push((
                call.scope.session_id.clone(),
                call.lease.as_ref().map(|l| l.as_str().to_string()),
                parent_id.clone(),
            ));
            Ok(json!({
                "seen_session_id": call.scope.session_id,
                "parent_call_id": parent_id,
            }))
        }

        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            vec!["nested_tool".to_string()]
        }
    }

    let both_entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let router = Arc::new(OverlapRouter {
        both_entered: Arc::clone(&both_entered),
        release: Arc::clone(&release),
        entered: Mutex::new(0),
        calls: Mutex::new(Vec::new()),
    });
    let host_caps = standard_caps();
    let generation = RpcRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![v2_spec("v2-overlap")],
            host_caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    // Two overlapping tool calls in the same session: root (depth 0) and nested
    // (depth 1). Each must observe its own host_call_id, never deepest-active-call.
    let scope_same = AbiExecutionScope::root("sess-same");
    let root_tool = generation
        .scoped_contributions(
            loom_ext::abi::ScopedContributionsRequest::new(scope_same.clone())
                .with_lease("v2-overlap", CallLease::new("lease-root")),
        )
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();
    let nested_tool = generation
        .scoped_contributions(
            loom_ext::abi::ScopedContributionsRequest::new(scope_same)
                .with_lease("v2-overlap", CallLease::new("lease-nested")),
        )
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();

    // Release the barrier shortly after both calls enter the router.
    let release_clone = Arc::clone(&release);
    let waiter_clone = Arc::clone(&both_entered);
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(3), waiter_clone.notified()).await;
        release_clone.notify_waiters();
    });

    let (res_root, res_nested) = tokio::join!(
        root_tool.execute(
            json!({
                "service": "nested_tool",
                "method": "execute",
                "params": { "name": "step_root", "barrier": true }
            }),
            ToolContext {
                call_id: "root-call".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                nested_depth: 0,
                ..Default::default()
            },
        ),
        nested_tool.execute(
            json!({
                "service": "nested_tool",
                "method": "execute",
                "params": { "name": "step_nested", "barrier": true }
            }),
            ToolContext {
                call_id: "root-call:nested-1".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                nested_depth: 1,
                ..Default::default()
            },
        ),
    );
    assert!(!res_root.is_error, "{:?}", res_root.error);
    assert!(!res_nested.is_error, "{:?}", res_nested.error);
    assert_eq!(
        res_root.structured_output().unwrap()["parent_call_id"],
        json!("root-call")
    );
    assert_eq!(
        res_nested.structured_output().unwrap()["parent_call_id"],
        json!("root-call:nested-1")
    );

    // Concurrent calls across two distinct sessions with the same host call_id.
    let both_entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let router_dual = Arc::new(OverlapRouter {
        both_entered: Arc::clone(&both_entered),
        release: Arc::clone(&release),
        entered: Mutex::new(0),
        calls: Mutex::new(Vec::new()),
    });
    let gen_dual = RpcRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            2,
            vec![v2_spec("v2-dual")],
            host_caps.clone(),
            router_dual,
        ))
        .await
        .unwrap();
    let tool_a = gen_dual
        .scoped_contributions(
            loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("sess-a"))
                .with_lease("v2-dual", CallLease::new("lease-sess-a")),
        )
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();
    let tool_b = gen_dual
        .scoped_contributions(
            loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("sess-b"))
                .with_lease("v2-dual", CallLease::new("lease-sess-b")),
        )
        .tools()
        .find(|t| t.tool.name() == "call_service")
        .unwrap()
        .tool
        .clone();
    let release_clone = Arc::clone(&release);
    let waiter_clone = Arc::clone(&both_entered);
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(3), waiter_clone.notified()).await;
        release_clone.notify_waiters();
    });
    let (res_a, res_b) = tokio::join!(
        tool_a.execute(
            json!({
                "service": "nested_tool",
                "method": "execute",
                "params": { "name": "a", "barrier": true },
                "spoof_scope": { "session_id": "sess-evil" }
            }),
            ToolContext {
                call_id: "same-host-id".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        ),
        tool_b.execute(
            json!({
                "service": "nested_tool",
                "method": "execute",
                "params": { "name": "b", "barrier": true },
                "spoof_scope": { "session_id": "sess-evil" }
            }),
            ToolContext {
                call_id: "same-host-id".to_string(),
                tool_name: "call_service".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        ),
    );
    assert!(!res_a.is_error, "{:?}", res_a.error);
    assert!(!res_b.is_error, "{:?}", res_b.error);
    assert_eq!(
        res_a.structured_output().unwrap()["seen_session_id"],
        json!("sess-a")
    );
    assert_eq!(
        res_b.structured_output().unwrap()["seen_session_id"],
        json!("sess-b")
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
    gen_dual.shutdown(Duration::from_secs(1)).await.unwrap();
}

struct RevocableGuard {
    token: String,
    active: Arc<Mutex<BTreeSet<String>>>,
    dropped: Arc<tokio::sync::Notify>,
}

impl Drop for RevocableGuard {
    fn drop(&mut self) {
        self.active.lock().unwrap().remove(&self.token);
        self.dropped.notify_waiters();
    }
}

struct GuardedLeaseRouter {
    active: Arc<Mutex<BTreeSet<String>>>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
    seen_notify: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl HostServiceRouter for GuardedLeaseRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let Some(lease) = call.lease.as_ref() else {
            return Err(ServiceError::LeaseInvalid {
                reason: "call lease is required".to_string(),
            });
        };
        if !self.active.lock().unwrap().contains(lease.as_str()) {
            return Err(ServiceError::LeaseInvalid {
                reason: format!("lease `{}` already revoked", lease.as_str()),
            });
        }
        self.seen
            .lock()
            .unwrap()
            .push((call.method.clone(), call.scope.session_id.clone()));
        self.seen_notify.notify_waiters();
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, service: &str) -> bool {
        service == "custom"
    }

    fn service_names(&self) -> Vec<String> {
        vec!["custom".to_string()]
    }
}

#[tokio::test]
async fn notify_callbacks_retain_lease_guards_until_eviction_or_shutdown() {
    use loom_ext::abi::{LoadGenerationRequest, PROVIDER_REGISTER};
    use std::collections::BTreeMap;

    let active = Arc::new(Mutex::new(BTreeSet::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_notify = Arc::new(tokio::sync::Notify::new());
    let router = Arc::new(GuardedLeaseRouter {
        active: Arc::clone(&active),
        seen: Arc::clone(&seen),
        seen_notify: Arc::clone(&seen_notify),
    });

    let mut caps = BTreeSet::new();
    for cap in [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        EVENT_SUBSCRIBE,
        HOOK_REGISTER,
        MIDDLEWARE_REGISTER,
        CONTEXT_READ,
        TOOL_INTERCEPT,
        MODEL_REQUEST,
        PROVIDER_REGISTER,
        "custom:test",
    ] {
        caps.insert(cap.to_string());
    }
    let spec = ExtensionLoadSpec {
        id: "rpc-notify-guards".to_string(),
        origin: ExtensionOrigin::extension("rpc-notify-guards"),
        manifest: AbiManifest {
            id: "rpc-notify-guards".to_string(),
            name: "rpc-notify-guards".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": ["--v2", "--init-mode", "hardening"],
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 300,
                    "max_stderr_line_bytes": 4096
                }
            }),
            requires: caps.iter().cloned().collect(),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    };

    active.lock().unwrap().insert("lease-init".to_string());
    let generation = RpcRuntimeAdapter::new()
        .load_generation(
            LoadGenerationRequest::new(1, vec![spec], caps, router.clone()).with_leases(
                BTreeMap::from([(
                    "rpc-notify-guards".to_string(),
                    CallLease::new("lease-init"),
                )]),
            ),
        )
        .await
        .expect("load rpc notify guard fixture");
    assert!(
        generation.load_errors().is_empty(),
        "unexpected load errors: {:?}",
        generation.load_errors()
    );
    active.lock().unwrap().remove("lease-init");
    seen.lock().unwrap().clear();

    let lc_dropped = Arc::new(tokio::sync::Notify::new());
    let bus_dropped = Arc::new(tokio::sync::Notify::new());
    active
        .lock()
        .unwrap()
        .extend(["lease-lc".to_string(), "lease-bus".to_string()]);
    let lc_guard: Arc<dyn std::any::Any + Send + Sync> = Arc::new(RevocableGuard {
        token: "lease-lc".to_string(),
        active: Arc::clone(&active),
        dropped: Arc::clone(&lc_dropped),
    });
    let bus_guard: Arc<dyn std::any::Any + Send + Sync> = Arc::new(RevocableGuard {
        token: "lease-bus".to_string(),
        active: Arc::clone(&active),
        dropped: Arc::clone(&bus_dropped),
    });

    generation
        .dispatch_lifecycle(
            loom_ext::abi::LifecycleDispatchRequest::new(
                loom_ext::abi::LifecycleEvent::TurnStart { turn: 1 },
                AbiExecutionScope::root("sess-lc"),
            )
            .with_leases(BTreeMap::from([(
                "rpc-notify-guards".to_string(),
                CallLease::new("lease-lc"),
            )]))
            .with_lease_guards(vec![lc_guard]),
        )
        .await
        .expect("dispatch_lifecycle should succeed");

    generation
        .dispatch_bus(
            loom_ext::abi::BusDispatchRequest::new(loom_ext::abi::BusEnvelope {
                topic: "demo/ping".to_string(),
                payload: json!({ "n": 1 }),
                sender: "host".to_string(),
                generation: 1,
                scope: AbiExecutionScope::root("sess-bus"),
            })
            .with_leases(BTreeMap::from([(
                "rpc-notify-guards".to_string(),
                CallLease::new("lease-bus"),
            )]))
            .with_lease_guards(vec![bus_guard]),
        )
        .await
        .expect("dispatch_bus should succeed");

    // Both guards were dropped by this caller after dispatch_* returned; the
    // RPC transport must keep them alive so async service/invoke callbacks pass.
    tokio::time::timeout(Duration::from_secs(3), async {
        while seen.lock().unwrap().len() < 2 {
            seen_notify.notified().await;
        }
    })
    .await
    .expect("both lifecycle/notify and bus/deliver callbacks should invoke host service");
    let mut recorded = seen.lock().unwrap().clone();
    recorded.sort();
    assert_eq!(
        recorded,
        vec![
            ("bus_ping".to_string(), "sess-bus".to_string()),
            ("lifecycle_ping".to_string(), "sess-lc".to_string()),
        ]
    );

    generation
        .evict_extensions(
            &BTreeSet::from(["rpc-notify-guards".to_string()]),
            Duration::from_millis(300),
        )
        .await
        .expect("evict_extensions should succeed");
    assert!(
        active.lock().unwrap().is_empty(),
        "evicting extension must clear notify scopes and drop lease guards promptly"
    );
    generation
        .shutdown(Duration::from_millis(300))
        .await
        .unwrap();
}
