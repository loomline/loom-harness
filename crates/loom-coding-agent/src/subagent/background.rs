use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use loom_core::{AgentInput, ErrorKind, LoomError};
use loom_session::{EntryKind, SubagentNotificationKind};
use loom_subagent::{
    BackgroundCallbacks, BackgroundHandle, ChildSessionMode, ChildSessionSpec, ChildTarget,
    ParentChildRecord, SendInputOutcome, SubAgentEvent, SubAgentEventSink, SubagentProgress,
    is_agent_input_empty, narrow_spec_context_budget, split_agent_input,
};

use super::notifications::{notification_sink, notifications_for_context};
use super::spawn::child_metadata;
use super::telemetry::telemetry_status_event_sink;
use super::{SubagentContext, SubagentHost};

/// Result of sending a message to a tracked or persisted child session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMessageOutcome {
    /// The running child accepted the message as steer input.
    Sent,
    /// The child was not running; a new run was started for its session.
    Resumed,
}

impl SubagentHost {
    /// Launch a background child run that returns once the child session has
    /// been spawned. Completion/failure is delivered through the host's
    /// notification handle and status records in the parent session.
    pub async fn delegate_background(
        &self,
        mut spec: ChildSessionSpec,
        prompt: &str,
        worktree: bool,
        progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError> {
        // Finished background entries accumulate between delegations; drop the
        // non-resumable ones before admitting new work. Persisted parent-child
        // records still allow a later send_message to cold-resume them.
        self.inner.runtime.prune_background_children();
        let definition = spec.definition.clone();
        let depth = spec.depth;
        let parent_session_id = spec.parent_session_id.clone();
        if let Some(manifest) = &spec.context_manifest {
            self.authorize_context_refs_for(&parent_session_id, &manifest.context_refs)?;
        }
        let parent_budget = self.parent_context_budget_for(&parent_session_id);
        let _ = narrow_spec_context_budget(&mut spec, parent_budget, prompt);
        let context = self.context_for(&parent_session_id)?;
        let status_sink = telemetry_status_event_sink(
            self.clone(),
            context.store.clone(),
            parent_session_id.clone(),
            None,
        );
        // The runtime emits Started only after admission succeeds; defer the
        // parent ownership record until then so a refused or rolled-back spawn
        // cannot leave a dangling record pointing at a deleted child.
        let host = self.clone();
        let record_context = context.clone();
        let record_spec = spec.clone();
        let recorded = Arc::new(Mutex::new(HashSet::<String>::new()));
        let rejected = Arc::new(Mutex::new(HashSet::<String>::new()));
        let record_error = Arc::new(Mutex::new(None::<LoomError>));
        let events: SubAgentEventSink = {
            let recorded = Arc::clone(&recorded);
            let rejected = Arc::clone(&rejected);
            let record_error = Arc::clone(&record_error);
            Arc::new(move |event: SubAgentEvent| {
                match &event {
                    SubAgentEvent::Started {
                        child_session_id, ..
                    } => {
                        if rejected
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .contains(child_session_id)
                        {
                            return;
                        }
                        let first = recorded
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .insert(child_session_id.clone());
                        if first
                            && let Err(error) = host.append_parent_record(
                                &record_context,
                                &record_spec,
                                child_session_id,
                            )
                        {
                            rejected
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .insert(child_session_id.clone());
                            *record_error
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = Some(error);
                            return;
                        }
                        host.track_background(child_session_id);
                    }
                    SubAgentEvent::Completed {
                        child_session_id, ..
                    }
                    | SubAgentEvent::Failed {
                        child_session_id, ..
                    } => {
                        host.untrack_background(child_session_id);
                        host.remove_child_task_waker_if_no_active_tasks(child_session_id);
                    }
                    _ => {}
                }
                if let Some(child_session_id) = event_child_session_id(&event)
                    && rejected
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .contains(&child_session_id)
                {
                    return;
                }
                status_sink(event);
            })
        };
        let notifications = notifications_for_context(&context);
        if self.inner.runtime.return_budget().blob_store.is_none()
            && let Ok(root) = self.context()
        {
            self.inner
                .runtime
                .set_blob_store(Some(workspace_blob_store(&root)));
        }
        let sink = notification_sink(notifications, parent_session_id);
        let launcher = self.background_launcher(worktree);
        let runner = self.background_runner(worktree);
        let handle = self
            .inner
            .runtime
            .delegate_background(
                launcher,
                runner,
                spec,
                prompt,
                ChildTarget::new(&definition, depth),
                BackgroundCallbacks::new(sink)
                    .with_progress(progress)
                    .with_events(Some(events)),
            )
            .await?;
        if let Some(error) = record_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = self.inner.runtime.stop_child(&handle.child_session_id);
            self.abort_spawned_child(&handle.child_session_id, worktree);
            self.untrack_background(&handle.child_session_id);
            return Err(error);
        }
        if self
            .inner
            .runtime
            .child_status(&handle.child_session_id)
            .is_some()
        {
            self.track_background(&handle.child_session_id);
        }
        Ok(handle)
    }

