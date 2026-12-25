//! Pure Lua extension discovery emitting [`loom_ext::abi::ExtensionLoadSpec`]
//! entries for composite hosts.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, ExtensionLoadError, ExtensionLoadSpec, ExtensionOrigin,
    parse_abi_manifest_toml, topological_abi_extension_order, validate_config,
};
use loom_layout::WorkspaceLayout;
use serde_json::{Map, Value};

const RUNTIME_KIND: &str = "lua";

/// Result of discovering Lua scripts and package directories.
#[derive(Debug, Default)]
pub struct LuaDiscoveryResult {
    pub specs: Vec<ExtensionLoadSpec>,
    pub load_errors: Vec<ExtensionLoadError>,
}

/// Discovers loose `*.lua` scripts and package directories containing
/// `manifest.toml` under `layout`'s extension directories (matching
/// `extension_dirs` ordering) plus any explicit `package_dirs`.
///
/// Symbolic links are skipped. Host-owned `enabled` flags are stripped from
/// `extension_configs`; extensions with `enabled = false` are omitted.
/// Manifest `config_schema` / `config_schema_path` are validated before
/// returning a spec.
pub fn discover_lua_specs(
    layout: &WorkspaceLayout,
    workspace_trusted: bool,
    script_dirs_override: Option<&[PathBuf]>,
    package_dirs: &[PathBuf],
    host_capabilities: &[String],
    extension_configs: &BTreeMap<String, Value>,
) -> LuaDiscoveryResult {
    discover_lua_specs_with_satisfied_deps(
        layout,
        workspace_trusted,
        script_dirs_override,
        package_dirs,
        host_capabilities,
        extension_configs,
        &[],
    )
}

/// Like [`discover_lua_specs`], treating `satisfied_dependencies` (for example
/// accepted pure resource packages discovered by the host package layer) as
/// already satisfied when topologically ordering Lua extension `depends_on`
/// declarations.
pub fn discover_lua_specs_with_satisfied_deps(
    layout: &WorkspaceLayout,
    workspace_trusted: bool,
    script_dirs_override: Option<&[PathBuf]>,
    package_dirs: &[PathBuf],
    host_capabilities: &[String],
    extension_configs: &BTreeMap<String, Value>,
    satisfied_dependencies: &[String],
) -> LuaDiscoveryResult {
    let default_dirs = crate::extension_dirs(layout, workspace_trusted);
    let script_dirs: &[PathBuf] = script_dirs_override.unwrap_or(&default_dirs);
    discover_lua_specs_in_dirs_with_satisfied_deps(
        script_dirs,
        package_dirs,
        host_capabilities,
        extension_configs,
        satisfied_dependencies,
    )
}

/// Low-level directory-based discovery used by [`discover_lua_specs`] and tests.
pub fn discover_lua_specs_in_dirs(
    script_dirs: &[PathBuf],
    package_dirs: &[PathBuf],
    host_capabilities: &[String],
    extension_configs: &BTreeMap<String, Value>,
) -> LuaDiscoveryResult {
    discover_lua_specs_in_dirs_with_satisfied_deps(
        script_dirs,
        package_dirs,
        host_capabilities,
        extension_configs,
        &[],
    )
}

