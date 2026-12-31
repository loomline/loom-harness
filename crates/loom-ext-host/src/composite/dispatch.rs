//! Scoped contribution construction, call-lease minting, event/RPC dispatch,
//! spec partitioning, and runtime info building for [`CompositeExtensionHost`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use loom_core::CancellationToken;
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, BusDispatchRequest, BusEnvelope, CallLease,
    CallLeaseClaims, ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec,
    ExtensionOrigin, ExtensionRuntimeInfo, LifecycleDispatchRequest, LifecycleEvent,
    RuntimeSupportMatrix, ScopedContributionsRequest, ServiceCall, ServiceError,
};
use serde_json::Value;
use tracing::warn;

use super::{ActiveGeneration, CompositeExtensionHost, ScopedContributions};
use crate::router::ScopedServiceRouter;

pub(crate) struct PartitionedSpecs {
    pub(crate) partitions: BTreeMap<String, Vec<ExtensionLoadSpec>>,
    pub(crate) errors: Vec<ExtensionLoadError>,
    pub(crate) candidate_grants: HashMap<String, BTreeSet<String>>,
}

pub(crate) fn build_scoped_contributions(
    current: &ActiveGeneration,
    scope: AbiExecutionScope,
    leases: &BTreeMap<String, CallLease>,
) -> ExtensionContributionSet {
    let mut combined = ExtensionContributionSet::new();
    for adapter in &current.adapters {
        combined.merge(adapter.scoped_contributions(
            ScopedContributionsRequest::new(scope.clone()).with_leases(leases.clone()),
        ));
    }
    crate::reload::filter_accepted_contributions(
        &mut combined,
        &current.effective_grants,
        &current.rejected_extension_ids,
    );
    for entry in &mut combined.entries {
        crate::hook_guard::wrap_contribution_hooks(entry);
    }
    combined
}

pub(crate) fn mint_guarded_leases_with_router<'a>(
    router: &Arc<ScopedServiceRouter>,
    generation: u64,
    extension_ids: impl IntoIterator<Item = &'a String>,
    scope: &AbiExecutionScope,
    operation: &str,
) -> (
    Vec<crate::lease::CallLeaseGuard>,
    BTreeMap<String, CallLease>,
) {
    let mut guards = Vec::new();
    let mut leases = BTreeMap::new();
    for ext_id in extension_ids {
        let claims = CallLeaseClaims {
            extension_id: ext_id.clone(),
            generation,
            session_id: scope.session_id.clone(),
            invocation_id: format!("{operation}:{generation}:{ext_id}"),
            operation_id: Some(operation.to_string()),
            scope: scope.clone(),
        };
        let guard = router
            .leases()
            .mint_guarded(claims, None, CancellationToken::new());
        leases.insert(ext_id.clone(), guard.lease().clone());
        guards.push(guard);
    }
    (guards, leases)
}

pub(crate) async fn dispatch_bus_to_generation(
    current: &ActiveGeneration,
    router: &Arc<ScopedServiceRouter>,
    envelope: BusEnvelope,
) {
    let (_guards, leases) = mint_guarded_leases_with_router(
        router,
        current.generation,
        current.effective_grants.keys(),
        &envelope.scope,
        "bus",
    );
    for adapter in &current.adapters {
        if let Err(err) = adapter
            .dispatch_bus(BusDispatchRequest::new(envelope.clone()).with_leases(leases.clone()))
            .await
        {
            warn!(
                generation = current.generation,
                topic = %envelope.topic,
                error = %err.message,
                "adapter bus dispatch failed"
            );
        }
    }
}

