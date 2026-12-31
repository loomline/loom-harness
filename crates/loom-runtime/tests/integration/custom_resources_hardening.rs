use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, ExtensionContribution, ExtensionContributionSet,
    ExtensionOrigin, HOOK_REGISTER, RESOURCE_REGISTER, ResourceContribution, ResourceKind,
    SKILL_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER,
};
use loom_ext_host::GrantedCapabilities;
use loom_resources::{
    CustomResource, ResourceDiagnosticCode, ResourceDiagnosticSeverity, ResourceDiscoveryContext,
    ResourceFilterSet, ResourceKind as ResKind, ResourceSet, ResourceSource,
};
use loom_runtime::extensions::resources::{
    MAX_EXTENSION_CUSTOM_RESOURCES, MAX_EXTENSION_RESOURCE_JSON_BYTES, MAX_EXTENSION_THEMES,
};
use loom_runtime::extensions::{ResourceMergeOptions, merge_resource_sets, merge_resources};
use serde_json::json;

fn all_resource_grants(extension_id: &str) -> BTreeMap<String, GrantedCapabilities> {
    let mut grants = BTreeMap::new();
    grants.insert(
        extension_id.to_string(),
        GrantedCapabilities::from_iter([
            RESOURCE_REGISTER.to_string(),
            SKILL_REGISTER.to_string(),
            TEMPLATE_REGISTER.to_string(),
            THEME_REGISTER.to_string(),
            HOOK_REGISTER.to_string(),
        ]),
    );
    grants
}

fn custom_entry(kind: &str, name: &str, source: ResourceSource, path: &str) -> CustomResource {
    CustomResource {
        kind: kind.to_string(),
        name: name.to_string(),
        description: None,
        content: Some(path.to_string()),
        metadata: json!({"origin": path}),
        source,
        path: PathBuf::from(path),
        filter_scope: None,
    }
}

#[tokio::test]
async fn extension_themes_validate_names_and_non_empty_json_object_shapes() {
    let mut contribution =
        ExtensionContribution::new("ext-themes", ExtensionOrigin::extension("ext-themes"));
    contribution.resources.extend([
        ResourceContribution {
            kind: ResourceKind::Theme,
            name: "bad name!".to_string(),
            path: None,
            content: None,
            metadata: json!({"accent": "#ffffff"}),
        },
        ResourceContribution {
            kind: ResourceKind::Theme,
            name: "empty-obj".to_string(),
            path: None,
            content: None,
            metadata: json!({}),
        },
        ResourceContribution {
            kind: ResourceKind::Theme,
            name: "array-data".to_string(),
            path: None,
            content: None,
            metadata: json!(["#000000"]),
        },
        ResourceContribution {
            kind: ResourceKind::Theme,
            name: "bad-json-content".to_string(),
            path: None,
            content: Some("{not-json".to_string()),
            metadata: serde_json::Value::Null,
        },
        ResourceContribution {
            kind: ResourceKind::Theme,
            name: "valid-content".to_string(),
            path: Some("/etc/passwd".into()),
            content: Some(r##"{"description":"Content theme","accent":"#38bdf8"}"##.to_string()),
            metadata: serde_json::Value::Null,
        },
    ]);
    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };

    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(all_resource_grants("ext-themes")),
    )
    .await;

    assert_eq!(merged.themes.len(), 1);
    let theme = merged.theme("valid-content").expect("valid theme retained");
    assert_eq!(theme.description.as_deref(), Some("Content theme"));
    assert_eq!(theme.data["accent"], "#38bdf8");
    assert_eq!(theme.path, PathBuf::from("ext-themes"));

    let parse_errors: Vec<_> = merged
        .diagnostics
        .iter()
        .filter(|d| d.code == ResourceDiagnosticCode::ParseError && d.kind == Some(ResKind::Theme))
        .collect();
    assert_eq!(
        parse_errors.len(),
        4,
        "expected parse errors for all invalid themes: {parse_errors:?}"
    );
}

