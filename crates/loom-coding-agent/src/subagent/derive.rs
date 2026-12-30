//! Child context derivation from the immediate parent's effective state.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_artifacts::{BlobStore, ContextHandleRef, normalize_blob_id};
use loom_core::{
    ArtifactRef, ContentBlock, ErrorKind, HookRegistry, LoomError, MediaSource, Role, Tool,
    ToolExposure, ToolOrigin, ToolScope, Toolkit,
};
use loom_ext::abi::AbiExecutionScope;
use loom_resources::{BoundedSkillLoadCache, SkillLoadCache};
use loom_runtime::tools::ToolSearchTool;
use loom_runtime::{ContextReadTool, ContextSearchTool};
use loom_session::{EntryKind, Session, SessionStore};
use loom_subagent::{
    ChildContextManifest, ChildDerivationOptions, DEFINE_SUBAGENT_TOOL_NAME, DELEGATE_TOOL_NAME,
    DefineSubagentTool, LIST_SUBAGENTS_TOOL_NAME, ListSubagentsTool, McpToolMetadataResolver,
    ParentContext, SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, ScopedBlobStore,
    ScopedHandlePolicy, SendMessageTool, StopSubagentTool, SubagentDefinition,
    SubagentPermissionSnapshot, derive_child_context as host_derive_child,
};

use crate::artifacts::FileBlobStore;
use crate::config;
use crate::session_build::BUILTIN_ORIGINS_TRACKED;

pub(crate) use super::derive_runtime::{
    child_lifecycle_target, child_request_wiring, child_runtime_middlewares,
    forward_child_lifecycle, resolve_child_model_and_thinking, resolve_mcp_tool_metadata,
    validate_child_mcp_servers, workspace_tool, wrap_child_tool,
};
use super::skills::{
    DefinitionProvenance, build_child_skill_tool, definition_excludes_skill, derive_child_skills,
};
use super::spawn::child_metadata;
use super::{SubagentContext, SubagentHost};

/// Coding-agent-specific interactive or workflow tools excluded from subagents.
const CODING_SUBAGENT_EXCLUDED_TOOLS: [&str; 4] = [
    "ask_user",
    "enter_plan_mode",
    "exit_plan_mode",
    "write_plan",
];

const HOST_DELEGATION_TOOL_NAMES: [&str; 5] = [
    DELEGATE_TOOL_NAME,
    SEND_MESSAGE_TOOL_NAME,
    STOP_SUBAGENT_TOOL_NAME,
    LIST_SUBAGENTS_TOOL_NAME,
    DEFINE_SUBAGENT_TOOL_NAME,
];

/// Trusted custom-entry tag persisted whenever a child creates a blob via
/// [`ScopedBlobStore::put`]. Never writable by model-controlled tool output.
pub(crate) const BLOB_GRANT_RECORD: &str = "blob_grant";

fn collect_user_media_artifacts(blocks: &[ContentBlock], policy: &ScopedHandlePolicy) {
    for block in blocks {
        if let ContentBlock::Media {
            source: MediaSource::Artifact(reference),
            ..
        } = block
        {
            policy.allow_handle(ContextHandleRef::Blob(reference.id.clone()));
        }
    }
}

/// Seed a child's [`ScopedHandlePolicy`] from trusted persisted metadata in
/// `session`: its own entry ids, its original `ChildMetadata.context_manifest`
/// (when not already supplied), trusted `blob_grant` records persisted by
/// [`ScopedBlobStore::put`], and structured host-attached `Role::User` media
/// artifacts. Raw text and `Role::Tool` outputs are NEVER scanned.
fn seed_policy_from_child_session(
    session: &Session,
    policy: &ScopedHandlePolicy,
) -> HashSet<String> {
    if let Some(meta_manifest) = child_metadata(session).and_then(|meta| meta.context_manifest) {
        policy.allow_handles(meta_manifest.context_refs);
    }
    let mut recorded_blobs = HashSet::new();
    for entry in &session.entries {
        policy.allow_handle(ContextHandleRef::SessionEntry(entry.id.clone()));
        match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent"
                && data.get("record").and_then(serde_json::Value::as_str)
                    == Some(BLOB_GRANT_RECORD) =>
            {
                if let Some(raw_id) = data.get("blob_id").and_then(serde_json::Value::as_str)
                    && let Ok(normalized) = normalize_blob_id(raw_id)
                {
                    recorded_blobs.insert(normalized.clone());
                    policy.allow_handle(ContextHandleRef::Blob(normalized));
                }
            }
            EntryKind::Message { message } if message.role == Role::User => {
                collect_user_media_artifacts(&message.content, policy);
            }
            _ => {}
        }
    }
    recorded_blobs
}

