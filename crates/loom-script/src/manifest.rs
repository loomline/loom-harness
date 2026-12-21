//! Extension package discovery and manifest validation.
//!
//! Packages are immediate subdirectories of an extension directory containing a
//! `manifest.toml`; loose top-level `*.lua` files are user-trusted single-file
//! extensions whose synthesized manifest name sanitizes disallowed filename
//! characters to `_`. Validation uses `loom_ext` manifest parsing, API-version range
//! checks, and fail-closed capability checks. Invalid entries and unsatisfied
//! requirements become load errors instead of failing the whole load.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use loom_ext::{
    CapabilityGrant, EXTENSION_API_VERSION, ExtensionManifest, HostCapabilities,
    parse_manifest_toml, validate_config,
};
use serde_json::{Map, Value};

use crate::ExtensionError;

pub(crate) struct PlannedExtension {
    pub(crate) id: String,
    pub(crate) manifest: ExtensionManifest,
    pub(crate) entry_path: PathBuf,
    pub(crate) package_dir: PathBuf,
    pub(crate) manifest_path: Option<PathBuf>,
    pub(crate) source: String,
    pub(crate) config: Value,
}

impl PlannedExtension {
    fn config_source(&self) -> &Path {
        self.manifest_path
            .as_deref()
            .unwrap_or(self.entry_path.as_path())
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum LoadPlanItem {
    Extension(PlannedExtension),
    Error(ExtensionError),
}

fn manifest_error(source: &Path, message: impl Into<String>) -> ExtensionError {
    ExtensionError {
        source: source.to_string_lossy().into_owned(),
        message: message.into(),
    }
}

fn unique_id(base: String, source: &Path, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut candidate = format!("{}@{}", base, source.display());
    let mut suffix = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!("{}@{}#{suffix}", base, source.display());
        suffix += 1;
    }
    candidate
}

fn resolve_entry_path(package_dir: &Path, entry: &str) -> Result<PathBuf, String> {
    if entry.is_empty() {
        return Err("invalid entry path: entry must not be empty".to_string());
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        return Err(format!("invalid entry path: `{entry}` must be relative"));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "invalid entry path: `{entry}` must not contain `..`"
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid entry path: `{entry}` must be relative"));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(format!(
            "invalid entry path: `{entry}` does not name a file"
        ));
    }
    let resolved = package_dir.join(&relative);
    if !resolved.starts_with(package_dir) {
        return Err(format!(
            "invalid entry path: `{entry}` escapes the package directory"
        ));
    }
    Ok(resolved)
}

fn resolve_schema_path(package_dir: &Path, schema: &str) -> Result<PathBuf, String> {
    if schema.is_empty() {
        return Err("invalid config schema path: path must not be empty".to_string());
    }
    let path = Path::new(schema);
    if path.is_absolute() {
        return Err(format!(
            "invalid config schema path: `{schema}` must be relative"
        ));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "invalid config schema path: `{schema}` must not contain `..`"
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid config schema path: `{schema}` must be relative"
                ));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(format!(
            "invalid config schema path: `{schema}` does not name a file"
        ));
    }
    let resolved = package_dir.join(&relative);
    if !resolved.starts_with(package_dir) {
        return Err(format!(
            "invalid config schema path: `{schema}` escapes the package directory"
        ));
    }
    Ok(resolved)
}

fn load_config_schema(
    package_dir: &Path,
    manifest: &ExtensionManifest,
) -> Result<Option<Value>, String> {
    let Some(schema_ref) = manifest.config_schema.as_deref() else {
        return Ok(None);
    };
    let schema_path = resolve_schema_path(package_dir, schema_ref)?;
    let meta = std::fs::symlink_metadata(&schema_path).map_err(|_| {
        format!(
            "invalid config schema `{schema_ref}`: file not found at {}",
            schema_path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "invalid config schema `{schema_ref}`: must not be a symbolic link"
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "invalid config schema `{schema_ref}`: not a regular file"
        ));
    }
    let canonical_package = std::fs::canonicalize(package_dir)
        .map_err(|e| format!("invalid config schema `{schema_ref}`: {e}"))?;
    let canonical_schema = std::fs::canonicalize(&schema_path)
        .map_err(|e| format!("invalid config schema `{schema_ref}`: {e}"))?;
    if !canonical_schema.starts_with(&canonical_package) {
        return Err(format!(
            "invalid config schema `{schema_ref}`: escapes the package directory"
        ));
    }
    let text = std::fs::read_to_string(&schema_path)
        .map_err(|e| format!("failed to read config schema `{schema_ref}`: {e}"))?;
    serde_json::from_str::<Value>(&text)
        .map(Some)
        .map_err(|e| format!("invalid config schema `{schema_ref}`: {e}"))
}