    /// Send input to a child session owned by the host's current session:
    /// steer it when running, resume it when finished, or cold-resume a
    /// persisted finished child that this session owns.
    pub fn send_message(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendMessageOutcome, LoomError> {
        let context = self.context()?;
        self.send_message_with_context(
            &context,
            &context.session_id.clone(),
            child_session_id,
            text,
            true,
        )
    }

    /// Queue input for a running child by default (`steer == false`), or steer
    /// it immediately (`steer == true`), cold-resuming persisted finished
    /// children owned by `caller_session_id`.
    pub(crate) fn send_message_with_steer(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        self.send_agent_input_with_steer(
            caller_session_id,
            child_session_id,
            AgentInput::text(text),
            steer,
        )
    }

    /// Queue or steer a full [`AgentInput`] (text and validated media blocks)
    /// into a child session owned by `caller_session_id`, cold-resuming
    /// persisted finished children.
    pub(crate) fn send_agent_input_with_steer(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        input: AgentInput,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        if is_agent_input_empty(&input) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        let root = self.context()?;
        // Direct child -> parent reply routes through report_to_parent so the
        // unified `send_message` tool replaces retired `respond_to_coordinator`.
        if let Ok(caller_session) = root.store.load(caller_session_id)
            && let Some(meta) = child_metadata(&caller_session)
            && meta.parent_session_id.as_deref() == Some(child_session_id)
        {
            let (text, _extra) = split_agent_input(&input);
            self.report_to_parent(caller_session_id, &text)?;
            return Ok(SendInputOutcome::Queued);
        }
        // Authorized peer messaging within the same session tree (enforces
        // capability dominance and blocks resuming error/interrupted peers).
        if self.runtime().child_status(child_session_id).is_some()
            && self
                .runtime()
                .authorize_message(caller_session_id, child_session_id)
                .is_ok()
            && find_parent_child_record(&root, caller_session_id, child_session_id).is_err()
        {
            let artifact_refs = super::extract_artifact_refs(&input);
            if !artifact_refs.is_empty() {
                self.authorize_context_refs_for(caller_session_id, &artifact_refs)?;
            }
            let runtime = self.runtime();
            return if steer {
                super::with_steer_caller(caller_session_id, || {
                    runtime.send_agent_input_with_outcome(child_session_id, input)
                })
            } else {
                runtime.queue_agent_input_with_outcome(child_session_id, input)
            };
        }
        // Validate ownership through the shared store before resolving caller
        // context so an unknown caller keeps the same "unknown child session"
        // error as a caller that does not own the target.
        find_parent_child_record(&root, caller_session_id, child_session_id)?;
        let context = if caller_session_id == root.session_id {
            root
        } else {
            self.context_for(caller_session_id)?
        };
        self.send_input_with_context(&context, caller_session_id, child_session_id, input, steer)
    }

    fn send_message_with_context(
        &self,
        context: &SubagentContext,
        caller_session_id: &str,
        child_session_id: &str,
        text: &str,
        steer: bool,
    ) -> Result<SendMessageOutcome, LoomError> {
        match self.send_input_with_context(
            context,
            caller_session_id,
            child_session_id,
            AgentInput::text(text),
            steer,
        )? {
            SendInputOutcome::Queued | SendInputOutcome::Steered => Ok(SendMessageOutcome::Sent),
            SendInputOutcome::Resumed => Ok(SendMessageOutcome::Resumed),
        }
    }

    fn send_input_with_context(
        &self,
        context: &SubagentContext,
        caller_session_id: &str,
        child_session_id: &str,
        input: AgentInput,
        steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        if is_agent_input_empty(&input) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        // Every tracked or persisted child must still be owned by the caller;
        // the live runtime registry alone is not an authorization boundary.
        let link = find_parent_child_record(context, caller_session_id, child_session_id)?;
        let artifact_refs = super::extract_artifact_refs(&input);
        if !artifact_refs.is_empty() {
            self.authorize_context_refs_for(caller_session_id, &artifact_refs)?;
        }
        let runtime = self.runtime();
        if runtime.child_status(child_session_id).is_none()
            || !runtime.has_resume_setup(child_session_id)
        {
            self.cold_resume(context, link, caller_session_id, child_session_id)?;
        }
        if steer {
            super::with_steer_caller(caller_session_id, || {
                runtime.send_agent_input_with_outcome(child_session_id, input)
            })
        } else {
            runtime.queue_agent_input_with_outcome(child_session_id, input)
        }
    }

    fn cold_resume(
        &self,
        context: &SubagentContext,
        link: ParentChildRecord,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<(), LoomError> {
        let child_session = context.store.load(child_session_id).map_err(|_| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        let metadata = child_metadata(&child_session);
        let definition = match metadata
            .as_ref()
            .and_then(|meta| meta.definition_spec.clone())
        {
            Some(definition) => definition,
            None => {
                let name = link.definition.clone().ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "child session `{child_session_id}` is missing subagent definition metadata"
                        ),
                    )
                })?;
                self.resolve_definition(&name)?
            }
        };
        let depth = metadata.as_ref().and_then(|meta| meta.depth).unwrap_or(1);
        let worktree = metadata
            .as_ref()
            .is_some_and(|meta| meta.worktree || meta.worktree_path.is_some());
        let name = link.name.clone().unwrap_or_else(|| definition.name.clone());
        let mut spec =
            ChildSessionSpec::new(link.parent_session_id.clone(), ChildSessionMode::Fresh)
                .with_name(name)
                .with_definition(definition)
                .with_depth(depth);
        if let Some(parent_entry_id) = link.parent_entry_id.clone() {
            spec = spec.with_parent_entry(parent_entry_id);
        }
        if let Some(manifest) = metadata.and_then(|meta| meta.context_manifest) {
            spec = spec.with_context_manifest(manifest);
        }
        let launcher = self.background_launcher(worktree);
        let runner = self.background_runner(worktree);
        let status_sink = telemetry_status_event_sink(
            self.clone(),
            context.store.clone(),
            caller_session_id.to_string(),
            None,
        );
        let host = self.clone();
        let events: SubAgentEventSink = Arc::new(move |event: SubAgentEvent| {
            match &event {
                SubAgentEvent::Started {
                    child_session_id, ..
                } => {
                    host.track_background(child_session_id);
                }
                SubAgentEvent::Completed {
                    child_session_id, ..
                }
                | SubAgentEvent::Failed {
                    child_session_id, ..
                } => {
                    host.untrack_background(child_session_id);
                    host.remove_child_task_waker_if_no_active_tasks(child_session_id);
                }
                SubAgentEvent::Message { .. } => {}
            }
            status_sink(event);
        });
        let notifications = notifications_for_context(context);
        let sink = notification_sink(notifications, caller_session_id.to_string());
        let runtime = self.runtime();
        if runtime.return_budget().blob_store.is_none()
            && let Ok(root) = self.context()
        {
            runtime.set_blob_store(Some(workspace_blob_store(&root)));
        }
        if runtime.child_status(child_session_id).is_some() {
            let max_turns = spec
                .definition
                .max_turns
                .unwrap_or(runtime.limits().max_turns);
            let timeout_ms = spec.definition.timeout_ms.filter(|&ms| ms > 0);
            let setup = loom_subagent::ChildResumeSetup::new(spec, launcher, runner, sink)
                .with_events(Some(events))
                .with_max_turns(max_turns)
                .with_timeout_ms(timeout_ms);
            let _ = runtime.register_child_resume_setup(child_session_id, setup);
            return Ok(());
        }
        match runtime.register_resumable_child(
            child_session_id,
            spec,
            launcher,
            runner,
            BackgroundCallbacks::new(sink).with_events(Some(events)),
        ) {
            Ok(()) => {}
            Err(error) => {
                if runtime.child_status(child_session_id).is_none() {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Re-register a pruned or cold child so a completing background task can
    /// deliver its wake input, refusing children persisted as `killed`.
    pub(crate) fn cold_resume_child_for_wake(
        &self,
        child_session_id: &str,
    ) -> Result<(), LoomError> {
        let root = self.context()?;
        let child_session = root.store.load(child_session_id).map_err(|_| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        let metadata = child_metadata(&child_session).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("child session `{child_session_id}` is missing subagent metadata"),
            )
        })?;
        let parent_id = metadata
            .parent_session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is missing parent_session_id"),
                )
            })?;
        let parent_context = self.context_for(parent_id)?;
        let parent = parent_context.store.load(parent_id)?;
        if child_persisted_status(&parent, child_session_id).as_deref() == Some("killed") {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("child session `{child_session_id}` was killed"),
            ));
        }
        let link = parent_child_record(&parent, parent_id, child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        self.cold_resume(&parent_context, link, parent_id, child_session_id)
    }

    /// Stop a running background child owned by `caller_session_id`. Stopped
    /// children emit no completion notification.
    pub(crate) fn stop_subagent_from(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<(), LoomError> {
        let context = self.context()?;
        find_parent_child_record(&context, caller_session_id, child_session_id)?;
        self.runtime().stop_child(child_session_id)?;
        self.cancel_child_tasks(child_session_id);
        self.untrack_background(child_session_id);
        let _ = self.record_child_finished(child_session_id, None);
        self.notify_child_lifecycle(caller_session_id, child_session_id);
        Ok(())
    }

    /// Stop a running child and its running descendant subtree owned by
    /// `caller_session_id` using [`loom_subagent::StopMode::Kill`].
    pub(crate) fn stop_subtree_from(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
    ) -> Result<Vec<String>, LoomError> {
        self.stop_subtree_with_mode_from(
            caller_session_id,
            child_session_id,
            loom_subagent::StopMode::Kill,
        )
    }

    /// Stop a child and its descendant subtree owned by `caller_session_id`
    /// with an explicit [`loom_subagent::StopMode`].
    pub(crate) fn stop_subtree_with_mode_from(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        mode: loom_subagent::StopMode,
    ) -> Result<Vec<String>, LoomError> {
        let context = self.context()?;
        find_parent_child_record(&context, caller_session_id, child_session_id)?;
        let stopped = self
            .runtime()
            .stop_subtree_with_mode(child_session_id, mode)?;
        for id in &stopped {
            self.cancel_child_tasks(id);
            self.untrack_background(id);
            let _ = self.record_child_finished(id, None);
            self.notify_child_lifecycle(caller_session_id, id);
        }
        Ok(stopped)
    }

    /// Stop a running background child owned by the host's current session.
    pub fn stop_subagent(&self, child_session_id: &str) -> Result<(), LoomError> {
        let context = self.context()?;
        let caller_session_id = context.session_id.clone();
        self.stop_subagent_from(&caller_session_id, child_session_id)
    }

    /// Deliver a child-to-parent message notification and wake the immediate
    /// parent session derived from the child's persisted metadata.
    pub fn report_to_parent(&self, child_session_id: &str, text: &str) -> Result<(), LoomError> {
        let context = self.context()?;
        let metadata = context
            .store
            .load(child_session_id)
            .ok()
            .and_then(|session| child_metadata(&session));
        let parent_session_id = metadata
            .as_ref()
            .and_then(|meta| meta.parent_session_id.clone())
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| context.session_id.clone());
        let definition = metadata
            .as_ref()
            .and_then(|meta| meta.definition_spec.as_ref())
            .map(|definition| definition.name.clone());
        let def_return_budget = metadata
            .as_ref()
            .and_then(|meta| meta.definition_spec.as_ref())
            .and_then(|definition| definition.return_budget);
        let manifest_return_budget = metadata
            .as_ref()
            .and_then(|meta| meta.context_manifest.as_ref())
            .and_then(|manifest| manifest.return_budget);
        let parent_context = self
            .context_for(&parent_session_id)
            .unwrap_or_else(|_| context.clone());
        let notifications = notifications_for_context(&parent_context);
        let mut budget = self
            .inner
            .runtime
            .return_budget_for_parent(&parent_session_id)
            .narrowed_by(def_return_budget)
            .narrowed_by(manifest_return_budget);
        if budget.blob_store.is_none() {
            let parent_blob_store = self
                .blob_store_for_parent(&parent_session_id)
                .unwrap_or_else(|| workspace_blob_store(&parent_context));
            budget = budget.with_blob_store(parent_blob_store);
        }
        let frame_overhead = loom_session::subagent_notification_message(
            SubagentNotificationKind::Message,
            child_session_id,
            definition.as_deref(),
            "",
        )
        .chars()
        .count();
        let inner_budget = if budget.max_chars > frame_overhead {
            let max_chars = budget.max_chars - frame_overhead;
            budget.with_max_chars(max_chars)
        } else {
            budget
        };
        let bounded = futures::executor::block_on(loom_subagent::prepare_child_to_parent_message(
            inner_budget,
            loom_subagent::ChildMessageDeliveryOptions {
                child_session_id,
                parent_session_id: &parent_session_id,
                definition_name: definition.as_deref(),
                definition_return_budget: def_return_budget,
                manifest_return_budget,
                source: "subagent_notification",
            },
            text,
            |blob_id| self.grant_blob_to_parent_session(&parent_session_id, blob_id),
        ));
        notifications.deliver(
            &parent_session_id,
            SubagentNotificationKind::Message,
            child_session_id,
            definition.as_deref(),
            &bounded.text,
        )
    }
}

