//! Lock-free command argument completer backed by a session's extension host.

#[cfg(feature = "extensions")]
use std::collections::HashMap;
#[cfg(feature = "extensions")]
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_app_server::CommandCompleter;
use loom_core::{CancellationToken, LoomError};
use loom_protocol::results::CommandCompleteResult;
#[cfg(feature = "extensions")]
use loom_protocol::results::CommandInfo;
#[cfg(feature = "extensions")]
use loom_protocol::triggers::{TriggerItem, TriggerKind};

/// Lowercase command-alias -> canonical command-name lookup map shared with
/// [`RuntimeCommandCompleter`] so `command/complete` resolves aliases without
/// locking the session backend.
#[cfg(feature = "extensions")]
pub(crate) type SharedCommandAliasMap = Arc<RwLock<HashMap<String, String>>>;

#[cfg(feature = "extensions")]
pub(crate) fn build_alias_map(commands: &[CommandInfo]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for info in commands {
        for alias in &info.aliases {
            let key = alias.trim().trim_start_matches('/').to_ascii_lowercase();
            if !key.is_empty() {
                map.entry(key).or_insert_with(|| info.name.clone());
            }
        }
    }
    map
}

#[cfg(feature = "extensions")]
pub(crate) fn refresh_alias_map(map: &SharedCommandAliasMap, commands: &[CommandInfo]) {
    let next = build_alias_map(commands);
    *map.write().unwrap_or_else(|e| e.into_inner()) = next;
}

/// Queries contributed extension commands for argument completions without
/// acquiring the session backend mutex.
pub(crate) struct RuntimeCommandCompleter {
    #[cfg(feature = "extensions")]
    composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    #[cfg(feature = "extensions")]
    scope_provider: Arc<dyn Fn() -> loom_ext::abi::AbiExecutionScope + Send + Sync>,
    #[cfg(feature = "extensions")]
    aliases: SharedCommandAliasMap,
}

impl RuntimeCommandCompleter {
    #[cfg(feature = "extensions")]
    pub(crate) fn new(
        composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
        scope_provider: Arc<dyn Fn() -> loom_ext::abi::AbiExecutionScope + Send + Sync>,
        aliases: SharedCommandAliasMap,
    ) -> Self {
        Self {
            composite_host,
            scope_provider,
            aliases,
        }
    }

    #[cfg(not(feature = "extensions"))]
    pub(crate) fn new() -> Self {
        Self {}
    }
}

#[async_trait]
impl CommandCompleter for RuntimeCommandCompleter {
    async fn complete(
        &self,
        command: &str,
        prefix: &str,
        limit: usize,
        cancel: CancellationToken,
    ) -> Result<CommandCompleteResult, LoomError> {
        #[cfg(feature = "extensions")]
        {
            let Some(host) = &self.composite_host else {
                return Ok(CommandCompleteResult::default());
            };
            let raw_target = command.trim().trim_start_matches('/');
            let canonical_target = self
                .aliases
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&raw_target.to_ascii_lowercase())
                .cloned();
            let target = canonical_target.as_deref().unwrap_or(raw_target);
            let scope = (self.scope_provider)();
            let scoped = host.scoped_contributions_guarded(scope.clone());
            let matched = scoped
                .contributions()
                .commands()
                .find(|cmd| cmd.spec().name.eq_ignore_ascii_case(target))
                .cloned();
            let Some(cmd) = matched else {
                return Ok(CommandCompleteResult::default());
            };
            if !cmd.supports_completion() && !cmd.spec().has_completions {
                return Ok(CommandCompleteResult::default());
            }
            let ctx = loom_ext::abi::CommandContext { scope, cancel };
            let raw = cmd.complete(prefix, ctx).await?;
            let (items, truncated) = loom_ext::abi::sanitize_command_completion_items(raw, limit);
            let trigger_items = items
                .into_iter()
                .map(|item| TriggerItem {
                    id: item.id,
                    label: item.label,
                    insert_text: item.insert_text,
                    description: item.description.unwrap_or_default(),
                    kind: TriggerKind::Custom,
                    group: Some(target.to_string()),
                    color: None,
                    disambiguator: item.disambiguator,
                })
                .collect();
            return Ok(CommandCompleteResult {
                items: trigger_items,
                truncated,
            });
        }
        #[cfg(not(feature = "extensions"))]
        {
            let _ = (command, prefix, limit, cancel);
            Ok(CommandCompleteResult::default())
        }
    }
}

