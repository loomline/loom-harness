//! Unit tests for generation-staged UI descriptor state.

use crate::{UiDescriptor, UiDescriptorSink, UiRenderDescriptor, UiRenderKind, UiSlot};

use super::{default_fixture, published_snapshot_at_generation};

fn descriptor(extension: &str, id: &str, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: extension.to_string(),
        id: id.to_string(),
        slot: UiSlot::Footer,
        text: text.to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
    }
}

fn render_descriptor(extension: &str, custom_type: &str) -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: extension.to_string(),
        kind: UiRenderKind::Message,
        custom_type: custom_type.to_string(),
        fallback_text: format!("{custom_type} fallback"),
        title: None,
        label: None,
        accent: None,
        structured_content: None,
    }
}

fn two_extension_snapshot(generation: u64) -> std::sync::Arc<crate::ExtensionSnapshot> {
    published_snapshot_at_generation(generation, &[("ext", &[]), ("other", &[])])
}

#[test]
fn building_generation_writes_leave_published_state_intact_until_publication() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let first = fixture.generation;
    runtime.set_snapshot(Some(two_extension_snapshot(1)));
    runtime
        .set_descriptor("ext", first, descriptor("ext", "status", "published"))
        .unwrap();
    runtime
        .set_descriptor("other", first, descriptor("other", "footer", "other"))
        .unwrap();
    runtime
        .set_render_descriptor("ext", first, render_descriptor("ext", "card"))
        .unwrap();
    assert!(runtime.take_ui_descriptor_updates().is_some());

    let second_snapshot = two_extension_snapshot(2);
    let second = second_snapshot.generation();
    assert_ne!(second, first);

    // Staged writes for the building generation, including remove and clear,
    // must not touch the published generation.
    runtime
        .set_descriptor("ext", second, descriptor("ext", "status", "building"))
        .unwrap();
    assert!(runtime.remove_descriptor("ext", second, "status").unwrap());
    runtime.clear("ext", second).unwrap();
    runtime
        .set_descriptor("ext", second, descriptor("ext", "new", "new"))
        .unwrap();
    runtime
        .set_render_descriptor("ext", second, render_descriptor("ext", "new-card"))
        .unwrap();

    let (descriptors, renders) = runtime.ui_descriptor_state();
    assert_eq!(descriptors.len(), 2);
    assert!(
        descriptors
            .iter()
            .any(|descriptor| descriptor.extension == "ext"
                && descriptor.id == "status"
                && descriptor.text == "published")
    );
    assert!(
        descriptors
            .iter()
            .any(|descriptor| descriptor.extension == "other" && descriptor.id == "footer")
    );
    assert_eq!(renders.len(), 1);
    assert_eq!(renders[0].custom_type, "card");
    assert!(
        runtime.take_ui_descriptor_updates().is_none(),
        "building writes must not mark published UI state dirty"
    );

    runtime.clear_stale_ui_descriptors(second);
    runtime.set_snapshot(Some(second_snapshot));
    let (descriptors, renders) = runtime.ui_descriptor_state();
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].id, "new");
    assert_eq!(descriptors[0].text, "new");
    assert_eq!(renders.len(), 1);
    assert_eq!(renders[0].custom_type, "new-card");
    let (updated_descriptors, updated_renders) = runtime
        .take_ui_descriptor_updates()
        .expect("publication change must be observable");
    assert_eq!(updated_descriptors, descriptors);
    assert_eq!(updated_renders, renders);
}

#[test]
fn clear_at_published_generation_only_removes_acting_extension() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let generation = fixture.generation;
    runtime.set_snapshot(Some(two_extension_snapshot(1)));
    runtime
        .set_descriptor("ext", generation, descriptor("ext", "status", "one"))
        .unwrap();
    runtime
        .set_descriptor("other", generation, descriptor("other", "footer", "two"))
        .unwrap();
    runtime
        .set_render_descriptor("ext", generation, render_descriptor("ext", "card"))
        .unwrap();
    runtime
        .set_render_descriptor("other", generation, render_descriptor("other", "row"))
        .unwrap();
    assert!(runtime.take_ui_descriptor_updates().is_some());

    runtime.clear("ext", generation).unwrap();
    let (descriptors, renders) = runtime.ui_descriptor_state();
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].extension, "other");
    assert_eq!(descriptors[0].id, "footer");
    assert_eq!(renders.len(), 1);
    assert_eq!(renders[0].extension, "other");
    assert_eq!(renders[0].custom_type, "row");
    assert!(runtime.take_ui_descriptor_updates().is_some());

    runtime.clear("other", generation).unwrap();
    let (descriptors, renders) = runtime.ui_descriptor_state();
    assert!(descriptors.is_empty());
    assert!(renders.is_empty());
}

