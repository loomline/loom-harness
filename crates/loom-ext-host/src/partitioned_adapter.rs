//! Runtime adapter composition partitioning specs across two adapters sharing
//! the same `runtime_kind` (for example a host's built-in native extensions
//! alongside caller-supplied native extensions).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    AdapterGeneration, AdapterPreview, BusDispatchRequest, CallLease, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, LifecycleDispatchRequest, LoadGenerationRequest,
    RuntimeAdapter, RuntimeSupportMatrix, ScopedContributionsRequest,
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

    fn scoped_contributions(
        &self,
        request: ScopedContributionsRequest,
    ) -> ExtensionContributionSet {
        let mut merged = self.primary.scoped_contributions(request.clone());
        merged.merge(self.secondary.scoped_contributions(request));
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

    async fn dispatch_lifecycle(&self, request: LifecycleDispatchRequest) -> Result<(), LoomError> {
        let r1 = self.primary.dispatch_lifecycle(request.clone()).await;
        let r2 = self.secondary.dispatch_lifecycle(request).await;
        r1.and(r2)
    }

    async fn dispatch_bus(&self, request: BusDispatchRequest) -> Result<(), LoomError> {
        let r1 = self.primary.dispatch_bus(request.clone()).await;
        let r2 = self.secondary.dispatch_bus(request).await;
        r1.and(r2)
    }

    async fn evict_extensions(
        &self,
        extension_ids: &BTreeSet<String>,
        grace: Duration,
    ) -> Result<(), LoomError> {
        let r1 = self.primary.evict_extensions(extension_ids, grace).await;
        let r2 = self.secondary.evict_extensions(extension_ids, grace).await;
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
        request: LoadGenerationRequest,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let (primary_specs, secondary_specs) = self.partition(&request.specs);
        let generation = request.generation;
        let primary_req = LoadGenerationRequest {
            generation,
            specs: primary_specs,
            host_capabilities: request.host_capabilities.clone(),
            router: request.router.clone(),
            scope: request.scope.clone(),
            leases: request.leases.clone(),
        };
        let secondary_req = LoadGenerationRequest {
            generation,
            specs: secondary_specs,
            host_capabilities: request.host_capabilities,
            router: request.router,
            scope: request.scope,
            leases: request.leases,
        };
        let p_gen = self.primary.load_generation(primary_req).await?;
        let s_gen = match self.secondary.load_generation(secondary_req).await {
            Ok(s_gen) => s_gen,
            Err(err) => {
                if let Err(shutdown_err) = p_gen
                    .shutdown(crate::composite::DEFAULT_SHUTDOWN_GRACE)
                    .await
                {
                    tracing::warn!(
                        generation,
                        error = %shutdown_err.message,
                        "primary adapter generation shutdown failed after secondary load error"
                    );
                }
                return Err(err);
            }
        };
        Ok(Box::new(PartitionedGeneration::new(
            generation, p_gen, s_gen,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_ext::abi::{
        AbiExecutionScope, AbiManifest, DenyAllPreviewRouter, ExtensionOrigin, HostServiceRouter,
    };
    use std::sync::Mutex;

    struct RecordingGeneration {
        generation: u64,
        contributions: ExtensionContributionSet,
        shutdown_graces: Arc<Mutex<Vec<Duration>>>,
    }

    #[async_trait]
    impl AdapterGeneration for RecordingGeneration {
        fn generation(&self) -> u64 {
            self.generation
        }

        fn contributions(&self) -> &ExtensionContributionSet {
            &self.contributions
        }

        fn load_errors(&self) -> &[ExtensionLoadError] {
            &[]
        }

        fn scoped_contributions(
            &self,
            _request: ScopedContributionsRequest,
        ) -> ExtensionContributionSet {
            self.contributions.clone()
        }

        async fn dispatch_lifecycle(
            &self,
            _request: LifecycleDispatchRequest,
        ) -> Result<(), LoomError> {
            Ok(())
        }

        async fn dispatch_bus(&self, _request: BusDispatchRequest) -> Result<(), LoomError> {
            Ok(())
        }

        async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
            self.shutdown_graces.lock().unwrap().push(grace);
            Ok(())
        }
    }

    struct RecordingPrimaryAdapter {
        shutdown_graces: Arc<Mutex<Vec<Duration>>>,
    }

    #[async_trait]
    impl RuntimeAdapter for RecordingPrimaryAdapter {
        fn runtime_kind(&self) -> &str {
            "native"
        }

        fn support_matrix(&self) -> RuntimeSupportMatrix {
            RuntimeSupportMatrix::full()
        }

        async fn preview(
            &self,
            _specs: &[ExtensionLoadSpec],
            _host_capabilities: &BTreeSet<String>,
        ) -> Result<AdapterPreview, LoomError> {
            Ok(AdapterPreview::default())
        }

        async fn load_generation(
            &self,
            request: LoadGenerationRequest,
        ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
            Ok(Box::new(RecordingGeneration {
                generation: request.generation,
                contributions: ExtensionContributionSet::new(),
                shutdown_graces: Arc::clone(&self.shutdown_graces),
            }))
        }
    }

    struct FailingSecondaryAdapter;

    #[async_trait]
    impl RuntimeAdapter for FailingSecondaryAdapter {
        fn runtime_kind(&self) -> &str {
            "native"
        }

        fn support_matrix(&self) -> RuntimeSupportMatrix {
            RuntimeSupportMatrix::full()
        }

        async fn preview(
            &self,
            _specs: &[ExtensionLoadSpec],
            _host_capabilities: &BTreeSet<String>,
        ) -> Result<AdapterPreview, LoomError> {
            Ok(AdapterPreview::default())
        }

        async fn load_generation(
            &self,
            _request: LoadGenerationRequest,
        ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
            Err(LoomError::config("secondary load failed"))
        }
    }

    #[tokio::test]
    async fn load_generation_shuts_down_primary_when_secondary_fails() {
        let shutdown_graces = Arc::new(Mutex::new(Vec::new()));
        let adapter = PartitionedRuntimeAdapter::new(
            BTreeSet::from(["primary-ext".to_string()]),
            Arc::new(RecordingPrimaryAdapter {
                shutdown_graces: Arc::clone(&shutdown_graces),
            }),
            Arc::new(FailingSecondaryAdapter),
        );
        let router: Arc<dyn HostServiceRouter> = Arc::new(DenyAllPreviewRouter);
        let specs = vec![
            ExtensionLoadSpec {
                id: "primary-ext".to_string(),
                origin: ExtensionOrigin::Builtin,
                manifest: AbiManifest::minimal("primary-ext", "0.1.0"),
                root_dir: None,
                config: serde_json::json!({}),
                consented_capabilities: None,
            },
            ExtensionLoadSpec {
                id: "secondary-ext".to_string(),
                origin: ExtensionOrigin::extension("secondary-ext"),
                manifest: AbiManifest::minimal("secondary-ext", "0.1.0"),
                root_dir: None,
                config: serde_json::json!({}),
                consented_capabilities: None,
            },
        ];

        let err = adapter
            .load_generation(
                LoadGenerationRequest::new(7, specs, BTreeSet::new(), router)
                    .with_scope(AbiExecutionScope::root("sess-rollback")),
            )
            .await
            .err()
            .expect("secondary load failure must propagate");
        assert!(err.message.contains("secondary load failed"));
        assert_eq!(
            *shutdown_graces.lock().unwrap(),
            vec![crate::composite::DEFAULT_SHUTDOWN_GRACE]
        );
    }
}