#[cfg(all(test, feature = "extensions"))]
mod tests {
    use super::*;
    use loom_ext::abi::{
        ABI_API_VERSION, AbiCommand, AbiExecutionScope, AbiManifest, COMMAND_REGISTER,
        CommandCompletionItem, CommandContext, CommandOutcome, ExtensionContribution,
        ExtensionOrigin, HostServiceRouter, RichCommandSpec,
    };
    use loom_ext_host::{
        CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
    };
    use loom_protocol::results::{CommandKind, CommandOutputAction};

    struct AliasedCommand;

    #[async_trait]
    impl AbiCommand for AliasedCommand {
        fn spec(&self) -> RichCommandSpec {
            let mut spec = RichCommandSpec::new("deploy");
            spec.has_completions = true;
            spec
        }

        async fn execute(
            &self,
            _args: &str,
            _ctx: CommandContext,
        ) -> Result<CommandOutcome, LoomError> {
            Ok(CommandOutcome::default())
        }

        fn supports_completion(&self) -> bool {
            true
        }

        async fn complete(
            &self,
            prefix: &str,
            _ctx: CommandContext,
        ) -> Result<Vec<CommandCompletionItem>, LoomError> {
            Ok(vec![CommandCompletionItem {
                id: format!("env-{prefix}"),
                label: format!("env-{prefix}"),
                insert_text: format!("env-{prefix}"),
                description: None,
                disambiguator: None,
            }])
        }
    }

    struct AliasedExt;

    #[async_trait]
    impl NativeExtension for AliasedExt {
        fn id(&self) -> &str {
            "aliased"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("aliased")
        }

        fn manifest(&self) -> AbiManifest {
            AbiManifest {
                id: "aliased".to_string(),
                name: "aliased".to_string(),
                version: "0.1.0".to_string(),
                api_version: ABI_API_VERSION,
                runtime: Some("native".to_string()),
                requires: vec![COMMAND_REGISTER.to_string()],
                ..AbiManifest::default()
            }
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contrib = ExtensionContribution::new("aliased", self.origin());
            contrib.commands.push(Arc::new(AliasedCommand));
            Ok(contrib)
        }
    }

    #[tokio::test]
    async fn command_completer_resolves_command_aliases() {
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(AliasedExt)));
        let specs = adapter.extension_specs();
        let source = InMemoryExtensionSource::new(specs);
        let host = Arc::new(
            CompositeExtensionHost::builder()
                .with_adapter(adapter)
                .with_capability(COMMAND_REGISTER)
                .build(),
        );
        let scope = AbiExecutionScope::root("sess-alias");
        let _ = host
            .load(&source, scope.clone())
            .await
            .expect("load extension");

        let aliases = Arc::new(RwLock::new(build_alias_map(&[CommandInfo {
            name: "deploy".to_string(),
            description: "Deploy".to_string(),
            kind: CommandKind::Extension,
            source: Some("aliased".to_string()),
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: vec!["dp".to_string()],
            has_completions: true,
            keybinding_hint: None,
        }])));
        let completer =
            RuntimeCommandCompleter::new(Some(host), Arc::new(move || scope.clone()), aliases);
        let res = completer
            .complete("/DP", "pr", 10, CancellationToken::new())
            .await
            .expect("alias completion");
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].label, "env-pr");
    }
}
