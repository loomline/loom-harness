//! Declarative UI descriptor state for the terminal frontend.

use std::collections::BTreeMap;

use loom_app_client::{Snapshot, UiDescriptor, UiRenderDescriptor, UiRenderKind, UiSlot};

use super::state::AppState;

pub(crate) type UiDescriptorMap = BTreeMap<(String, String), UiDescriptor>;
pub(crate) type UiRenderDescriptorMap =
    BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>;

/// Normalize snapshot descriptors into deterministic `(extension, id)` order.
pub(crate) fn normalize_ui_descriptors(descriptors: &[UiDescriptor]) -> UiDescriptorMap {
    let mut map = UiDescriptorMap::new();
    for descriptor in descriptors {
        map.insert(
            (descriptor.extension.clone(), descriptor.id.clone()),
            descriptor.clone(),
        );
    }
    map
}

/// Normalize render descriptors into deterministic `(extension, kind, custom_type)` order.
pub(crate) fn normalize_ui_render_descriptors(
    descriptors: &[UiRenderDescriptor],
) -> UiRenderDescriptorMap {
    let mut map = UiRenderDescriptorMap::new();
    for descriptor in descriptors {
        map.insert(
            (
                descriptor.extension.clone(),
                descriptor.kind,
                descriptor.custom_type.clone(),
            ),
            descriptor.clone(),
        );
    }
    map
}

impl AppState {
    /// Replace declarative descriptors from a snapshot or replacement event.
    pub(crate) fn set_ui_descriptors(
        &mut self,
        descriptors: &[UiDescriptor],
        render_descriptors: &[UiRenderDescriptor],
    ) {
        let prev = std::mem::replace(
            &mut self.ui_descriptors,
            normalize_ui_descriptors(descriptors),
        );
        self.sync_toast_timestamps(&prev, std::time::Instant::now());
        self.ui_render_descriptors = normalize_ui_render_descriptors(render_descriptors);
        self.transcript
            .set_render_descriptors(self.ui_render_descriptors.clone());
    }

    /// Clear declarative descriptor state on disconnect.
    pub(crate) fn clear_ui_descriptors(&mut self) {
        self.ui_descriptors.clear();
        self.toast_inserted_at.clear();
        self.ui_render_descriptors.clear();
        self.ui_resources.clear();
        self.transcript.set_render_descriptors(BTreeMap::new());
    }

    /// Look up a render descriptor keyed by extension, kind, and custom type.
    pub fn render_descriptor(
        &self,
        extension: &str,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Option<&UiRenderDescriptor> {
        self.ui_render_descriptors
            .get(&(extension.to_string(), kind, custom_type.to_string()))
    }

    /// Descriptors in one slot sorted by `(extension, id)`.
    pub fn descriptors_in_slot(&self, slot: UiSlot) -> Vec<&UiDescriptor> {
        self.ui_descriptors
            .values()
            .filter(|descriptor| descriptor.slot == slot)
            .collect()
    }

    /// Apply a full-replacement descriptor event without touching transcript cells.
    pub(crate) fn apply_ui_descriptor_event(
        &mut self,
        descriptors: &[UiDescriptor],
        render_descriptors: &[UiRenderDescriptor],
    ) {
        self.set_ui_descriptors(descriptors, render_descriptors);
    }

    /// Replace declared `ui://` resources from a snapshot or replacement event.
    pub(crate) fn set_ui_resources(
        &mut self,
        resources: &[loom_app_client::UiResourceDeclaration],
    ) {
        self.ui_resources = resources.to_vec();
    }

    /// Hydrate descriptor maps from a snapshot; the transcript is rebuilt by the caller.
    pub(crate) fn hydrate_ui_descriptor_maps(&mut self, snapshot: &Snapshot) {
        let prev = std::mem::replace(
            &mut self.ui_descriptors,
            normalize_ui_descriptors(&snapshot.ui_descriptors),
        );
        self.sync_toast_timestamps(&prev, std::time::Instant::now());
        self.ui_render_descriptors =
            normalize_ui_render_descriptors(&snapshot.ui_render_descriptors);
        self.ui_resources = snapshot.ui_resources.clone();
    }
}
