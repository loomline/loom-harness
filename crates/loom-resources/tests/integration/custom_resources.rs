use std::collections::BTreeMap;

use loom_resources::{
    CustomResource, ResourceFilterSet, ResourceKind, ResourceScope, ResourceSet, ResourceSource,
};
use serde_json::json;

fn custom_item(
    kind: &str,
    name: &str,
    source: ResourceSource,
    filter_scope: Option<ResourceScope>,
) -> CustomResource {
    CustomResource {
        kind: kind.to_string(),
        name: name.to_string(),
        description: None,
        content: Some(name.to_string()),
        metadata: json!({}),
        source,
        path: format!("{kind}/{name}.json").into(),
        filter_scope,
    }
}

#[test]
fn custom_resource_accessors_and_empty_check() {
    let mut set = ResourceSet::default();
    assert!(set.is_empty());
    assert!(set.custom_resources("widget").is_empty());
    assert!(set.custom_resource("widget", "clock").is_none());

    let resource = CustomResource {
        kind: "widget".to_string(),
        name: "clock".to_string(),
        description: Some("Clock widget".to_string()),
        content: Some("hh:mm".to_string()),
        metadata: json!({"refresh_ms": 1000}),
        source: ResourceSource::Extension,
        path: "ext/clock.json".into(),
        filter_scope: None,
    };
    let serialized = serde_json::to_value(&resource).expect("serialize CustomResource");
    let decoded: CustomResource =
        serde_json::from_value(serialized).expect("deserialize CustomResource");
    assert_eq!(decoded, resource);

    let mut custom = BTreeMap::new();
    custom.insert("widget".to_string(), vec![resource.clone()]);
    set.custom = custom;

    assert!(!set.is_empty());
    assert_eq!(
        set.custom_resources("widget"),
        std::slice::from_ref(&resource)
    );
    assert_eq!(set.custom_resource("widget", "clock"), Some(&resource));
    assert!(set.custom_resource("widget", "missing").is_none());
    assert!(set.custom_resources("other").is_empty());

    set.custom.get_mut("widget").unwrap().clear();
    assert!(set.is_empty());
}

#[test]
fn resource_filter_set_filters_custom_resources_with_scopes_and_prefixes() {
    let mut set = ResourceSet::default();
    set.custom.insert(
        "persona".to_string(),
        vec![
            custom_item("persona", "analyst", ResourceSource::User, None),
            custom_item("persona", "reviewer", ResourceSource::Project, None),
            custom_item(
                "persona",
                "pkg-helper",
                ResourceSource::User,
                Some(ResourceScope::Package),
            ),
            custom_item("persona", "ext-bot", ResourceSource::Extension, None),
        ],
    );
    set.custom.insert(
        "widget".to_string(),
        vec![custom_item("widget", "blocked", ResourceSource::User, None)],
    );

    let filter = ResourceFilterSet::parse([
        "!custom/blocked",
        "-extension:custom/ext-*",
        "-package:custom/pkg-*",
    ])
    .expect("valid custom filter rules");
    filter.apply(&mut set, ResourceScope::All);

    assert!(
        set.custom_resources("widget").is_empty(),
        "empty custom kind bucket must be pruned after filtering"
    );
    let names: Vec<&str> = set
        .custom_resources("persona")
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    assert_eq!(names, vec!["analyst", "reviewer"]);

    let include_only =
        ResourceFilterSet::parse(["+user:custom/analyst"]).expect("valid include rule");
    assert!(include_only.allows(ResourceKind::Custom, "analyst", ResourceScope::User));
    assert!(!include_only.allows(ResourceKind::Custom, "other", ResourceScope::User));
    assert!(include_only.allows(ResourceKind::Custom, "reviewer", ResourceScope::Project));
    assert!(include_only.allows(ResourceKind::Skill, "other", ResourceScope::User));
    include_only.apply(&mut set, ResourceScope::All);
    let names_after_include: Vec<&str> = set
        .custom_resources("persona")
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    assert_eq!(names_after_include, vec!["analyst", "reviewer"]);
}

#[test]
fn resource_filter_set_supports_bare_pattern_and_explicit_scope_override() {
    let mut set = ResourceSet::default();
    set.custom.insert(
        "persona".to_string(),
        vec![
            custom_item("persona", "secret", ResourceSource::User, None),
            custom_item("persona", "public", ResourceSource::User, None),
        ],
    );
    let filter = ResourceFilterSet::parse(["-extension:secret"]).expect("valid scoped rule");
    // Under ResourceScope::All the User item stays allowed.
    filter.apply(&mut set, ResourceScope::All);
    assert!(set.custom_resource("persona", "secret").is_some());
    // When caller forces ResourceScope::Extension, the scoped rule removes it.
    filter.apply(&mut set, ResourceScope::Extension);
    assert!(set.custom_resource("persona", "secret").is_none());
    assert!(set.custom_resource("persona", "public").is_some());
}