#[tokio::test]
async fn empty_custom_kind_is_rejected_with_warning_diagnostic() {
    let mut contribution =
        ExtensionContribution::new("ext-kind", ExtensionOrigin::extension("ext-kind"));
    contribution.resources.extend([
        ResourceContribution {
            kind: ResourceKind::Custom(String::new()),
            name: "empty".to_string(),
            path: None,
            content: Some("x".to_string()),
            metadata: json!({}),
        },
        ResourceContribution {
            kind: ResourceKind::Custom("   \t ".to_string()),
            name: "whitespace".to_string(),
            path: None,
            content: Some("y".to_string()),
            metadata: json!({}),
        },
    ]);
    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };

    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(all_resource_grants("ext-kind")),
    )
    .await;

    assert!(merged.custom.is_empty());
    let warnings: Vec<_> = merged
        .diagnostics
        .iter()
        .filter(|d| {
            d.severity == ResourceDiagnosticSeverity::Warning
                && d.kind == Some(ResKind::Custom)
                && d.message.contains("empty kind")
        })
        .collect();
    assert_eq!(warnings.len(), 2, "unexpected diagnostics: {warnings:?}");
}

#[tokio::test]
async fn extension_prompt_theme_and_custom_stamp_virtual_provenance_ignoring_spoofed_paths() {
    let mut contribution =
        ExtensionContribution::new("ext-prov", ExtensionOrigin::extension("ext-prov"));
    contribution.resources.extend([
        ResourceContribution {
            kind: ResourceKind::Prompt,
            name: "greet".to_string(),
            path: Some("/spoofed/prompt.md".into()),
            content: Some("Hello".to_string()),
            metadata: json!({"description": "Greeting"}),
        },
        ResourceContribution {
            kind: ResourceKind::Theme,
            name: "nord".to_string(),
            path: Some("/spoofed/theme.json".into()),
            content: None,
            metadata: json!({"accent": "#88c0d0"}),
        },
        ResourceContribution {
            kind: ResourceKind::Custom("persona".to_string()),
            name: "analyst".to_string(),
            path: Some("/spoofed/persona.json".into()),
            content: Some("Concise".to_string()),
            metadata: json!({"tone": "direct"}),
        },
    ]);
    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };

    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(all_resource_grants("ext-prov")),
    )
    .await;

    let expected = PathBuf::from("ext-prov");
    assert_eq!(merged.template("greet").unwrap().path, expected);
    assert_eq!(merged.theme("nord").unwrap().path, expected);
    assert_eq!(
        merged.custom_resource("persona", "analyst").unwrap().path,
        expected
    );
}

#[tokio::test]
async fn extension_theme_and_custom_count_and_payload_size_bounds_drop_excess_with_warnings() {
    let mut contribution =
        ExtensionContribution::new("ext-bounds", ExtensionOrigin::extension("ext-bounds"));
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Theme,
        name: "oversized-theme".to_string(),
        path: None,
        content: None,
        metadata: json!({"blob": "x".repeat(MAX_EXTENSION_RESOURCE_JSON_BYTES)}),
    });
    for i in 0..=MAX_EXTENSION_THEMES {
        contribution.resources.push(ResourceContribution {
            kind: ResourceKind::Theme,
            name: format!("theme-{i:03}"),
            path: None,
            content: None,
            metadata: json!({"accent": "#112233"}),
        });
    }
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Custom("widget".to_string()),
        name: "oversized-widget".to_string(),
        path: None,
        content: Some("y".repeat(MAX_EXTENSION_RESOURCE_JSON_BYTES)),
        metadata: json!({"k": "v"}),
    });
    for i in 0..=MAX_EXTENSION_CUSTOM_RESOURCES {
        contribution.resources.push(ResourceContribution {
            kind: ResourceKind::Custom("widget".to_string()),
            name: format!("widget-{i:03}"),
            path: None,
            content: Some("ok".to_string()),
            metadata: json!({}),
        });
    }

    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };
    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(all_resource_grants("ext-bounds")),
    )
    .await;

    assert_eq!(merged.themes.len(), MAX_EXTENSION_THEMES);
    assert!(merged.theme("oversized-theme").is_none());
    assert_eq!(
        merged.custom_resources("widget").len(),
        MAX_EXTENSION_CUSTOM_RESOURCES
    );
    assert!(
        merged
            .custom_resource("widget", "oversized-widget")
            .is_none()
    );

    assert!(merged.diagnostics.iter().any(|d| {
        d.severity == ResourceDiagnosticSeverity::Warning
            && d.kind == Some(ResKind::Theme)
            && d.message.contains("exceeded maximum")
    }));
    assert!(merged.diagnostics.iter().any(|d| {
        d.severity == ResourceDiagnosticSeverity::Warning
            && d.kind == Some(ResKind::Theme)
            && d.name.as_deref() == Some("oversized-theme")
            && d.message.contains("exceeds maximum JSON size")
    }));
    assert!(merged.diagnostics.iter().any(|d| {
        d.severity == ResourceDiagnosticSeverity::Warning
            && d.kind == Some(ResKind::Custom)
            && d.message.contains("exceeded maximum")
    }));
    assert!(merged.diagnostics.iter().any(|d| {
        d.severity == ResourceDiagnosticSeverity::Warning
            && d.kind == Some(ResKind::Custom)
            && d.name.as_deref() == Some("widget:oversized-widget")
            && d.message.contains("exceeds maximum payload size")
    }));
}