fn workspace_blob_store(context: &SubagentContext) -> Arc<dyn loom_artifacts::BlobStore> {
    match &context.services {
        Some(services) => services.blob_store_for_workspace(&context.workspace),
        None => Arc::new(crate::artifacts::FileBlobStore::for_layout(
            &crate::config::workspace_layout(&context.workspace),
        )),
    }
}

fn event_child_session_id(event: &SubAgentEvent) -> Option<String> {
    match event {
        SubAgentEvent::Started {
            child_session_id, ..
        }
        | SubAgentEvent::Completed {
            child_session_id, ..
        }
        | SubAgentEvent::Failed {
            child_session_id, ..
        } => Some(child_session_id.clone()),
        SubAgentEvent::Message { .. } => None,
    }
}

fn find_parent_child_record(
    context: &SubagentContext,
    caller_session_id: &str,
    child_session_id: &str,
) -> Result<ParentChildRecord, LoomError> {
    let parent = context.store.load(caller_session_id)?;
    parent_child_record(&parent, caller_session_id, child_session_id).ok_or_else(|| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown child session `{child_session_id}`"),
        )
    })
}

fn child_persisted_status(
    parent: &loom_session::Session,
    child_session_id: &str,
) -> Option<String> {
    parent.entries.iter().rev().find_map(|entry| {
        let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
        else {
            return None;
        };
        if namespace != "subagent"
            || data.get("record").and_then(|v| v.as_str()) != Some("status")
            || data.get("child_session_id").and_then(|v| v.as_str()) != Some(child_session_id)
        {
            return None;
        }
        data.get("status")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
    })
}

