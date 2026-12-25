//! Runtime adapter composition partitioning specs across two adapters sharing
//! the same `runtime_kind` (for example a host's built-in native extensions
//! alongside caller-supplied native extensions).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, AbiExecutionView, AdapterGeneration, AdapterPreview, BusEnvelope, CallLease,
    ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec, HostServiceRouter,
    LifecycleEvent, RuntimeAdapter, RuntimeSupportMatrix,
};

/// Routes extension specs whose `id` is in `primary_ids` to `primary` and all
/// remaining specs to `secondary`, keeping both active under one runtime kind.
pub struct PartitionedRuntimeAdapter {
    runtime_kind: String,
    primary_ids: BTreeSet<String>,
    primary: Arc<dyn RuntimeAdapter>,
    secondary: Arc<dyn RuntimeAdapter>,
}

impl PartitionedRuntimeAdapter {
    pub fn new(
        primary_ids: BTreeSet<String>,
        primary: Arc<dyn RuntimeAdapter>,
        secondary: Arc<dyn RuntimeAdapter>,
    ) -> Self {
        let runtime_kind = primary.runtime_kind().to_string();
        Self {
            runtime_kind,
            primary_ids,
            primary,
            secondary,
        }
    }

    fn partition(
        &self,
        specs: &[ExtensionLoadSpec],
    ) -> (Vec<ExtensionLoadSpec>, Vec<ExtensionLoadSpec>) {
        let mut primary = Vec::new();
        let mut secondary = Vec::new();
        for spec in specs {
            if self.primary_ids.contains(&spec.id) {
                primary.push(spec.clone());
            } else {
                secondary.push(spec.clone());
            }
        }
        (primary, secondary)
    }
}

struct PartitionedGeneration {
    generation: u64,
    primary: Box<dyn AdapterGeneration>,
    secondary: Box<dyn AdapterGeneration>,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
}

impl PartitionedGeneration {
    fn new(
        generation: u64,
        primary: Box<dyn AdapterGeneration>,
        secondary: Box<dyn AdapterGeneration>,
    ) -> Self {
        let mut contributions = primary.contributions().clone();
        contributions.merge(secondary.contributions().clone());
        let mut load_errors = primary.load_errors().to_vec();
        load_errors.extend_from_slice(secondary.load_errors());
        Self {
            generation,
            primary,
            secondary,
            contributions,
            load_errors,
        }
    }
}

#[async_trait]
impl AdapterGeneration for PartitionedGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
    }

    fn set_active_scope(&self, scope: AbiExecutionScope) {
        self.primary.set_active_scope(scope.clone());
        self.secondary.set_active_scope(scope);
    }

    fn set_active_view(&self, view: AbiExecutionView) {
        self.primary.set_active_view(view.clone());
        self.secondary.set_active_view(view);
    }

    fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let mut merged = self.primary.scoped_contributions(scope.clone());
        merged.merge(self.secondary.scoped_contributions(scope));
        merged
    }

    fn with_call_lease(
        &self,
        scope: AbiExecutionScope,
        lease: CallLease,
    ) -> ExtensionContributionSet {
        let mut merged = self.primary.with_call_lease(scope.clone(), lease.clone());
        merged.merge(self.secondary.with_call_lease(scope, lease));
        merged
    }

    fn with_call_leases(
        &self,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> ExtensionContributionSet {
        let mut merged = self.primary.with_call_leases(scope.clone(), leases);
        merged.merge(self.secondary.with_call_leases(scope, leases));
        merged
    }

    fn set_generation_leases(&self, leases: &BTreeMap<String, CallLease>) {
        self.primary.set_generation_leases(leases);
        self.secondary.set_generation_leases(leases);
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        let mut errors = self.primary.take_runtime_errors();
        errors.extend(self.secondary.take_runtime_errors());
        errors
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let r1 = self
            .primary
            .dispatch_lifecycle(event.clone(), scope.clone())
            .await;
        let r2 = self.secondary.dispatch_lifecycle(event, scope).await;
        r1.and(r2)
    }

    async fn dispatch_lifecycle_with_leases(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        let r1 = self
            .primary
            .dispatch_lifecycle_with_leases(event.clone(), scope.clone(), leases)
            .await;
        let r2 = self
            .secondary
            .dispatch_lifecycle_with_leases(event, scope, leases)
            .await;
        r1.and(r2)
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        let r1 = self.primary.dispatch_bus(envelope.clone()).await;
        let r2 = self.secondary.dispatch_bus(envelope).await;
        r1.and(r2)
    }

    async fn dispatch_bus_with_leases(
        &self,
        envelope: BusEnvelope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        let r1 = self
            .primary
            .dispatch_bus_with_leases(envelope.clone(), leases)
            .await;
        let r2 = self
            .secondary
            .dispatch_bus_with_leases(envelope, leases)
            .await;
        r1.and(r2)
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        let r1 = self.primary.shutdown(grace).await;
        let r2 = self.secondary.shutdown(grace).await;
        r1.and(r2)
    }
}

