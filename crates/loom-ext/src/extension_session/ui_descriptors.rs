//! Per-session UI descriptor state for extensions, plus the host-side
//! [`UiDescriptorSink`] implementation that validates generation liveness,
//! ownership, core bounds, and collection limits before mutating state.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    Generation, MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS, UiDescriptor, UiDescriptorSink,
    UiRenderDescriptor, UiRenderKind, validate_ui_descriptor, validate_ui_render_descriptor,
};
use loom_core::{ErrorKind, LoomError};

use super::{ExtensionRuntime, lock};

type DescriptorKey = (String, String);
type RenderDescriptorKey = (String, String, String);

/// Descriptor state is staged per generation so a building generation can add,
/// replace, remove, or clear its own descriptors without disturbing the
/// published generation until the host swaps snapshots. Each generation map is
/// keyed by its deterministic ordering keys so state snapshots sort without an
/// extra pass. `dirty` records pending changes for the app-server wake loop.
pub(super) struct UiDescriptorState {
    descriptors: Mutex<BTreeMap<Generation, BTreeMap<DescriptorKey, UiDescriptor>>>,
    render_descriptors:
        Mutex<BTreeMap<Generation, BTreeMap<RenderDescriptorKey, UiRenderDescriptor>>>,
    published_generation: Mutex<Option<Generation>>,
    dirty: AtomicBool,
}

impl UiDescriptorState {
    pub(super) fn new() -> Self {
        Self {
            descriptors: Mutex::new(BTreeMap::new()),
            render_descriptors: Mutex::new(BTreeMap::new()),
            published_generation: Mutex::new(None),
            dirty: AtomicBool::new(false),
        }
    }

    fn published_generation(&self) -> Option<Generation> {
        *lock(&self.published_generation)
    }

    fn set_published_generation(&self, generation: Generation) -> Option<Generation> {
        let mut published = lock(&self.published_generation);
        let previous = *published;
        *published = Some(generation);
        previous
    }

    fn latest_generation(&self) -> Option<Generation> {
        let latest_descriptor = lock(&self.descriptors).keys().next_back().copied();
        let latest_render = lock(&self.render_descriptors).keys().next_back().copied();
        match (latest_descriptor, latest_render) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        }
    }

    fn effective_published_generation(&self) -> Option<Generation> {
        self.published_generation()
            .or_else(|| self.latest_generation())
    }

    fn state_at(
        &self,
        generation: Option<Generation>,
    ) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let Some(generation) = generation else {
            return (Vec::new(), Vec::new());
        };
        let descriptors = lock(&self.descriptors)
            .get(&generation)
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default();
        let render_descriptors = lock(&self.render_descriptors)
            .get(&generation)
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default();
        (descriptors, render_descriptors)
    }

    fn has_entries_at(&self, generation: Generation) -> bool {
        lock(&self.descriptors)
            .get(&generation)
            .is_some_and(|map| !map.is_empty())
            || lock(&self.render_descriptors)
                .get(&generation)
                .is_some_and(|map| !map.is_empty())
    }

    /// Removes staged state for every generation other than `generation`.
    /// Returns whether any descriptor entry was removed.
    fn prune_except(&self, generation: Generation) -> bool {
        let mut removed = false;
        {
            let mut generations = lock(&self.descriptors);
            generations.retain(|key, map| {
                if *key == generation {
                    true
                } else {
                    removed |= !map.is_empty();
                    false
                }
            });
        }
        {
            let mut generations = lock(&self.render_descriptors);
            generations.retain(|key, map| {
                if *key == generation {
                    true
                } else {
                    removed |= !map.is_empty();
                    false
                }
            });
        }
        removed
    }

    fn clear_all(&self) -> bool {
        let removed_descriptors = {
            let mut generations = lock(&self.descriptors);
            let had_entries = generations.values().any(|map| !map.is_empty());
            generations.clear();
            had_entries
        };
        let removed_renders = {
            let mut generations = lock(&self.render_descriptors);
            let had_entries = generations.values().any(|map| !map.is_empty());
            generations.clear();
            had_entries
        };
        removed_descriptors || removed_renders
    }

    fn clear_ephemeral(&self, published: Option<Generation>) -> bool {
        let mut changed_published = false;
        {
            let mut generations = lock(&self.descriptors);
            for (generation, map) in generations.iter_mut() {
                let before = map.len();
                map.retain(|_, descriptor| !descriptor.ephemeral);
                if Some(*generation) == published && map.len() != before {
                    changed_published = true;
                }
            }
            generations.retain(|_, map| !map.is_empty());
        }
        {
            let mut generations = lock(&self.render_descriptors);
            // Render descriptors carry no ephemeral flag; keep them intact.
            generations.retain(|_, map| !map.is_empty());
        }
        changed_published
    }
}

fn invalid(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message.into())
}