#[test]
fn failed_or_abandoned_reload_leaves_published_ui_state_untouched() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let first = fixture.generation;
    let first_snapshot = two_extension_snapshot(1);
    runtime.set_snapshot(Some(first_snapshot.clone()));
    runtime
        .set_descriptor("ext", first, descriptor("ext", "status", "stable"))
        .unwrap();
    runtime
        .set_descriptor("other", first, descriptor("other", "footer", "stable"))
        .unwrap();
    runtime
        .set_render_descriptor("ext", first, render_descriptor("ext", "card"))
        .unwrap();
    let published_state = runtime.ui_descriptor_state();
    let _ = runtime.take_ui_descriptor_updates();

    // Simulate an attempted reload that builds generation 2 and writes,
    // removes, and clears descriptors, then abandons without publishing.
    let abandoned = two_extension_snapshot(2).generation();
    runtime
        .set_descriptor("ext", abandoned, descriptor("ext", "status", "draft"))
        .unwrap();
    assert!(
        runtime
            .remove_descriptor("ext", abandoned, "status")
            .unwrap()
    );
    runtime
        .set_descriptor("ext", abandoned, descriptor("ext", "extra", "draft"))
        .unwrap();
    runtime
        .remove_descriptor("ext", abandoned, "extra")
        .unwrap();
    runtime.clear("ext", abandoned).unwrap();
    runtime.clear("other", abandoned).unwrap();
    runtime
        .set_render_descriptor("ext", abandoned, render_descriptor("ext", "draft"))
        .unwrap();
    assert!(
        runtime
            .remove_render_descriptor("ext", abandoned, UiRenderKind::Message, "draft")
            .unwrap()
    );
    runtime.clear("ext", abandoned).unwrap();
    runtime
        .set_descriptor("ext", abandoned, descriptor("ext", "lingering", "draft"))
        .unwrap();

    // Re-observing the unchanged published snapshot must keep the old state
    // and discard the abandoned staging so generation reuse cannot leak it.
    runtime.set_snapshot(Some(first_snapshot));
    assert_eq!(runtime.ui_descriptor_state(), published_state);
    assert!(
        runtime.take_ui_descriptor_updates().is_none(),
        "an abandoned reload must not notify readers"
    );

    // A later successful publication switches to the newly staged generation.
    let second_snapshot = two_extension_snapshot(2);
    let second = second_snapshot.generation();
    runtime
        .set_descriptor("ext", second, descriptor("ext", "status", "published-2"))
        .unwrap();
    runtime.clear_stale_ui_descriptors(second);
    runtime.set_snapshot(Some(second_snapshot));
    let (descriptors, renders) = runtime.ui_descriptor_state();
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].text, "published-2");
    assert!(renders.is_empty());
    assert!(runtime.take_ui_descriptor_updates().is_some());
    assert!(
        runtime
            .ui_descriptor_state()
            .0
            .iter()
            .all(|descriptor| descriptor.id != "lingering"),
        "abandoned staging must not leak into the reused generation"
    );
}

#[test]
fn generation_staging_keeps_limits_per_generation() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let first = fixture.generation;
    let second = two_extension_snapshot(2).generation();
    for index in 0..crate::MAX_UI_DESCRIPTORS {
        runtime
            .set_descriptor(
                "ext",
                first,
                descriptor("ext", &format!("id-{index}"), "published"),
            )
            .unwrap();
    }
    runtime
        .set_descriptor("ext", second, descriptor("ext", "new", "staged"))
        .unwrap();
    assert_eq!(
        runtime.ui_descriptor_state().0.len(),
        crate::MAX_UI_DESCRIPTORS,
        "published generation stays at its own limit count"
    );
    for index in 1..crate::MAX_UI_DESCRIPTORS {
        runtime
            .set_descriptor(
                "ext",
                second,
                descriptor("ext", &format!("staged-{index}"), "staged"),
            )
            .unwrap();
    }
    let error = runtime
        .set_descriptor("ext", second, descriptor("ext", "overflow", "staged"))
        .unwrap_err();
    assert!(error.message.contains("limit reached"));
}