/// Low-level directory-based discovery accepting externally satisfied
/// dependency names (such as pure resource packages already accepted by the
/// host package layer).
pub fn discover_lua_specs_in_dirs_with_satisfied_deps(
    script_dirs: &[PathBuf],
    package_dirs: &[PathBuf],
    host_capabilities: &[String],
    extension_configs: &BTreeMap<String, Value>,
    satisfied_dependencies: &[String],
) -> LuaDiscoveryResult {
    let mut specs = Vec::new();
    let mut load_errors = Vec::new();
    let mut used_ids = HashSet::new();
    let mut satisfied_deps: HashSet<String> = satisfied_dependencies.iter().cloned().collect();

    for dir in script_dirs {
        let Ok(root_meta) = std::fs::symlink_metadata(dir) else {
            continue;
        };
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut scripts = Vec::new();
        let mut packages = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str());
            if meta.is_file() && name.is_some_and(|n| n.ends_with(".lua")) {
                scripts.push(path);
            } else if meta.is_dir() && path.join("manifest.toml").is_file() {
                packages.push(path);
            }
        }
        scripts.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for path in scripts {
            match plan_loose_script(&path, host_capabilities, extension_configs) {
                Ok(Some(mut spec)) => {
                    spec.id = unique_id(std::mem::take(&mut spec.id), &mut used_ids);
                    spec.manifest.id = spec.id.clone();
                    specs.push(spec);
                }
                Ok(None) => {}
                Err(error) => load_errors.push(error),
            }
        }
        packages.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for pkg_dir in packages {
            match plan_package(&pkg_dir, extension_configs) {
                Ok(PlannedPackage::Spec(mut spec)) => {
                    spec.id = unique_id(std::mem::take(&mut spec.id), &mut used_ids);
                    spec.manifest.id = spec.id.clone();
                    specs.push(*spec);
                }
                Ok(PlannedPackage::ResourceOnly(name)) => {
                    satisfied_deps.insert(name);
                }
                Ok(PlannedPackage::Disabled) => {}
                Err(error) => load_errors.push(error),
            }
        }
    }

    for pkg_dir in package_dirs {
        match plan_package(pkg_dir, extension_configs) {
            Ok(PlannedPackage::Spec(mut spec)) => {
                spec.id = unique_id(std::mem::take(&mut spec.id), &mut used_ids);
                spec.manifest.id = spec.id.clone();
                specs.push(*spec);
            }
            Ok(PlannedPackage::ResourceOnly(name)) => {
                satisfied_deps.insert(name);
            }
            Ok(PlannedPackage::Disabled) => {}
            Err(error) => load_errors.push(error),
        }
    }

    let has_order_metadata = specs
        .iter()
        .any(|s| !s.manifest.depends_on.is_empty() || s.manifest.order.is_some());
    if has_order_metadata {
        let manifests: Vec<(String, AbiManifest)> = specs
            .iter()
            .map(|s| {
                let mut manifest = s.manifest.clone();
                if !satisfied_deps.is_empty() {
                    manifest
                        .depends_on
                        .retain(|dep| !satisfied_deps.contains(&dep.name));
                }
                (s.id.clone(), manifest)
            })
            .collect();
        match topological_abi_extension_order(&manifests) {
            Ok(ordered) => {
                let mut by_id: BTreeMap<String, ExtensionLoadSpec> =
                    specs.into_iter().map(|s| (s.id.clone(), s)).collect();
                specs = ordered
                    .into_iter()
                    .filter_map(|id| by_id.remove(&id))
                    .collect();
            }
            Err(err) => {
                for spec in specs.drain(..) {
                    load_errors.push(ExtensionLoadError::new(
                        spec.id,
                        RUNTIME_KIND,
                        err.message.clone(),
                    ));
                }
            }
        }
    }

    LuaDiscoveryResult { specs, load_errors }
}

enum PlannedPackage {
    Spec(Box<ExtensionLoadSpec>),
    ResourceOnly(String),
    Disabled,
}

fn unique_id(base: String, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn loose_script_name(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("script");
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "script".to_string()
    } else {
        sanitized
    }
}

fn plan_loose_script(
    path: &Path,
    host_capabilities: &[String],
    extension_configs: &BTreeMap<String, Value>,
) -> Result<Option<ExtensionLoadSpec>, ExtensionLoadError> {
    let name = loose_script_name(path);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("script.lua")
        .to_string();
    let Some(config) = clean_and_validate_config(&name, None, extension_configs)
        .map_err(|msg| ExtensionLoadError::new(&name, RUNTIME_KIND, msg))?
    else {
        return Ok(None);
    };
    let matrix = super::lua_support_matrix();
    let requires = host_capabilities
        .iter()
        .filter(|cap| matrix.check_capability(cap).is_ok())
        .cloned()
        .collect();
    let manifest = AbiManifest {
        id: name.clone(),
        name: name.clone(),
        version: "0.0.0".to_string(),
        api_version: ABI_API_VERSION,
        runtime: Some(RUNTIME_KIND.to_string()),
        runtime_config: Value::Object(Map::new()),
        entry: Some(file_name),
        requires,
        ..AbiManifest::default()
    };
    Ok(Some(ExtensionLoadSpec {
        id: name.clone(),
        origin: ExtensionOrigin::extension(&name),
        manifest,
        root_dir: path.parent().map(Path::to_path_buf),
        config,
        consented_capabilities: None,
    }))
}