impl CompositeExtensionHost {
    pub fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let leases = if current.generation > 0 {
            self.mint_generation_leases(
                current.generation,
                current.effective_grants.keys(),
                &scope,
                "scoped_contributions",
            )
        } else {
            BTreeMap::new()
        };
        build_scoped_contributions(&current, scope, &leases)
    }

    /// Like [`Self::scoped_contributions`], but binds short-lived call leases
    /// revoked automatically when the returned [`ScopedContributions`] drops.
    pub fn scoped_contributions_guarded(&self, scope: AbiExecutionScope) -> ScopedContributions {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let (guards, leases) = if current.generation > 0 {
            mint_guarded_leases_with_router(
                &self.router,
                current.generation,
                current.effective_grants.keys(),
                &scope,
                "scoped_contributions",
            )
        } else {
            (Vec::new(), BTreeMap::new())
        };
        let contributions = build_scoped_contributions(&current, scope, &leases);
        ScopedContributions {
            contributions,
            _guards: guards,
        }
    }

    pub(crate) fn mint_generation_leases<'a>(
        &self,
        generation: u64,
        extension_ids: impl IntoIterator<Item = &'a String>,
        scope: &AbiExecutionScope,
        operation: &str,
    ) -> BTreeMap<String, CallLease> {
        let mut leases = BTreeMap::new();
        for ext_id in extension_ids {
            let claims = CallLeaseClaims {
                extension_id: ext_id.clone(),
                generation,
                session_id: scope.session_id.clone(),
                invocation_id: format!("{operation}:{generation}:{ext_id}"),
                operation_id: Some(operation.to_string()),
                scope: scope.clone(),
            };
            let lease = self
                .router
                .leases()
                .mint(claims, None, CancellationToken::new());
            leases.insert(ext_id.clone(), lease);
        }
        leases
    }

    pub(crate) fn mint_guarded_leases<'a>(
        &self,
        generation: u64,
        extension_ids: impl IntoIterator<Item = &'a String>,
        scope: &AbiExecutionScope,
        operation: &str,
    ) -> (
        Vec<crate::lease::CallLeaseGuard>,
        BTreeMap<String, CallLease>,
    ) {
        mint_guarded_leases_with_router(&self.router, generation, extension_ids, scope, operation)
    }

    /// Dispatches a namespaced extension RPC method (`ext/<id>/<method>`) atomically:
    /// reads `(generation, contribution, effective_grants)` under a single read lock,
    /// enforces `required_capability`, and mints a short-lived [`CallLease`] bound to
    /// `(extension_id, generation, scope)` for nested host service callbacks.
    pub async fn invoke_extension_rpc(
        &self,
        method: &str,
        params: Value,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, ServiceError> {
        let (generation, rpc, invocation_id) = {
            let current = self.active.read().expect("composite active lock poisoned");
            let rpc = current
                .contributions
                .rpc_methods()
                .find(|entry| entry.qualified_name() == method)
                .ok_or_else(|| {
                    ServiceError::NotFound(format!("unknown extension rpc method `{method}`"))
                })?;
            if let Some(required) = &rpc.required_capability {
                let allowed = current
                    .effective_grants
                    .get(&rpc.extension_id)
                    .is_some_and(|grants| grants.contains(required));
                if !allowed {
                    return Err(ServiceError::CapabilityDenied {
                        capability: required.clone(),
                    });
                }
            }
            let seq = current.rpc_seq.fetch_add(1, Ordering::Relaxed);
            (current.generation, rpc.clone(), format!("rpc:{seq}"))
        };
        if let Some(required) = &rpc.required_capability {
            self.router.check_scope_policy(&scope, required)?;
        }
        let claims = CallLeaseClaims {
            extension_id: rpc.extension_id.clone(),
            generation,
            session_id: scope.session_id.clone(),
            invocation_id,
            operation_id: Some(method.to_string()),
            scope: scope.clone(),
        };
        let lease_guard = self
            .router
            .leases()
            .mint_guarded(claims, None, cancel.clone());
        let call = ServiceCall {
            extension_id: rpc.extension_id.clone(),
            generation,
            scope,
            cancel,
            service: rpc.handler.service_name().to_string(),
            method: rpc.method.clone(),
            params,
            lease: Some(lease_guard.lease().clone()),
        };
        rpc.handler.invoke(call).await
    }

    pub async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), loom_core::LoomError> {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        // `ExtensionInputResult` is enqueued asynchronously onto scripting VM
        // mailboxes and may execute after `dispatch_lifecycle` returns, so use
        // the generation-scoped lease (still revoked on reload/shutdown).
        let (_guards, leases) = if matches!(event, LifecycleEvent::ExtensionInputResult { .. }) {
            (Vec::new(), current.extension_leases.clone())
        } else {
            self.mint_guarded_leases(
                current.generation,
                current.effective_grants.keys(),
                &scope,
                "lifecycle",
            )
        };
        for adapter in &current.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleDispatchRequest::new(event.clone(), scope.clone())
                        .with_leases(leases.clone()),
                )
                .await
            {
                warn!(
                    generation = current.generation,
                    error = %err.message,
                    "adapter lifecycle dispatch failed"
                );
            }
        }
        Ok(())
    }

    pub async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), loom_core::LoomError> {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        dispatch_bus_to_generation(&current, &self.router, envelope).await;
        Ok(())
    }

    pub(crate) fn partition_and_validate(
        &self,
        discovered: Vec<ExtensionLoadSpec>,
        host_caps: &BTreeSet<String>,
    ) -> PartitionedSpecs {
        let mut partitions: BTreeMap<String, Vec<ExtensionLoadSpec>> = BTreeMap::new();
        let mut errors = Vec::new();
        let mut candidate_grants = HashMap::new();

        for spec in discovered {
            let Some(runtime_kind) = spec
                .manifest
                .runtime
                .as_deref()
                .or(self.default_runtime.as_deref())
                .map(ToOwned::to_owned)
            else {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    "unknown",
                    "extension manifest omits `runtime` and host defines no default runtime",
                ));
                continue;
            };
            if !self.adapters.contains_key(&runtime_kind) {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.clone(),
                    format!("no adapter registered for runtime `{runtime_kind}`"),
                ));
                continue;
            }
            if let Err(err) = spec.manifest.validate() {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind,
                    err.message,
                ));
                continue;
            }
            if let Err(err) = spec.manifest.check_api_version(ABI_API_VERSION) {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind,
                    err.message,
                ));
                continue;
            }
            let support_matrix = self.adapters[&runtime_kind].support_matrix();
            match self.compute_grants(&spec, &runtime_kind, host_caps, &support_matrix) {
                Ok(grants) => {
                    candidate_grants.insert(spec.id.clone(), grants);
                    partitions.entry(runtime_kind).or_default().push(spec);
                }
                Err(error) => errors.push(error),
            }
        }

        PartitionedSpecs {
            partitions,
            errors,
            candidate_grants,
        }
    }

    fn compute_grants(
        &self,
        spec: &ExtensionLoadSpec,
        runtime_kind: &str,
        host_caps: &BTreeSet<String>,
        support_matrix: &RuntimeSupportMatrix,
    ) -> Result<BTreeSet<String>, ExtensionLoadError> {
        let mut grants = BTreeSet::new();
        for cap in &spec.manifest.requires {
            if let Err(reason) = support_matrix.check_capability(cap) {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.to_string(),
                    reason,
                ));
            }
            if !host_caps.contains(cap) {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.to_string(),
                    format!("missing requirement: {cap}"),
                ));
            }
            if let Some(consented) = &spec.consented_capabilities
                && !consented.contains(cap)
            {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.to_string(),
                    format!("required capability `{cap}` is not consented"),
                ));
            }
            grants.insert(cap.clone());
        }
        for cap in &spec.manifest.optional_requires {
            let runtime_allows = support_matrix.check_capability(cap).is_ok();
            let host_allows = host_caps.contains(cap);
            let consent_allows = spec
                .consented_capabilities
                .as_ref()
                .is_none_or(|consented| consented.contains(cap));
            if runtime_allows && host_allows && consent_allows {
                grants.insert(cap.clone());
            }
        }
        Ok(grants)
    }
}