fn parent_child_record(
    parent: &loom_session::Session,
    caller_session_id: &str,
    child_session_id: &str,
) -> Option<ParentChildRecord> {
    parent.entries.iter().rev().find_map(|entry| {
        let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
        else {
            return None;
        };
        if namespace != "subagent"
            || data.get("record").is_some()
            || data
                .get("child_session_id")
                .and_then(|value| value.as_str())
                .is_none()
            || data
                .get("parent_session_id")
                .and_then(|value| value.as_str())
                .is_none()
        {
            return None;
        }
        let record: ParentChildRecord = serde_json::from_value(data.clone()).ok()?;
        (record.parent_session_id == caller_session_id
            && record.child_session_id == child_session_id)
            .then_some(record)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_session::{Session, SessionEntry};
    use serde_json::json;

    fn custom(id: &str, data: serde_json::Value) -> SessionEntry {
        SessionEntry::new(
            id,
            None,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        )
    }

    #[test]
    fn parent_child_lookup_requires_link_record_fields() {
        let caller = "parent";
        let child = "child";
        let session = Session::from_entries(
            caller,
            vec![
                // Child metadata shares the namespace and parent field but is
                // not an ownership link.
                custom(
                    "child-metadata",
                    json!({
                        "record": "child_metadata",
                        "parent_session_id": caller,
                        "depth": 1,
                        "worktree": false,
                    }),
                ),
                // Status records carry child_session_id but no parent id.
                custom(
                    "status",
                    json!({
                        "record": "status",
                        "child_session_id": child,
                        "status": "running",
                    }),
                ),
                // A tagged record that happens to include both ids is not a
                // ParentChildRecord either.
                custom(
                    "tagged",
                    json!({
                        "record": "status",
                        "parent_session_id": caller,
                        "child_session_id": child,
                    }),
                ),
            ],
            None,
        );
        assert!(parent_child_record(&session, caller, child).is_none());

        let linked = Session::from_entries(
            caller,
            vec![custom(
                "link",
                json!({
                    "parent_session_id": caller,
                    "child_session_id": child,
                    "mode": "fresh",
                }),
            )],
            None,
        );
        let record = parent_child_record(&linked, caller, child).expect("valid link");
        assert_eq!(record.parent_session_id, caller);
        assert_eq!(record.child_session_id, child);
    }
}