fn plan_package(
    package_dir: &Path,
    extension_configs: &BTreeMap<String, Value>,
) -> Result<PlannedPackage, ExtensionLoadError> {
    let fallback_id = package_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("package")
        .to_string();
    let dir_meta = std::fs::symlink_metadata(package_dir).map_err(|e| {
        ExtensionLoadError::new(
            &fallback_id,
            RUNTIME_KIND,
            format!("failed to read package directory: {e}"),
        )
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(ExtensionLoadError::new(
            &fallback_id,
            RUNTIME_KIND,
            "invalid package directory: must be a non-symlink directory",
        ));
    }
    let manifest_path = package_dir.join("manifest.toml");
    let manifest_meta = std::fs::symlink_metadata(&manifest_path).map_err(|e| {
        ExtensionLoadError::new(
            &fallback_id,
            RUNTIME_KIND,
            format!("failed to read manifest: {e}"),
        )
    })?;
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() {
        return Err(ExtensionLoadError::new(
            &fallback_id,
            RUNTIME_KIND,
            "invalid manifest: manifest.toml must be a regular non-symlink file",
        ));
    }
    let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
        ExtensionLoadError::new(
            &fallback_id,
            RUNTIME_KIND,
            format!("failed to read manifest: {e}"),
        )
    })?;
    let manifest = parse_abi_manifest_toml(&raw)
        .map_err(|e| ExtensionLoadError::new(&fallback_id, RUNTIME_KIND, e.message))?;
    let ext_id = manifest.name.clone();
    if let Some(runtime) = manifest.runtime.as_deref()
        && runtime != RUNTIME_KIND
    {
        return Err(ExtensionLoadError::new(
            &ext_id,
            RUNTIME_KIND,
            format!("unsupported package runtime `{runtime}`: only `lua` is supported"),
        ));
    }
    if loom_packages::is_resource_only_package(&manifest, package_dir) {
        return Ok(PlannedPackage::ResourceOnly(ext_id));
    }
    let entry_rel = manifest.entry.as_deref().unwrap_or("main.lua");
    let entry_path = resolve_relative_non_symlink(package_dir, entry_rel, "entry")
        .map_err(|msg| ExtensionLoadError::new(&ext_id, RUNTIME_KIND, msg))?;
    if let Some(expected_sha) = &manifest.sha256 {
        let actual = sha256_file_hex(&entry_path)
            .map_err(|msg| ExtensionLoadError::new(&ext_id, RUNTIME_KIND, msg))?;
        if !actual.eq_ignore_ascii_case(expected_sha) {
            return Err(ExtensionLoadError::new(
                &ext_id,
                RUNTIME_KIND,
                format!(
                    "entry `{entry_rel}` sha256 mismatch: manifest declares {}, computed {actual}",
                    expected_sha.to_ascii_lowercase()
                ),
            ));
        }
    }
    let schema = load_schema(package_dir, &manifest)
        .map_err(|msg| ExtensionLoadError::new(&ext_id, RUNTIME_KIND, msg))?;
    let Some(config) = clean_and_validate_config(&ext_id, schema.as_ref(), extension_configs)
        .map_err(|msg| ExtensionLoadError::new(&ext_id, RUNTIME_KIND, msg))?
    else {
        return Ok(PlannedPackage::Disabled);
    };
    Ok(PlannedPackage::Spec(Box::new(ExtensionLoadSpec {
        id: ext_id.clone(),
        origin: ExtensionOrigin::extension(&ext_id),
        manifest,
        root_dir: Some(package_dir.to_path_buf()),
        config,
        consented_capabilities: None,
    })))
}

fn clean_and_validate_config(
    name: &str,
    schema: Option<&Value>,
    configs: &BTreeMap<String, Value>,
) -> Result<Option<Value>, String> {
    let raw = configs.get(name).cloned().unwrap_or(Value::Null);
    let cleaned = match raw {
        Value::Null => Value::Object(Map::new()),
        Value::Object(mut map) => {
            if let Some(enabled) = map.remove("enabled") {
                match enabled.as_bool() {
                    Some(true) => {}
                    Some(false) => return Ok(None),
                    None => {
                        return Err(
                            "invalid extension config: `enabled` must be a boolean".to_string()
                        );
                    }
                }
            }
            Value::Object(map)
        }
        other => {
            return Err(validate_config(None, &other)
                .err()
                .map(|e| e.message)
                .unwrap_or_else(|| {
                    "invalid extension config: config must be a JSON object".to_string()
                }));
        }
    };
    validate_config(schema, &cleaned).map_err(|e| e.message)?;
    Ok(Some(cleaned))
}

fn load_schema(package_dir: &Path, manifest: &AbiManifest) -> Result<Option<Value>, String> {
    if let Some(inline) = &manifest.config_schema {
        return Ok(Some(inline.clone()));
    }
    let Some(rel) = manifest.config_schema_path.as_deref() else {
        return Ok(None);
    };
    let path = resolve_relative_non_symlink(package_dir, rel, "config schema")?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read config schema `{rel}`: {e}"))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("invalid config schema `{rel}`: {e}"))
}

fn resolve_relative_non_symlink(root: &Path, rel: &str, label: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err(format!("invalid {label} path: must not be empty"));
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!("invalid {label} path: `{rel}` must be relative"));
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid {label} path: `{rel}` must not escape package directory"
                ));
            }
        }
    }
    let full = root.join(rel_path);
    let meta = std::fs::symlink_metadata(&full)
        .map_err(|e| format!("missing {label} file `{}`: {e}", full.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "invalid {label} path: `{rel}` must not be a symbolic link"
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "invalid {label} path: `{rel}` is not a regular file"
        ));
    }
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|e| format!("invalid package dir `{}`: {e}", root.display()))?;
    let canonical_full = std::fs::canonicalize(&full)
        .map_err(|e| format!("failed to resolve {label} path `{}`: {e}", full.display()))?;
    if !canonical_full.starts_with(&canonical_root) {
        return Err(format!(
            "invalid {label} path: `{rel}` escapes package directory"
        ));
    }
    Ok(canonical_full)
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("failed to read entry `{}`: {e}", path.display()))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to read entry `{}`: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let digest = ctx.finish();
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in digest.as_ref() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}