fn spec_source(spec: &ExtensionLoadSpec) -> Option<String> {
    let root = spec.root_dir.as_ref()?;
    let path = match spec.manifest.entry.as_deref() {
        Some(entry) if !entry.trim().is_empty() => root.join(entry),
        _ => root.clone(),
    };
    Some(path.display().to_string())
}

pub(crate) fn build_extension_infos(
    spec_by_id: &HashMap<String, ExtensionLoadSpec>,
    contributions: &ExtensionContributionSet,
    committed_grants: &HashMap<String, BTreeSet<String>>,
    errors: &[ExtensionLoadError],
) -> Vec<ExtensionRuntimeInfo> {
    let mut infos: Vec<ExtensionRuntimeInfo> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for entry in &contributions.entries {
        let spec = spec_by_id.get(&entry.extension_id);
        let capabilities = committed_grants
            .get(&entry.extension_id)
            .map(|caps| caps.iter().cloned().collect())
            .unwrap_or_default();
        let info = ExtensionRuntimeInfo {
            id: entry.extension_id.clone(),
            name: spec
                .map(|s| s.manifest.name.clone())
                .unwrap_or_else(|| entry.extension_id.clone()),
            version: spec.map(|s| s.manifest.version.clone()).unwrap_or_default(),
            origin: entry.origin.clone(),
            source: spec.and_then(spec_source),
            api_version: spec.map(|s| s.manifest.api_version.to_string()),
            capabilities,
            errors: Vec::new(),
        };
        index_by_id.insert(entry.extension_id.clone(), infos.len());
        infos.push(info);
    }

    for err in errors {
        if let Some(&idx) = index_by_id.get(&err.extension_id) {
            infos[idx].errors.push(err.clone());
        } else {
            let spec = spec_by_id.get(&err.extension_id);
            let info = ExtensionRuntimeInfo {
                id: err.extension_id.clone(),
                name: spec
                    .map(|s| s.manifest.name.clone())
                    .unwrap_or_else(|| err.extension_id.clone()),
                version: spec.map(|s| s.manifest.version.clone()).unwrap_or_default(),
                origin: spec
                    .map(|s| s.origin.clone())
                    .unwrap_or_else(|| ExtensionOrigin::extension(&err.extension_id)),
                source: spec.and_then(spec_source),
                api_version: spec.map(|s| s.manifest.api_version.to_string()),
                capabilities: Vec::new(),
                errors: vec![err.clone()],
            };
            index_by_id.insert(err.extension_id.clone(), infos.len());
            infos.push(info);
        }
    }

    infos
}