#[tokio::test]
async fn custom_resource_precedence_emits_collisions_and_filters_before_override() {
    let mut base = ResourceSet::default();
    base.custom.insert(
        "persona".to_string(),
        vec![
            custom_entry("persona", "shared", ResourceSource::User, "user/shared"),
            custom_entry(
                "persona",
                "project-only",
                ResourceSource::Project,
                "project/only",
            ),
        ],
    );
    let mut package = ResourceSet::default();
    package.custom.insert(
        "persona".to_string(),
        vec![custom_entry(
            "persona",
            "shared",
            ResourceSource::Project,
            "project/shared",
        )],
    );
    let mut ext = ExtensionContribution::new("ext-prec", ExtensionOrigin::extension("ext-prec"));
    ext.resources.push(ResourceContribution {
        kind: ResourceKind::Custom("persona".to_string()),
        name: "shared".to_string(),
        path: None,
        content: Some("ext/shared".to_string()),
        metadata: json!({"origin": "ext/shared"}),
    });
    let contributions = ExtensionContributionSet { entries: vec![ext] };

    // Unfiltered: User wins over Project and Extension, emitting two collisions.
    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::new(base.clone())
            .with_package_resources(package.clone())
            .with_extension_grants(all_resource_grants("ext-prec")),
    )
    .await;
    assert_eq!(
        merged
            .custom_resource("persona", "shared")
            .unwrap()
            .path
            .to_string_lossy(),
        "user/shared"
    );
    let collisions: Vec<_> = merged
        .diagnostics
        .iter()
        .filter(|d| {
            d.code == ResourceDiagnosticCode::Collision
                && d.kind == Some(ResKind::Custom)
                && d.name.as_deref() == Some("persona:shared")
        })
        .collect();
    assert_eq!(collisions.len(), 2, "unexpected collisions: {collisions:?}");

    // Excluding user scope lets Project fall back as winner even with discovery context.
    let fallback_filter = ResourceFilterSet::parse(["-user:custom/shared"]).unwrap();
    let context = ResourceDiscoveryContext {
        workspace: PathBuf::from("/workspace"),
        config_dir: PathBuf::from("/config"),
        project_trusted: true,
    };
    let filtered_with_context = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::new(base.clone())
            .with_package_resources(package.clone())
            .with_discovery_context(context)
            .with_filters(fallback_filter)
            .with_extension_grants(all_resource_grants("ext-prec")),
    )
    .await;
    assert_eq!(
        filtered_with_context
            .custom_resource("persona", "shared")
            .unwrap()
            .path
            .to_string_lossy(),
        "project/shared"
    );

    // Excluding globally removes across all scopes and prunes empty kind buckets.
    let drop_all = ResourceFilterSet::parse(["!custom/shared", "!custom/project-only"]).unwrap();
    let dropped = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::new(base.clone())
            .with_package_resources(package.clone())
            .with_filters(drop_all)
            .with_extension_grants(all_resource_grants("ext-prec")),
    )
    .await;
    assert!(dropped.custom_resources("persona").is_empty());

    // merge_resource_sets preserves User > Project > Extension and emits collision.
    let mut target = ResourceSet::default();
    target.custom.insert(
        "persona".to_string(),
        vec![custom_entry("persona", "item", ResourceSource::User, "u")],
    );
    let mut incoming = ResourceSet::default();
    incoming.custom.insert(
        "persona".to_string(),
        vec![custom_entry(
            "persona",
            "item",
            ResourceSource::Extension,
            "e",
        )],
    );
    merge_resource_sets(&mut target, &incoming);
    assert_eq!(
        target
            .custom_resource("persona", "item")
            .unwrap()
            .path
            .to_string_lossy(),
        "u"
    );
    assert!(target.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::Collision
            && d.kind == Some(ResKind::Custom)
            && d.name.as_deref() == Some("persona:item")
    }));
}