/// Validates one extension's raw config, stripping the host-owned `enabled`
/// flag. Returns `Ok(None)` when the extension is disabled.
fn apply_extension_config(
    planned: &mut PlannedExtension,
    configs: &BTreeMap<String, Value>,
) -> Result<(), ConfigOutcome> {
    let source = planned.config_source().to_path_buf();
    let error = |message: String| ConfigOutcome::Error(manifest_error(&source, message));
    let raw = configs
        .get(&planned.manifest.name)
        .cloned()
        .unwrap_or(Value::Null);
    let cleaned = match raw {
        Value::Null => Value::Object(Map::new()),
        Value::Object(mut map) => {
            if let Some(enabled) = map.remove("enabled") {
                match enabled.as_bool() {
                    Some(true) => {}
                    Some(false) => return Err(ConfigOutcome::Disabled),
                    None => {
                        return Err(error(
                            "invalid extension config: `enabled` must be a boolean".to_string(),
                        ));
                    }
                }
            }
            Value::Object(map)
        }
        other => {
            return Err(error(
                validate_config(None, &other)
                    .err()
                    .map(|e| e.message)
                    .unwrap_or_else(|| {
                        "invalid extension config: config must be a JSON object".to_string()
                    }),
            ));
        }
    };
    if planned.manifest.config_schema.is_some() {
        let schema = match load_config_schema(&planned.package_dir, &planned.manifest) {
            Ok(schema) => schema,
            Err(message) => return Err(error(message)),
        };
        if let Err(e) = validate_config(schema.as_ref(), &cleaned) {
            return Err(error(e.message));
        }
    } else if let Err(e) = validate_config(None, &cleaned) {
        return Err(error(e.message));
    }
    planned.config = cleaned;
    Ok(())
}

enum ConfigOutcome {
    Error(ExtensionError),
    Disabled,
}

/// A config value suitable for `loom_ext::ExtensionHost::with_extension_configs`:
/// host-owned `enabled` is stripped, disabled or malformed entries are omitted,
/// and absent configs stay absent (the context then exposes an empty object).
pub(crate) fn cleaned_extension_configs(
    configs: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut cleaned = BTreeMap::new();
    for (name, raw) in configs {
        let Some(cleaned_value) = preclean_config(raw) else {
            continue;
        };
        cleaned.insert(name.clone(), cleaned_value);
    }
    cleaned
}

fn preclean_config(raw: &Value) -> Option<Value> {
    match raw {
        Value::Object(map) => {
            if let Some(enabled) = map.get("enabled")
                && !enabled.as_bool()?
            {
                return None;
            }
            let mut out = map.clone();
            out.remove("enabled");
            Some(Value::Object(out))
        }
        _ => None,
    }
}