#[async_trait]
impl RuntimeAdapter for PartitionedRuntimeAdapter {
    fn runtime_kind(&self) -> &str {
        &self.runtime_kind
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        let a = self.primary.support_matrix();
        let b = self.secondary.support_matrix();
        RuntimeSupportMatrix {
            supported_hooks: a
                .supported_hooks
                .intersection(&b.supported_hooks)
                .copied()
                .collect(),
            supported_middlewares: a
                .supported_middlewares
                .intersection(&b.supported_middlewares)
                .copied()
                .collect(),
            supports_providers: a.supports_providers && b.supports_providers,
            supports_resources: a.supports_resources && b.supports_resources,
            supports_subagents: a.supports_subagents && b.supports_subagents,
            supports_session_mutations: a.supports_session_mutations
                && b.supports_session_mutations,
            supports_rpc_methods: a.supports_rpc_methods && b.supports_rpc_methods,
            supports_compaction_handler: a.supports_compaction_handler
                && b.supports_compaction_handler,
            supports_mcp_servers: a.supports_mcp_servers && b.supports_mcp_servers,
            supports_custom_points: a.supports_custom_points && b.supports_custom_points,
            unsupported_capabilities: a
                .unsupported_capabilities
                .union(&b.unsupported_capabilities)
                .cloned()
                .collect(),
        }
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let (primary_specs, secondary_specs) = self.partition(specs);
        let mut preview = self
            .primary
            .preview(&primary_specs, host_capabilities)
            .await?;
        let other = self
            .secondary
            .preview(&secondary_specs, host_capabilities)
            .await?;
        preview.contributions.merge(other.contributions);
        preview.load_errors.extend(other.load_errors);
        Ok(preview)
    }

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let (primary_specs, secondary_specs) = self.partition(specs);
        let p_gen = self
            .primary
            .load_generation(
                generation,
                &primary_specs,
                host_capabilities,
                router.clone(),
            )
            .await?;
        let s_gen = self
            .secondary
            .load_generation(generation, &secondary_specs, host_capabilities, router)
            .await?;
        Ok(Box::new(PartitionedGeneration::new(
            generation, p_gen, s_gen,
        )))
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let (primary_specs, secondary_specs) = self.partition(specs);
        let p_gen = self
            .primary
            .load_generation_with_leases(
                generation,
                &primary_specs,
                host_capabilities,
                router.clone(),
                scope,
                leases,
            )
            .await?;
        let s_gen = self
            .secondary
            .load_generation_with_leases(
                generation,
                &secondary_specs,
                host_capabilities,
                router,
                scope,
                leases,
            )
            .await?;
        Ok(Box::new(PartitionedGeneration::new(
            generation, p_gen, s_gen,
        )))
    }
}