struct StaticThemeHook {
    payload: serde_json::Value,
}

#[async_trait::async_trait]
impl AbiResourceDiscoveryHook for StaticThemeHook {
    async fn discover(
        &self,
        _context: serde_json::Value,
        _scope: &AbiExecutionScope,
    ) -> Result<serde_json::Value, loom_core::LoomError> {
        Ok(self.payload.clone())
    }
}

#[tokio::test]
async fn resource_discovery_hook_enforces_shared_theme_count_and_json_size_bounds() {
    let mut contribution = ExtensionContribution::new(
        "ext-hook-bounds",
        ExtensionOrigin::extension("ext-hook-bounds"),
    );
    for i in 0..2 {
        contribution.resources.push(ResourceContribution {
            kind: ResourceKind::Theme,
            name: format!("static-{i}"),
            path: None,
            content: None,
            metadata: json!({"accent": "#112233"}),
        });
    }
    let mut hook_themes = vec![json!({
        "name": "oversized-hook-theme",
        "data": {"blob": "x".repeat(MAX_EXTENSION_RESOURCE_JSON_BYTES)},
    })];
    for i in 0..MAX_EXTENSION_THEMES {
        hook_themes.push(json!({
            "name": format!("hook-theme-{i:03}"),
            "data": {"accent": "#445566"},
        }));
    }
    contribution
        .resource_discovery_hooks
        .push(Arc::new(StaticThemeHook {
            payload: json!({"themes": hook_themes}),
        }));

    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };
    let context = ResourceDiscoveryContext {
        workspace: PathBuf::from("/workspace"),
        config_dir: PathBuf::from("/config"),
        project_trusted: true,
    };
    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default()
            .with_discovery_context(context)
            .with_extension_grants(all_resource_grants("ext-hook-bounds")),
    )
    .await;

    assert_eq!(merged.themes.len(), MAX_EXTENSION_THEMES);
    assert!(merged.theme("static-0").is_some());
    assert!(merged.theme("static-1").is_some());
    assert!(merged.theme("oversized-hook-theme").is_none());
    assert!(merged.theme("hook-theme-061").is_some());
    assert!(merged.theme("hook-theme-062").is_none());
    assert!(merged.diagnostics.iter().any(|d| {
        d.severity == ResourceDiagnosticSeverity::Warning
            && d.kind == Some(ResKind::Theme)
            && d.name.as_deref() == Some("oversized-hook-theme")
            && d.message.contains("exceeds maximum JSON size")
    }));
    assert!(merged.diagnostics.iter().any(|d| {
        d.severity == ResourceDiagnosticSeverity::Warning
            && d.kind == Some(ResKind::Theme)
            && d.name.as_deref() == Some("hook-theme-062")
            && d.message.contains("exceeded maximum")
    }));
}

#[tokio::test]
async fn custom_kind_whitespace_is_trimmed_for_storage_and_lookup() {
    let mut contribution =
        ExtensionContribution::new("ext-trim", ExtensionOrigin::extension("ext-trim"));
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Custom(" persona ".to_string()),
        name: "advisor".to_string(),
        path: None,
        content: Some("Direct".to_string()),
        metadata: json!({"role": "reviewer"}),
    });
    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };

    let merged = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(all_resource_grants("ext-trim")),
    )
    .await;

    let item = merged
        .custom_resource("persona", "advisor")
        .expect("trimmed kind should be searchable by 'persona'");
    assert_eq!(item.kind, "persona");
    assert!(merged.custom_resources(" persona ").is_empty());
}