/// Reconstruct a persisted child session's effective [`ScopedHandlePolicy`]
/// fail-closed for cold caller authorization checks.
pub(crate) fn reconstruct_child_handle_policy(
    store: &dyn SessionStore,
    child_session_id: &str,
) -> Result<ScopedHandlePolicy, LoomError> {
    let session = store.load(child_session_id).map_err(|_| {
        LoomError::new(
            ErrorKind::Permission,
            format!("cannot verify handle authorization for unknown session `{child_session_id}`"),
        )
    })?;
    let meta = child_metadata(&session).ok_or_else(|| {
        LoomError::new(
            ErrorKind::Permission,
            format!(
                "session `{child_session_id}` has no subagent metadata for handle authorization"
            ),
        )
    })?;
    let policy = ScopedHandlePolicy::from_manifest(meta.context_manifest.as_ref());
    seed_policy_from_child_session(&session, &policy);
    Ok(policy)
}

/// Build the fail-closed handle policy and scoped blob store for one child run.
///
/// The policy starts exclusively from `manifest.context_refs`. Blobs created
/// via [`ScopedBlobStore::put`] are persisted as trusted `blob_grant` custom
/// entries in the child's session log so resuming (`seed_existing_session`)
/// restores exact child-created and manifest-granted handles without ever
/// scanning raw tool output text.
pub(crate) fn prepare_child_handle_scope(
    parent: &SubagentContext,
    child_session_id: &str,
    child_workspace: &Path,
    manifest: Option<&ChildContextManifest>,
    seed_existing_session: bool,
) -> (ScopedHandlePolicy, Arc<dyn BlobStore>) {
    let policy = ScopedHandlePolicy::from_manifest(manifest);
    let initial_recorded_blobs =
        if seed_existing_session && let Ok(session) = parent.store.load(child_session_id) {
            seed_policy_from_child_session(&session, &policy)
        } else {
            HashSet::new()
        };
    let raw_blob_store: Arc<dyn BlobStore> = match &parent.services {
        Some(services) => services.blob_store_for_workspace(child_workspace),
        None => Arc::new(FileBlobStore::for_layout(&config::workspace_layout(
            child_workspace,
        ))),
    };
    let store_for_grants = Arc::clone(&parent.store);
    let session_id_for_grants = child_session_id.to_string();
    let policy_for_grants = policy.clone();
    let recorded_blobs = Arc::new(Mutex::new(initial_recorded_blobs));
    let scoped: Arc<dyn BlobStore> = Arc::new(
        ScopedBlobStore::new(raw_blob_store, policy.clone()).with_on_put(Arc::new(
            move |artifact: &ArtifactRef| {
                let normalized = normalize_blob_id(&artifact.id)
                    .unwrap_or_else(|_| artifact.id.trim().to_ascii_lowercase());
                if recorded_blobs
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains(&normalized)
                {
                    return;
                }
                match store_for_grants.append(
                    &session_id_for_grants,
                    EntryKind::Custom {
                        namespace: Some("subagent".to_string()),
                        data: serde_json::json!({
                            "record": BLOB_GRANT_RECORD,
                            "blob_id": normalized,
                        }),
                    },
                ) {
                    Ok(entry) => {
                        recorded_blobs
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .insert(normalized);
                        policy_for_grants.allow_handle(ContextHandleRef::SessionEntry(entry.id));
                    }
                    Err(error) => {
                        tracing::warn!(
                            child_session_id = %session_id_for_grants,
                            blob_id = %normalized,
                            error = %error,
                            "failed to persist child blob_grant entry; will retry on subsequent put"
                        );
                    }
                }
            },
        )),
    );
    (policy, scoped)
}

