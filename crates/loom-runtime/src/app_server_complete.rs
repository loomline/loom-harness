//! Lock-free command argument completer backed by a session's extension host.

use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::CommandCompleter;
use loom_core::{CancellationToken, LoomError};
use loom_protocol::results::CommandCompleteResult;
#[cfg(feature = "extensions")]
use loom_protocol::triggers::{TriggerItem, TriggerKind};

/// Queries contributed extension commands for argument completions without
/// acquiring the session backend mutex.
pub(crate) struct RuntimeCommandCompleter {
    #[cfg(feature = "extensions")]
    composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    #[cfg(feature = "extensions")]
    scope_provider: Arc<dyn Fn() -> loom_ext::abi::AbiExecutionScope + Send + Sync>,
}

impl RuntimeCommandCompleter {
    #[cfg(feature = "extensions")]
    pub(crate) fn new(
        composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
        scope_provider: Arc<dyn Fn() -> loom_ext::abi::AbiExecutionScope + Send + Sync>,
    ) -> Self {
        Self {
            composite_host,
            scope_provider,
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
            let target = command.trim().trim_start_matches('/');
            let contributions = host.contributions();
            let matched = contributions
                .commands()
                .find(|cmd| cmd.spec().name.eq_ignore_ascii_case(target))
                .cloned();
            let Some(cmd) = matched else {
                return Ok(CommandCompleteResult::default());
            };
            if !cmd.supports_completion() && !cmd.spec().has_completions {
                return Ok(CommandCompleteResult::default());
            }
            let ctx = loom_ext::abi::CommandContext {
                scope: (self.scope_provider)(),
                cancel,
            };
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