fn check_owner(extension: &str, owner: &str, what: &str) -> Result<(), LoomError> {
    if owner != extension {
        return Err(invalid(format!(
            "{what} belongs to extension `{owner}`, not `{extension}`"
        )));
    }
    Ok(())
}

fn check_limit(is_new: bool, len: usize, limit: usize, what: &str) -> Result<(), LoomError> {
    if is_new && len >= limit {
        return Err(invalid(format!(
            "{what} limit reached: maximum {limit} entries"
        )));
    }
    Ok(())
}

impl ExtensionRuntime {
    fn notify_ui_descriptors_changed(&self) {
        // The first generation loads before any snapshot is published; its
        // descriptors are part of the initial snapshot rather than an update.
        if self.snapshot().is_none() {
            return;
        }
        self.inner
            .ui_descriptors
            .dirty
            .store(true, Ordering::SeqCst);
        self.notify_waker();
    }

    fn ui_descriptors_mutated(&self, generation: Generation) {
        if self.snapshot().is_none() {
            return;
        }
        // Writes to a building generation are staged and must not notify
        // readers until the generation is published.
        if self.inner.ui_descriptors.effective_published_generation() != Some(generation) {
            return;
        }
        self.notify_ui_descriptors_changed();
    }

    /// Synchronizes staged descriptor state with a newly published snapshot
    /// generation. Descriptors from replaced generations are dropped only at
    /// this point, after publication, so a failed or abandoned build leaves the
    /// published generation's state intact.
    pub(super) fn sync_ui_descriptors_snapshot_generation(&self, generation: Option<Generation>) {
        let Some(generation) = generation else {
            return;
        };
        let previous = self
            .inner
            .ui_descriptors
            .set_published_generation(generation);
        if previous == Some(generation) {
            // Re-observing the published generation means any staged writes
            // came from an abandoned build; discard them so a later reload
            // that reuses the generation number cannot resurrect drafts.
            self.inner.ui_descriptors.prune_except(generation);
            return;
        }
        let Some(previous) = previous else {
            self.inner.ui_descriptors.prune_except(generation);
            return;
        };
        let previous_had_entries = self.inner.ui_descriptors.has_entries_at(previous);
        self.inner.ui_descriptors.prune_except(generation);
        let new_has_entries = self.inner.ui_descriptors.has_entries_at(generation);
        if previous_had_entries || new_has_entries {
            self.notify_ui_descriptors_changed();
        }
    }

    /// Validates a sink write against the published snapshot. Calls from the
    /// generation being built (initial load or reload) have a generation newer
    /// than the published snapshot and are allowed; old generations and
    /// disabled or missing extensions at the published generation fail closed.
    fn validate_ui_descriptor_generation(
        &self,
        extension: &str,
        generation: Generation,
    ) -> Result<(), LoomError> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let published = snapshot.generation();
        if generation < published {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "stale extension generation: sink call is at generation {generation}, active generation is {published}"
                ),
            ));
        }
        if generation == published {
            let (loaded, enabled) = self.extension_loaded(extension);
            if !loaded || !enabled {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("extension `{extension}` is not loaded or is disabled"),
                ));
            }
        }
        Ok(())
    }

    /// Current descriptors sorted by `(extension, id)` and render descriptors
    /// sorted by `(extension, kind, custom_type)`.
    pub fn ui_descriptor_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let generation = self.inner.ui_descriptors.effective_published_generation();
        self.inner.ui_descriptors.state_at(generation)
    }

    /// Drains a full descriptor replacement when state changed since the last
    /// call. The dirty flag is cleared atomically before reading maps so a
    /// concurrent mutation marks a later update dirty.
    pub fn take_ui_descriptor_updates(
        &self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        if !self
            .inner
            .ui_descriptors
            .dirty
            .swap(false, Ordering::SeqCst)
        {
            return None;
        }
        Some(self.ui_descriptor_state())
    }

    /// Clears every descriptor and render descriptor owned by any extension.
    /// Used on session identity reset.
    pub fn clear_ui_descriptors(&self) {
        if self.inner.ui_descriptors.clear_all() {
            self.notify_ui_descriptors_changed();
        }
    }

    /// Promotes `generation` as the published descriptor state and drops
    /// descriptors written by replaced generations after a successful reload.
    pub fn clear_stale_ui_descriptors(&self, generation: Generation) {
        let previous = self
            .inner
            .ui_descriptors
            .set_published_generation(generation);
        let previous = previous.or_else(|| self.snapshot().map(|snapshot| snapshot.generation()));
        let previous_had_entries =
            previous.is_some_and(|previous| self.inner.ui_descriptors.has_entries_at(previous));
        self.inner.ui_descriptors.prune_except(generation);
        let new_has_entries = self.inner.ui_descriptors.has_entries_at(generation);
        if previous != Some(generation) && (previous_had_entries || new_has_entries) {
            self.notify_ui_descriptors_changed();
        }
    }

    /// Removes descriptors marked ephemeral at the start of a turn while
    /// leaving persistent descriptors in place until replaced or cleared.
    pub fn clear_ephemeral_ui_descriptors(&self) {
        let published = self.inner.ui_descriptors.effective_published_generation();
        if self.inner.ui_descriptors.clear_ephemeral(published) {
            self.notify_ui_descriptors_changed();
        }
    }
}