/// Derive a child's effective context from the immediate parent's context.
/// Filtering, permission narrowing, workspace selection, and model resolution
/// all start from the parent's already-narrowed values rather than the root.
#[cfg(test)]
pub(crate) fn derive_child_context(
    host: &SubagentHost,
    parent: &SubagentContext,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    worktree_path: Option<&Path>,
) -> Result<SubagentContext, LoomError> {
    derive_child_context_with_provenance(
        host,
        parent,
        child_session_id,
        definition,
        depth,
        worktree_path,
        &DefinitionProvenance::default(),
    )
}

pub(crate) struct DerivedChildRun {
    pub(crate) context: SubagentContext,
    pub(crate) preloaded_skills: Vec<loom_resources::Skill>,
    pub(crate) skill_load_cache: Arc<dyn SkillLoadCache>,
}

pub(crate) fn derive_child_context_with_provenance(
    host: &SubagentHost,
    parent: &SubagentContext,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    worktree_path: Option<&Path>,
    provenance: &DefinitionProvenance,
) -> Result<SubagentContext, LoomError> {
    let child_workspace = worktree_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| parent.workspace.clone());
    let (handle_policy, scoped_blob_store) =
        prepare_child_handle_scope(parent, child_session_id, &child_workspace, None, false);
    let derived = derive_child_context_for_run(
        host,
        parent,
        child_session_id,
        definition,
        depth,
        worktree_path,
        provenance,
        &handle_policy,
        &scoped_blob_store,
        None,
    )?;
    Ok(derived.context)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn derive_child_context_for_run(
    host: &SubagentHost,
    parent: &SubagentContext,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    worktree_path: Option<&Path>,
    provenance: &DefinitionProvenance,
    handle_policy: &ScopedHandlePolicy,
    scoped_blob_store: &Arc<dyn BlobStore>,
    child_tools_config: Option<&loom_tools::BaseToolsConfig>,
) -> Result<DerivedChildRun, LoomError> {
    let loaded = host.resolve_loaded_definition(&definition.name);
    validate_child_mcp_servers(loaded.as_ref(), definition, parent)?;
    // Treat `(origin_path, source)` as an atomic pair: only fall back to the
    // live registry entry when neither field was pinned in child metadata so an
    // inline pinned definition (`origin_path: None`) can never inherit an
    // unrelated same-named file's `origin_path`.
    let effective_provenance = if provenance.source.is_none() && provenance.origin_path.is_none() {
        loaded
            .as_ref()
            .map(|item| DefinitionProvenance {
                origin_path: item.origin_path.clone(),
                source: Some(item.source.clone()),
            })
            .unwrap_or_default()
    } else {
        provenance.clone()
    };
    let child_skills =
        derive_child_skills(parent, definition, worktree_path, &effective_provenance)?;
    let child_has_model_invocable = child_skills
        .resources_snapshot
        .current()
        .has_model_invocable_skills;
    let parent_has_model_invocable = parent
        .resources_snapshot
        .current()
        .has_model_invocable_skills;

    let max_depth = host.runtime().limits().max_depth;
    let child_workspace = worktree_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| parent.workspace.clone());
    let image_config = crate::tools::image_config_from_media(&parent.config.media);
    let mut parent_tools = parent.toolkit.active_tools_with_origins();
    let mut seen_parent_tools: HashSet<String> = parent_tools
        .iter()
        .map(|(tool, _)| tool.name().to_string())
        .collect();
    for (tool, origin) in parent.toolkit.nested_tools_with_origins() {
        if tool.exposure() == ToolExposure::Deferred
            && seen_parent_tools.insert(tool.name().to_string())
        {
            parent_tools.push((tool, origin));
        }
    }
    let legacy_empty_parent = parent_tools.is_empty();
    // Legacy hand-built test contexts do not populate origin tracking; treat
    // an absent set as all-built-in so existing host tests keep working. The
    // sentinel distinguishes a tracked session where every stock name was
    // overridden (no built-ins) from that legacy case.
    let origins_tracked = !parent.builtin_tool_names.is_empty();
    let no_builtins = parent.builtin_tool_names.contains(BUILTIN_ORIGINS_TRACKED);
    let is_parent_builtin =
        |name: &str| !origins_tracked || (!no_builtins && parent.builtin_tool_names.contains(name));
    let tool_host: Arc<dyn loom_subagent::SubagentToolHost> = Arc::new(host.clone());
    let delegate_tool: Arc<dyn Tool> = wrap_child_tool(
        super::tool_host::coding_delegate_tool_at_depth(
            host.clone(),
            depth,
            Some(child_session_id.to_string()),
            Some(handle_policy.clone()),
        ),
        &parent.config,
    );
    let send_message_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            SendMessageTool::new(Arc::clone(&tool_host))
                .with_caller_session(child_session_id.to_string()),
        ),
        &parent.config,
    );
    let stop_subagent_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            StopSubagentTool::new(Arc::clone(&tool_host))
                .with_caller_session(child_session_id.to_string()),
        ),
        &parent.config,
    );
    let list_subagents_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            ListSubagentsTool::new(Arc::clone(&tool_host))
                .with_caller_session(child_session_id.to_string()),
        ),
        &parent.config,
    );
    let define_subagent_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            DefineSubagentTool::new(tool_host).with_caller_session(child_session_id.to_string()),
        ),
        &parent.config,
    );

    let permission_snapshot = parent
        .permission_snapshot
        .narrowed_by_mode(definition.permission_mode.as_ref());

    let catalog = match &parent.services {
        Some(services) => services.build_model_catalog(&parent.config),
        None => crate::config::build_catalog(&parent.config),
    };
    let super::derive_runtime::ResolvedChildModel {
        provider,
        provider_name,
        model,
        params,
        model_info,
    } = resolve_child_model_and_thinking(parent, definition, &catalog)?;

    let parent_scope = AbiExecutionScope::root(&parent.session_id)
        .with_workspace(parent.workspace.clone())
        .with_model(parent.model.clone());
    let child_scope = AbiExecutionScope::child(&parent_scope, child_session_id)
        .with_agent_id(child_session_id)
        .with_workspace(child_workspace.clone())
        .with_model(model.clone())
        .with_trigger("subagent")
        .with_host_metadata(
            "permission_mode",
            serde_json::Value::String(permission_snapshot.effective_mode().as_str().to_string()),
        )
        .with_host_metadata(
            "plan_mode",
            serde_json::Value::Bool(parent.permission_snapshot.is_plan_mode()),
        );
    let root_session_id = host
        .snapshot()
        .map(|root| root.session_id)
        .unwrap_or_else(|| parent.session_id.clone());
    let child_scope = child_scope.with_host_metadata(
        "root_session_id",
        serde_json::Value::String(root_session_id),
    );
    let child_scoped = parent
        .extension_set
        .as_ref()
        .map(|extension_host| extension_host.scoped_contributions(child_scope.clone()));
    let child_hook_scoped = parent
        .extension_set
        .as_ref()
        .map(|extension_host| extension_host.scoped_contributions(child_scope.clone()));
    let parent_extension_tool_names: HashSet<String> = parent
        .extension_set
        .as_ref()
        .map(|extension_host| {
            extension_host
                .contributions()
                .tools()
                .map(|tool| tool.tool.name().to_string())
                .collect()
        })
        .unwrap_or_default();
    let child_extension_tools: HashMap<String, (Arc<dyn Tool>, ToolOrigin)> = child_scoped
        .as_ref()
        .map(|set| {
            set.tools()
                .map(|tool| {
                    (
                        tool.tool.name().to_string(),
                        (Arc::clone(&tool.tool), tool.to_tool_origin()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut assembled_pairs: Vec<(Arc<dyn Tool>, ToolOrigin)> =
        Vec::with_capacity(parent_tools.len() + 6);
    if legacy_empty_parent {
        assembled_pairs.push((delegate_tool.clone(), ToolOrigin::Builtin));
        assembled_pairs.push((send_message_tool.clone(), ToolOrigin::Builtin));
        assembled_pairs.push((stop_subagent_tool.clone(), ToolOrigin::Builtin));
        assembled_pairs.push((list_subagents_tool.clone(), ToolOrigin::Builtin));
        assembled_pairs.push((define_subagent_tool.clone(), ToolOrigin::Builtin));
    }
    let parent_has_any_skill_tool = parent_tools.iter().any(|(tool, _)| tool.name() == "skill");
    let mut placed_coordination = HashSet::new();
    for (tool, origin) in &parent_tools {
        let name = tool.name();
        if definition.exclude_default_components
            && name == "tool_search"
            && !definition
                .tools
                .as_ref()
                .is_some_and(|list| list.iter().any(|t| t == "tool_search"))
        {
            continue;
        }
        if parent.extension_set.is_some() && parent_extension_tool_names.contains(name) {
            if tool.scope() == ToolScope::Main {
                continue;
            }
            if let Some((scoped_tool, scoped_origin)) = child_extension_tools.get(name) {
                assembled_pairs.push((scoped_tool.clone(), scoped_origin.clone()));
            }
            continue;
        }
        if HOST_DELEGATION_TOOL_NAMES.contains(&name) {
            if !placed_coordination.insert(name.to_string()) {
                continue;
            }
            if !is_parent_builtin(name) {
                assembled_pairs.push((tool.clone(), origin.clone()));
            } else if name == DELEGATE_TOOL_NAME {
                assembled_pairs.push((delegate_tool.clone(), ToolOrigin::Builtin));
            } else if name == SEND_MESSAGE_TOOL_NAME {
                assembled_pairs.push((send_message_tool.clone(), ToolOrigin::Builtin));
            } else if name == STOP_SUBAGENT_TOOL_NAME {
                assembled_pairs.push((stop_subagent_tool.clone(), ToolOrigin::Builtin));
            } else if name == LIST_SUBAGENTS_TOOL_NAME {
                assembled_pairs.push((list_subagents_tool.clone(), ToolOrigin::Builtin));
            } else {
                assembled_pairs.push((define_subagent_tool.clone(), ToolOrigin::Builtin));
            }
            continue;
        }
        if name == "context_read" && is_parent_builtin(name) {
            let reader: Arc<dyn Tool> = wrap_child_tool(
                Arc::new(
                    ContextReadTool::new(
                        parent.store.clone(),
                        Arc::new(Mutex::new(child_session_id.to_string())),
                        Some(scoped_blob_store.clone()),
                    )
                    .with_access_policy(handle_policy.as_access_policy()),
                ),
                &parent.config,
            );
            assembled_pairs.push((reader, origin.clone()));
            continue;
        }
        if name == "context_search" && is_parent_builtin(name) {
            let searcher: Arc<dyn Tool> = wrap_child_tool(
                Arc::new(ContextSearchTool::new(
                    parent.store.clone(),
                    Arc::new(Mutex::new(child_session_id.to_string())),
                )),
                &parent.config,
            );
            assembled_pairs.push((searcher, origin.clone()));
            continue;
        }
        if name == "skill"
            && *origin == ToolOrigin::Builtin
            && is_parent_builtin(name)
            && (!parent.skills_config.enabled || !child_has_model_invocable)
        {
            continue;
        }
        let effective_tools_config =
            child_tools_config.or_else(|| parent.services.as_ref().and_then(|s| s.tools_config()));
        if (worktree_path.is_some() || child_tools_config.is_some())
            && is_parent_builtin(name)
            && let Some(rebound) = match effective_tools_config {
                Some(tools_cfg) => crate::host::contributors::workspace_tool_from_config(
                    name,
                    &child_workspace,
                    tools_cfg,
                )
                .map(|tool| wrap_child_tool(tool, &parent.config)),
                None => workspace_tool(name, &child_workspace, image_config, &parent.config),
            }
        {
            assembled_pairs.push((rebound, origin.clone()));
        } else {
            assembled_pairs.push((tool.clone(), origin.clone()));
        }
    }
    // Seed a built-in `skill` tool when the child's effective snapshot has
    // model-invocable skills (e.g. from path-loaded `dependencies.skills` or
    // worktree skills) and the parent lacked `skill` solely because the parent
    // had zero model-invocable skills — never overriding explicit exclusions.
    let seeded_builtin_skill = !parent_has_any_skill_tool
        && !parent_has_model_invocable
        && child_has_model_invocable
        && parent.skills_config.enabled
        && parent.skills_config.auto_register_tool
        && !parent.config.disabled_builtins().is_tool("skill")
        && !parent.skill_tool_excluded;
    let child_skill_cache: Arc<dyn SkillLoadCache> = Arc::new(BoundedSkillLoadCache::new());
    if seeded_builtin_skill {
        assembled_pairs.push((
            build_child_skill_tool(
                child_skills.resources_snapshot.clone(),
                &parent.skills_config,
                &parent.config,
                Arc::clone(&child_skill_cache),
            ),
            ToolOrigin::Builtin,
        ));
    }
    // Preserve deferred exposure discipline: unselected deferred tools stay
    // inactive in the child toolkit until discovered via `tool_search` or
    // explicitly selected in `definition.tools` inside `host_derive_child`.
    let parent_toolkit = Toolkit::new_with_origins(assembled_pairs, Vec::new());
    let mcp_resolver: &McpToolMetadataResolver<'_> = &resolve_mcp_tool_metadata;
    // Rebind the built-in `skill` tool via the generic `tool_rewriter` seam so
    // every child run (and every resume) gets a fresh `SkillLoadCache` bound to
    // the child's own `ResourceSnapshotHandle` and shared with the child's
    // compaction handler, while preserving extension overrides of `"skill"`.
    let child_snapshot_for_skill = child_skills.resources_snapshot.clone();
    let cache_for_skill = Arc::clone(&child_skill_cache);
    let skill_rewriter = |name: &str, origin: &ToolOrigin, tool: Arc<dyn Tool>| -> Arc<dyn Tool> {
        if name == "skill"
            && *origin == ToolOrigin::Builtin
            && (seeded_builtin_skill || is_parent_builtin("skill"))
        {
            build_child_skill_tool(
                child_snapshot_for_skill.clone(),
                &parent.skills_config,
                &parent.config,
                Arc::clone(&cache_for_skill),
            )
        } else {
            tool
        }
    };
    let derivation_options = ChildDerivationOptions::default()
        .with_depth(depth)
        .with_max_depth(max_depth)
        .with_framework_excluded(&CODING_SUBAGENT_EXCLUDED_TOOLS)
        .with_delegation_tool_names(&HOST_DELEGATION_TOOL_NAMES)
        .with_mcp_metadata(mcp_resolver)
        .with_tool_rewriter(&skill_rewriter);
    // The generic snapshot mirrors coding-agent's mode and live plan flag for
    // structural derivation only; the returned policy is discarded because
    // CodingPermissionSnapshot owns the live plan state and plan-file overlay.
    let parent_permission = SubagentPermissionSnapshot::new(
        parent.permission_snapshot.effective_mode(),
        Vec::new(),
        parent.permission_snapshot.is_plan_mode(),
    )
    .with_plan_ask_predicate(
        |request| request.tool_name == "exit_plan_mode",
        "approve plan before leaving plan mode",
    )
    .with_workspace_root(parent.workspace.clone())
    .with_protected_paths(parent.permission_snapshot.protected_paths().iter().cloned());
    let parent_context = ParentContext {
        session_id: parent.session_id.clone(),
        permission_snapshot: parent_permission,
        toolkit: parent_toolkit,
        hooks: if definition.exclude_default_components {
            HookRegistry::new()
        } else {
            parent.hooks.clone()
        },
        middlewares: parent.middlewares.clone(),
    };
    let derived = host_derive_child(
        &parent_context,
        child_session_id,
        definition,
        &derivation_options,
        send_message_tool,
    )?;
    let child_toolkit = if derived.toolkit.origin_of("tool_search") == Some(ToolOrigin::Builtin) {
        let search_tool: Arc<dyn Tool> = wrap_child_tool(
            Arc::new(ToolSearchTool::new(derived.toolkit.clone())),
            &parent.config,
        );
        derived.toolkit.with_replaced_tool(search_tool)
    } else {
        derived.toolkit
    };
    let builtin_tool_names: HashSet<String> = child_toolkit
        .all_tools_with_origins()
        .into_iter()
        .map(|(tool, _)| tool.name().to_string())
        .filter(|name| {
            name == SEND_MESSAGE_TOOL_NAME
                || (seeded_builtin_skill && name == "skill")
                || is_parent_builtin(name)
        })
        .collect();

    let inject_context_files = definition
        .inject_context_files
        .unwrap_or(!definition.exclude_default_components);
    let context_hook = parent.context_hook.as_ref().map(|template| {
        Arc::new(
            template
                .for_workspace(&child_workspace)
                .with_inject_context_files(inject_context_files)
                .with_exclude_default_components(definition.exclude_default_components),
        )
    });
    let (extension_hooks, middlewares) = match &child_hook_scoped {
        Some(scoped) => {
            let mut extension_hooks = HookRegistry::new();
            for hook in scoped.hooks() {
                extension_hooks
                    .add_with_registration(Arc::clone(&hook.hook), hook.registration.clone());
            }
            let middlewares = scoped
                .middlewares()
                .map(|m| Arc::clone(&m.middleware))
                .collect();
            (extension_hooks, middlewares)
        }
        None => (parent.extension_hooks.clone(), derived.middlewares),
    };
    let resolved_rules = loaded
        .map(|item| item.resolved_rules.clone())
        .unwrap_or_default();

    Ok(DerivedChildRun {
        context: SubagentContext {
            workspace: child_workspace,
            store: parent.store.clone(),
            services: parent.services.clone(),
            provider,
            provider_name,
            model,
            params,
            model_info: Some(model_info),
            config: parent.config.clone(),
            session_id: child_session_id.to_string(),
            permission_snapshot,
            resources_snapshot: child_skills.resources_snapshot,
            skills_config: parent.skills_config.clone(),
            skill_allowlist: child_skills.skill_allowlist,
            skill_tool_excluded: parent.skill_tool_excluded
                || definition_excludes_skill(definition),
            toolkit: child_toolkit,
            builtin_tool_names,
            // `hooks` carries only stateless shared hooks; the workspace-bound
            // context hook lives in `context_hook` and is rebuilt for each
            // descendant so ancestor workspaces are never re-applied.
            hooks: derived.hooks,
            // Only stateless extension middlewares are inherited; child run
            // middlewares are rebuilt from this context's own bindings.
            middlewares,
            context_hook,
            provider_resolver: parent.provider_resolver.clone(),
            notifications: parent.notifications.clone(),
            budget: parent.budget.clone(),
            extension_definitions: parent.extension_definitions.clone(),
            extension_hooks,
            extension_set: parent.extension_set.clone(),
            mcp_servers_snapshot: parent.mcp_servers_snapshot.clone(),
            user_mcp_servers: parent.user_mcp_servers.clone(),
            parent_prompt_sections: parent.parent_prompt_sections.clone(),
            resolved_rules,
        },
        preloaded_skills: child_skills.preloaded_skills,
        skill_load_cache: child_skill_cache,
    })
}

#[cfg(test)]
#[path = "derive_tests.rs"]
mod tests;
