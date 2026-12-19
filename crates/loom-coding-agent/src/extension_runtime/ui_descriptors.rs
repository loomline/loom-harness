//! Per-session UI descriptor state for extensions, plus the host-side
//! [`UiDescriptorSink`] implementation that validates generation liveness,
//! ownership, core bounds, and collection limits before mutating state.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use loom_core::{ErrorKind, LoomError};
use loom_ext::{
    Generation, MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS, UiDescriptor, UiDescriptorSink,
    UiRenderDescriptor, UiRenderKind, validate_ui_descriptor, validate_ui_render_descriptor,
};

use super::{ExtensionRuntime, lock};

/// A descriptor plus the generation that wrote it. The generation lets a
/// reload drop entries from the replaced generation while keeping descriptors
/// the new generation declared while its scripts were loading.
#[derive(Clone)]
struct StoredDescriptor {
    generation: Generation,
    descriptor: UiDescriptor,
}

#[derive(Clone)]
struct StoredRenderDescriptor {
    generation: Generation,
    descriptor: UiRenderDescriptor,
}

/// Descriptor maps are keyed by their deterministic ordering keys so state
/// snapshots sort without an extra pass. `dirty` records pending changes for
/// the app-server wake loop.
pub(super) struct UiDescriptorState {
    descriptors: Mutex<BTreeMap<(String, String), StoredDescriptor>>,
    render_descriptors: Mutex<BTreeMap<(String, String, String), StoredRenderDescriptor>>,
    dirty: AtomicBool,
}

impl UiDescriptorState {
    pub(super) fn new() -> Self {
        Self {
            descriptors: Mutex::new(BTreeMap::new()),
            render_descriptors: Mutex::new(BTreeMap::new()),
            dirty: AtomicBool::new(false),
        }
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
    fn ui_descriptors_mutated(&self) {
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
    pub(crate) fn ui_descriptor_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let descriptors = lock(&self.inner.ui_descriptors.descriptors)
            .values()
            .map(|stored| stored.descriptor.clone())
            .collect();
        let render_descriptors = lock(&self.inner.ui_descriptors.render_descriptors)
            .values()
            .map(|stored| stored.descriptor.clone())
            .collect();
        (descriptors, render_descriptors)
    }

    /// Drains a full descriptor replacement when state changed since the last
    /// call. The dirty flag is cleared atomically before reading maps so a
    /// concurrent mutation marks a later update dirty.
    pub(crate) fn take_ui_descriptor_updates(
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
    pub(crate) fn clear_ui_descriptors(&self) {
        let removed_descriptors = {
            let mut map = lock(&self.inner.ui_descriptors.descriptors);
            let had_entries = !map.is_empty();
            map.clear();
            had_entries
        };
        let removed_renders = {
            let mut map = lock(&self.inner.ui_descriptors.render_descriptors);
            let had_entries = !map.is_empty();
            map.clear();
            had_entries
        };
        if removed_descriptors || removed_renders {
            self.ui_descriptors_mutated();
        }
    }

    /// Drops descriptors written by replaced generations after a reload while
    /// preserving descriptors the new generation declared while loading.
    #[cfg(feature = "scripting")]
    pub(crate) fn clear_stale_ui_descriptors(&self, generation: Generation) {
        let removed_descriptors = {
            let mut map = lock(&self.inner.ui_descriptors.descriptors);
            let before = map.len();
            map.retain(|_, stored| stored.generation == generation);
            map.len() != before
        };
        let removed_renders = {
            let mut map = lock(&self.inner.ui_descriptors.render_descriptors);
            let before = map.len();
            map.retain(|_, stored| stored.generation == generation);
            map.len() != before
        };
        if removed_descriptors || removed_renders {
            self.ui_descriptors_mutated();
        }
    }

    /// Removes descriptors marked ephemeral at the start of a turn while
    /// leaving persistent descriptors in place until replaced or cleared.
    pub(crate) fn clear_ephemeral_ui_descriptors(&self) {
        let mut map = lock(&self.inner.ui_descriptors.descriptors);
        let before = map.len();
        map.retain(|_, stored| !stored.descriptor.ephemeral);
        let removed = map.len() != before;
        drop(map);
        if removed {
            self.ui_descriptors_mutated();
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
            let mut map = lock(&self.inner.ui_descriptors.descriptors);
            // Reconcile stale entries before counting so a reload cannot hit
            // the limit because of descriptors from the replaced generation.
            map.retain(|_, stored| stored.generation >= generation);
            check_limit(
                !map.contains_key(&key),
                map.len(),
                MAX_UI_DESCRIPTORS,
                "UI descriptor",
            )?;
            map.insert(
                key,
                StoredDescriptor {
                    generation,
                    descriptor,
                },
            );
        }
        self.ui_descriptors_mutated();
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
            let mut map = lock(&self.inner.ui_descriptors.descriptors);
            map.retain(|_, stored| stored.generation >= generation);
            map.remove(&(extension.to_string(), id.to_string()))
                .is_some()
        };
        if removed {
            self.ui_descriptors_mutated();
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
            let mut map = lock(&self.inner.ui_descriptors.render_descriptors);
            map.retain(|_, stored| stored.generation >= generation);
            check_limit(
                !map.contains_key(&key),
                map.len(),
                MAX_UI_RENDER_DESCRIPTORS,
                "UI render descriptor",
            )?;
            map.insert(
                key,
                StoredRenderDescriptor {
                    generation,
                    descriptor,
                },
            );
        }
        self.ui_descriptors_mutated();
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
            let mut map = lock(&self.inner.ui_descriptors.render_descriptors);
            map.retain(|_, stored| stored.generation >= generation);
            map.remove(&(
                extension.to_string(),
                kind.as_str().to_string(),
                custom_type.to_string(),
            ))
            .is_some()
        };
        if removed {
            self.ui_descriptors_mutated();
        }
        Ok(removed)
    }

    fn clear(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.validate_ui_descriptor_generation(extension, generation)?;
        let removed_descriptors = {
            let mut map = lock(&self.inner.ui_descriptors.descriptors);
            let before = map.len();
            map.retain(|(owner, _), stored| stored.generation >= generation && owner != extension);
            map.len() != before
        };
        let removed_renders = {
            let mut map = lock(&self.inner.ui_descriptors.render_descriptors);
            let before = map.len();
            map.retain(|(owner, _, _), stored| {
                stored.generation >= generation && owner != extension
            });
            map.len() != before
        };
        if removed_descriptors || removed_renders {
            self.ui_descriptors_mutated();
        }
        Ok(())
    }
}