impl UiDescriptorSink for ExtensionRuntime {
    fn set_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiDescriptor,
    ) -> Result<(), LoomError> {
        self.validate_ui_descriptor_generation(extension, generation)?;
        check_owner(extension, &descriptor.extension, "ui descriptor")?;
        validate_ui_descriptor(&descriptor)?;
        let key = (extension.to_string(), descriptor.id.clone());
        {
            let mut generations = lock(&self.inner.ui_descriptors.descriptors);
            let map = generations.entry(generation).or_default();
            check_limit(
                !map.contains_key(&key),
                map.len(),
                MAX_UI_DESCRIPTORS,
                "UI descriptor",
            )?;
            map.insert(key, descriptor);
        }
        self.ui_descriptors_mutated(generation);
        Ok(())
    }

    fn remove_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        id: &str,
    ) -> Result<bool, LoomError> {
        self.validate_ui_descriptor_generation(extension, generation)?;
        if id.is_empty() {
            return Err(invalid("ui descriptor id must not be empty"));
        }
        let removed = {
            let mut generations = lock(&self.inner.ui_descriptors.descriptors);
            let removed = generations
                .get_mut(&generation)
                .and_then(|map| map.remove(&(extension.to_string(), id.to_string())))
                .is_some();
            if removed
                && generations
                    .get(&generation)
                    .is_some_and(|map| map.is_empty())
            {
                generations.remove(&generation);
            }
            removed
        };
        if removed {
            self.ui_descriptors_mutated(generation);
        }
        Ok(removed)
    }

    fn set_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError> {
        self.validate_ui_descriptor_generation(extension, generation)?;
        check_owner(extension, &descriptor.extension, "ui render descriptor")?;
        validate_ui_render_descriptor(&descriptor)?;
        let key = (
            extension.to_string(),
            descriptor.kind.as_str().to_string(),
            descriptor.custom_type.clone(),
        );
        {
            let mut generations = lock(&self.inner.ui_descriptors.render_descriptors);
            let map = generations.entry(generation).or_default();
            check_limit(
                !map.contains_key(&key),
                map.len(),
                MAX_UI_RENDER_DESCRIPTORS,
                "UI render descriptor",
            )?;
            map.insert(key, descriptor);
        }
        self.ui_descriptors_mutated(generation);
        Ok(())
    }

    fn remove_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, LoomError> {
        self.validate_ui_descriptor_generation(extension, generation)?;
        if custom_type.is_empty() {
            return Err(invalid(
                "ui render descriptor custom_type must not be empty",
            ));
        }
        let removed = {
            let mut generations = lock(&self.inner.ui_descriptors.render_descriptors);
            let removed = generations
                .get_mut(&generation)
                .and_then(|map| {
                    map.remove(&(
                        extension.to_string(),
                        kind.as_str().to_string(),
                        custom_type.to_string(),
                    ))
                })
                .is_some();
            if removed
                && generations
                    .get(&generation)
                    .is_some_and(|map| map.is_empty())
            {
                generations.remove(&generation);
            }
            removed
        };
        if removed {
            self.ui_descriptors_mutated(generation);
        }
        Ok(removed)
    }

    fn clear(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.validate_ui_descriptor_generation(extension, generation)?;
        let removed_descriptors = {
            let mut generations = lock(&self.inner.ui_descriptors.descriptors);
            let mut removed = false;
            if let Some(map) = generations.get_mut(&generation) {
                let before = map.len();
                map.retain(|(owner, _), _| owner != extension);
                removed = map.len() != before;
            }
            if removed
                && generations
                    .get(&generation)
                    .is_some_and(|map| map.is_empty())
            {
                generations.remove(&generation);
            }
            removed
        };
        let removed_renders = {
            let mut generations = lock(&self.inner.ui_descriptors.render_descriptors);
            let mut removed = false;
            if let Some(map) = generations.get_mut(&generation) {
                let before = map.len();
                map.retain(|(owner, _, _), _| owner != extension);
                removed = map.len() != before;
            }
            if removed
                && generations
                    .get(&generation)
                    .is_some_and(|map| map.is_empty())
            {
                generations.remove(&generation);
            }
            removed
        };
        if removed_descriptors || removed_renders {
            self.ui_descriptors_mutated(generation);
        }
        Ok(())
    }
}