fn load_package(
    package_dir: &Path,
    host_capabilities: &HostCapabilities,
) -> Result<PlannedExtension, ExtensionError> {
    let dir_meta = std::fs::symlink_metadata(package_dir).map_err(|e| {
        manifest_error(
            package_dir,
            format!("failed to read package directory: {e}"),
        )
    })?;
    if dir_meta.file_type().is_symlink() {
        return Err(manifest_error(
            package_dir,
            "invalid package directory: must not be a symbolic link",
        ));
    }
    if !dir_meta.is_dir() {
        return Err(manifest_error(
            package_dir,
            "invalid package directory: not a directory",
        ));
    }
    let manifest_path = package_dir.join("manifest.toml");
    let manifest_meta = std::fs::symlink_metadata(&manifest_path)
        .map_err(|e| manifest_error(&manifest_path, format!("failed to read manifest: {e}")))?;
    if manifest_meta.file_type().is_symlink() {
        return Err(manifest_error(
            &manifest_path,
            "invalid manifest: manifest.toml must not be a symbolic link",
        ));
    }
    if !manifest_meta.is_file() {
        return Err(manifest_error(
            &manifest_path,
            "failed to read manifest: manifest.toml is not a regular file",
        ));
    }
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| manifest_error(&manifest_path, format!("failed to read manifest: {e}")))?;
    let manifest =
        parse_manifest_toml(&text).map_err(|e| manifest_error(&manifest_path, e.message))?;
    manifest
        .check_api_version(EXTENSION_API_VERSION)
        .map_err(|e| manifest_error(&manifest_path, e.message))?;
    CapabilityGrant::from_requirements(
        manifest.requires.iter().map(String::as_str),
        host_capabilities,
    )
    .map_err(|e| manifest_error(&manifest_path, e.message))?;
    // The Lua loader must never parse or execute an entry for another runtime.
    match manifest.runtime.as_deref() {
        None | Some("lua") => {}
        Some(runtime) => {
            return Err(manifest_error(
                &manifest_path,
                format!("unsupported package runtime `{runtime}`: only `lua` is supported"),
            ));
        }
    }

    let entry_path = resolve_entry_path(package_dir, &manifest.entry)
        .map_err(|message| manifest_error(&manifest_path, message))?;
    let meta = std::fs::symlink_metadata(&entry_path).map_err(|_| {
        manifest_error(
            &entry_path,
            format!("missing entry script: {}", entry_path.display()),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(manifest_error(
            &manifest_path,
            format!(
                "invalid entry path: `{}` must not be a symbolic link",
                manifest.entry
            ),
        ));
    }
    if !meta.is_file() {
        return Err(manifest_error(
            &entry_path,
            format!("missing entry script: {}", entry_path.display()),
        ));
    }
    if let Some(expected) = &manifest.sha256 {
        let actual = sha256_file_hex(&entry_path)
            .map_err(|message| manifest_error(&manifest_path, message))?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(manifest_error(
                &manifest_path,
                format!(
                    "package `{}` entry `{}` sha256 mismatch: manifest declares {}, computed {actual}",
                    manifest.name,
                    manifest.entry,
                    expected.to_ascii_lowercase()
                ),
            ));
        }
    }
    let canonical_package = std::fs::canonicalize(package_dir)
        .map_err(|e| manifest_error(&manifest_path, format!("invalid package dir: {e}")))?;
    let canonical_entry = std::fs::canonicalize(&entry_path)
        .map_err(|e| manifest_error(&entry_path, format!("failed to resolve entry path: {e}")))?;
    if !canonical_entry.starts_with(&canonical_package) {
        return Err(manifest_error(
            &manifest_path,
            format!(
                "invalid entry path: `{}` escapes the package directory",
                manifest.entry
            ),
        ));
    }
    let source = entry_path.to_string_lossy().into_owned();
    Ok(PlannedExtension {
        id: manifest.name.clone(),
        manifest,
        entry_path,
        package_dir: package_dir.to_path_buf(),
        manifest_path: Some(manifest_path),
        source,
        config: Value::Object(Map::new()),
    })
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("failed to read entry script `{}`: {error}", path.display()))?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            format!("failed to read entry script `{}`: {error}", path.display())
        })?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    let digest = context.finish();
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in digest.as_ref() {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn loose_script_name(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|stem| stem.to_str())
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

fn loose_script(
    path: &Path,
    host_capabilities: &HostCapabilities,
) -> Result<PlannedExtension, ExtensionError> {
    let name = loose_script_name(path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("script.lua");
    // Loose scripts are user-trusted: they receive every capability the host
    // supports without writing a manifest.
    let manifest = ExtensionManifest {
        name: name.clone(),
        version: "0.0.0".to_string(),
        api_version: Some(EXTENSION_API_VERSION.to_string()),
        entry: file_name.to_string(),
        runtime: Some("lua".to_string()),
        requires: host_capabilities.tokens().as_slice().to_vec(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    };
    manifest
        .validate()
        .map_err(|e| manifest_error(path, e.message))?;
    manifest
        .check_api_version(EXTENSION_API_VERSION)
        .map_err(|e| manifest_error(path, e.message))?;
    Ok(PlannedExtension {
        id: name,
        manifest,
        entry_path: path.to_path_buf(),
        package_dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
        manifest_path: None,
        source: path.to_string_lossy().into_owned(),
        config: Value::Object(Map::new()),
    })
}

/// Builds the ordered load plan: per extension directory, top-level `*.lua`
/// files first (sorted by file name), then packages (sorted by directory name).
/// Explicit package directories load last in the order given, so installed
/// packages override loose scripts and project packages override user packages.
pub(crate) fn discover(
    script_dirs: &[PathBuf],
    package_dirs: &[PathBuf],
    host_capabilities: &HostCapabilities,
    extension_configs: &BTreeMap<String, Value>,
) -> Vec<LoadPlanItem> {
    let mut plan = Vec::new();
    let mut used_ids = HashSet::new();
    for dir in script_dirs {
        // Discovery and fingerprinting must agree: a symlinked root is never
        // followed, so edits behind it cannot silently reload code.
        let Ok(root_meta) = std::fs::symlink_metadata(dir) else {
            continue;
        };
        if root_meta.file_type().is_symlink() {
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
            let name = path.file_name().and_then(|name| name.to_str());
            if meta.is_file() && name.is_some_and(|name| name.ends_with(".lua")) {
                scripts.push(path);
            } else if meta.is_dir() && path.join("manifest.toml").is_file() {
                packages.push(path);
            }
        }
        scripts.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for path in scripts {
            match loose_script(&path, host_capabilities) {
                Ok(mut planned) => match apply_extension_config(&mut planned, extension_configs) {
                    Ok(()) => {
                        planned.id =
                            unique_id(std::mem::take(&mut planned.id), &path, &mut used_ids);
                        plan.push(LoadPlanItem::Extension(planned));
                    }
                    Err(ConfigOutcome::Disabled) => {}
                    Err(ConfigOutcome::Error(error)) => plan.push(LoadPlanItem::Error(error)),
                },
                Err(error) => plan.push(LoadPlanItem::Error(error)),
            }
        }
        packages.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for package_dir in packages {
            match load_package(&package_dir, host_capabilities) {
                Ok(mut planned) => match apply_extension_config(&mut planned, extension_configs) {
                    Ok(()) => {
                        planned.id =
                            unique_id(std::mem::take(&mut planned.id), &package_dir, &mut used_ids);
                        plan.push(LoadPlanItem::Extension(planned));
                    }
                    Err(ConfigOutcome::Disabled) => {}
                    Err(ConfigOutcome::Error(error)) => plan.push(LoadPlanItem::Error(error)),
                },
                Err(error) => plan.push(LoadPlanItem::Error(error)),
            }
        }
    }
    for package_dir in package_dirs {
        match load_package(package_dir, host_capabilities) {
            Ok(mut planned) => match apply_extension_config(&mut planned, extension_configs) {
                Ok(()) => {
                    planned.id =
                        unique_id(std::mem::take(&mut planned.id), package_dir, &mut used_ids);
                    plan.push(LoadPlanItem::Extension(planned));
                }
                Err(ConfigOutcome::Disabled) => {}
                Err(ConfigOutcome::Error(error)) => plan.push(LoadPlanItem::Error(error)),
            },
            Err(error) => plan.push(LoadPlanItem::Error(error)),
        }
    }
    apply_dependency_order(plan)
}

struct OrderNode {
    planned: PlannedExtension,
    seq: usize,
    order: i64,
}

/// Applies manifest `depends_on` and `order` metadata to a discovery plan while
/// keeping the existing sequence as the tie-breaker for extensions with equal
/// priority. Plans with no dependency or order metadata are returned untouched
/// so precedence between loose scripts, packages, and explicit package dirs is
/// preserved. Missing dependencies, ambiguous dependency names, and cycles fail
/// closed by converting the affected extensions into load errors.
fn apply_dependency_order(plan: Vec<LoadPlanItem>) -> Vec<LoadPlanItem> {
    let has_metadata = plan.iter().any(|item| match item {
        LoadPlanItem::Extension(planned) => {
            !planned.manifest.depends_on.is_empty() || planned.manifest.order.is_some()
        }
        LoadPlanItem::Error(_) => false,
    });
    if !has_metadata {
        return plan;
    }

    let mut errors = Vec::new();
    let mut nodes: Vec<OrderNode> = Vec::new();
    for item in plan {
        match item {
            LoadPlanItem::Error(error) => errors.push(LoadPlanItem::Error(error)),
            LoadPlanItem::Extension(planned) => {
                let order = planned.manifest.order.unwrap_or(0);
                let seq = nodes.len();
                nodes.push(OrderNode {
                    planned,
                    seq,
                    order,
                });
            }
        }
    }

    let mut name_map: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        name_map
            .entry(node.planned.manifest.name.clone())
            .or_default()
            .push(index);
    }

    let mut invalid: Vec<Option<ExtensionError>> = vec![None; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        for dep in &node.planned.manifest.depends_on {
            match name_map.get(dep).map(Vec::as_slice) {
                None => {
                    invalid[index] = Some(manifest_error(
                        node.planned.config_source(),
                        format!(
                            "extension `{}` has missing dependency `{dep}`",
                            node.planned.manifest.name
                        ),
                    ));
                }
                Some([_]) => {}
                Some(many) => {
                    invalid[index] = Some(manifest_error(
                        node.planned.config_source(),
                        format!(
                            "extension `{}` has ambiguous dependency `{dep}`: {} extensions share that name",
                            node.planned.manifest.name,
                            many.len()
                        ),
                    ));
                }
            }
        }
    }

    // Dependents of invalid or already-excluded extensions fail closed too.
    loop {
        let mut changed = false;
        for index in 0..nodes.len() {
            if invalid[index].is_some() {
                continue;
            }
            for dep in &nodes[index].planned.manifest.depends_on {
                let Some(targets) = name_map.get(dep) else {
                    continue;
                };
                if targets.len() == 1 && invalid[targets[0]].is_some() {
                    let node = &nodes[index];
                    invalid[index] = Some(manifest_error(
                        node.planned.config_source(),
                        format!(
                            "extension `{}` has missing dependency `{dep}`: dependency failed to load",
                            node.planned.manifest.name
                        ),
                    ));
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut indegree = vec![0usize; nodes.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for index in 0..nodes.len() {
        if invalid[index].is_some() {
            continue;
        }
        let mut edges: Vec<usize> = Vec::new();
        for dep in &nodes[index].planned.manifest.depends_on {
            let Some(target) = name_map
                .get(dep)
                .and_then(|indices| indices.first().copied())
            else {
                continue;
            };
            if edges.contains(&target) {
                continue;
            }
            edges.push(target);
            indegree[index] += 1;
            dependents[target].push(index);
        }
    }

    let mut ready: BinaryHeap<Reverse<(i64, usize, usize)>> = BinaryHeap::new();
    for index in 0..nodes.len() {
        if invalid[index].is_none() && indegree[index] == 0 {
            ready.push(Reverse((nodes[index].order, nodes[index].seq, index)));
        }
    }
    let mut ordered = Vec::new();
    while let Some(Reverse((_, _, index))) = ready.pop() {
        ordered.push(index);
        for &dependent in &dependents[index] {
            if invalid[dependent].is_some() {
                continue;
            }
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.push(Reverse((
                    nodes[dependent].order,
                    nodes[dependent].seq,
                    dependent,
                )));
            }
        }
    }

    let mut in_order = vec![false; nodes.len()];
    for &index in &ordered {
        in_order[index] = true;
    }
    for index in 0..nodes.len() {
        if invalid[index].is_some() || in_order[index] {
            continue;
        }
        let node = &nodes[index];
        invalid[index] = Some(manifest_error(
            node.planned.config_source(),
            format!(
                "extension `{}` has a dependency cycle",
                node.planned.manifest.name
            ),
        ));
    }

    for error in invalid.into_iter().flatten() {
        errors.push(LoadPlanItem::Error(error));
    }
    let mut slots: Vec<Option<PlannedExtension>> =
        nodes.into_iter().map(|node| Some(node.planned)).collect();
    for index in ordered {
        if let Some(planned) = slots[index].take() {
            errors.push(LoadPlanItem::Extension(planned));
        }
    }
    errors
}

fn collect_fingerprint_files(dir: &Path, out: &mut Vec<PathBuf>, visited: &mut HashSet<PathBuf>) {
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Never follow links while walking; a directory link could escape
            // the extension root or form a cycle.
            continue;
        }
        if meta.is_dir() {
            collect_fingerprint_files(&path, out, visited);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

/// Every regular file under the script and explicit package directories,
/// sorted by path per directory, so script, manifest, and resource edits
/// trigger reloads. Symbolic links are never followed, including roots.
pub(crate) fn fingerprint_files(script_dirs: &[PathBuf], package_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let roots = script_dirs
        .iter()
        .cloned()
        .chain(package_dirs.iter().cloned());
    for dir in roots {
        if let Ok(meta) = std::fs::symlink_metadata(&dir)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        let mut in_dir = Vec::new();
        let mut visited = HashSet::new();
        collect_fingerprint_files(&dir, &mut in_dir, &mut visited);
        in_dir.sort();
        files.extend(in_dir);
    }
    files
}
