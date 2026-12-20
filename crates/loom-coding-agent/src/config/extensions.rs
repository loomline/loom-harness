//! `[extensions]` config parsing, layering, and runtime settings.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

pub use loom_ext::extension_session::{
    DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS,
    ExtensionRuntimeSettings,
};

use super::{
    BuiltinsSettings, CompactionSettings, Config, MediaSettings, ModelOverride, ModelParams,
    PackagesSettings, PermissionsSettings, ProviderSettings, ResourcesSettings, RetrySettings,
    SubagentDefinitionConfig, SubagentSettings, ToolsSettings, UiSettings,
};

const RESERVED_KEYS: [&str; 4] = [
    "enabled",
    "max_consecutive_turns",
    "max_pending_inputs",
    "model_job_timeout_ms",
];

fn convert_value(value: toml::Value) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

fn parse_uint<T>(key: &str, value: &toml::Value) -> Result<T, String>
where
    T: TryFrom<i64>,
{
    let raw = value
        .as_integer()
        .ok_or_else(|| format!("`extensions.{key}` must be an integer"))?;
    T::try_from(raw).map_err(|_| format!("`extensions.{key}` is out of range: {raw}"))
}

/// Split the raw TOML `[extensions]` table into reserved runtime scalars,
/// per-extension JSON values, and the optional host-wide `enabled` switch.
fn split_extensions(
    block: BTreeMap<String, toml::Value>,
) -> Result<
    (
        BTreeMap<String, Value>,
        ExtensionRuntimeSettings,
        Option<bool>,
    ),
    String,
> {
    let mut runtime = ExtensionRuntimeSettings::default();
    let mut configs = BTreeMap::new();
    let mut extensions_enabled = None;
    for (key, value) in block {
        if key == "enabled" {
            let Some(enabled) = value.as_bool() else {
                return Err("`extensions.enabled` must be a boolean".to_string());
            };
            extensions_enabled = Some(enabled);
            continue;
        }
        match key.as_str() {
            "max_consecutive_turns" => {
                runtime.max_consecutive_turns = Some(parse_uint(&key, &value)?);
            }
            "max_pending_inputs" => {
                runtime.max_pending_inputs = Some(parse_uint(&key, &value)?);
            }
            "model_job_timeout_ms" => {
                runtime.model_job_timeout_ms = Some(parse_uint(&key, &value)?);
            }
            _ => {
                let converted = convert_value(value)?;
                if let Some(enabled) = converted.get("enabled")
                    && !enabled.is_boolean()
                {
                    return Err(format!("`extensions.{key}.enabled` must be a boolean"));
                }
                configs.insert(key, converted);
            }
        }
    }
    Ok((configs, runtime, extensions_enabled))
}

fn validate_reserved_key(key: &str) -> bool {
    RESERVED_KEYS.contains(&key)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    model: Option<String>,
    provider: Option<String>,
    base_url: Option<String>,
    params: ModelParams,
    thinking: Option<String>,
    prompt_cache: Option<bool>,
    models: BTreeMap<String, ModelOverride>,
    providers: BTreeMap<String, ProviderSettings>,
    compaction: Option<CompactionSettings>,
    trust_project: bool,
    output_budget_chars: Option<usize>,
    max_turns: Option<usize>,
    permission_mode: Option<String>,
    permissions: PermissionsSettings,
    packages: PackagesSettings,
    #[serde(default)]
    builtins: BuiltinsSettings,
    retry: RetrySettings,
    tools: ToolsSettings,
    media: MediaSettings,
    subagent: SubagentSettings,
    subagents: BTreeMap<String, SubagentDefinitionConfig>,
    resources: ResourcesSettings,
    ui: UiSettings,
    extensions: BTreeMap<String, toml::Value>,
    extension_runtime: ExtensionRuntimeSettings,
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawConfig::deserialize(deserializer)?;
        let (extensions, mut extension_runtime, extensions_enabled) =
            split_extensions(raw.extensions).map_err(D::Error::custom)?;
        // Explicit `[extension_runtime]` is only used by serialized configs;
        // reserved keys in `[extensions]` take precedence.
        extension_runtime = raw.extension_runtime.merged_with(&extension_runtime);
        Ok(Config {
            model: raw.model,
            provider: raw.provider,
            base_url: raw.base_url,
            params: raw.params,
            thinking: raw.thinking,
            prompt_cache: raw.prompt_cache,
            models: raw.models,
            providers: raw.providers,
            compaction: raw.compaction,
            trust_project: raw.trust_project,
            output_budget_chars: raw.output_budget_chars,
            max_turns: raw.max_turns,
            permission_mode: raw.permission_mode,
            permissions: raw.permissions,
            packages: raw.packages,
            builtins: raw.builtins,
            retry: raw.retry,
            tools: raw.tools,
            media: raw.media,
            subagent: raw.subagent,
            subagents: raw.subagents,
            resources: raw.resources,
            ui: raw.ui,
            extensions,
            extensions_enabled,
            extension_runtime,
        })
    }
}

impl Config {
    /// Per-extension configs passed to the extension host, without the
    /// host-interpreted `enabled` control key.
    pub fn extension_configs(&self) -> BTreeMap<String, Value> {
        self.extensions
            .iter()
            .map(|(name, value)| (name.clone(), strip_enabled(value)))
            .collect()
    }

    /// Whether an extension is enabled by merged config. Extensions without an
    /// explicit `enabled` value are enabled.
    pub fn extension_enabled(&self, id: &str, name: &str) -> bool {
        for key in [name, id] {
            if let Some(object) = self.extensions.get(key).and_then(Value::as_object)
                && let Some(enabled) = object.get("enabled").and_then(Value::as_bool)
            {
                return enabled;
            }
        }
        true
    }

    /// Whether the extension host is enabled for the session. `[extensions]
    /// enabled = false` disables all extension loading, including the bundled
    /// `loom-goal` package; the default is enabled.
    pub fn extensions_host_enabled(&self) -> bool {
        self.extensions_enabled != Some(false)
    }

    /// Merge project `[extensions]` only when the trusted base layer allows it.
    /// Per-extension objects merge key by key so a project table can override
    /// selected fields (including `enabled`) without dropping user fields.
    /// Disabling the host is sticky: once the user layer disables extensions,
    /// a trusted project layer cannot re-enable them.
    pub(crate) fn merge_extensions_with(
        &self,
        overlay: &Config,
        trusted: bool,
    ) -> (
        BTreeMap<String, Value>,
        ExtensionRuntimeSettings,
        Option<bool>,
    ) {
        if !trusted {
            return (
                self.extensions.clone(),
                self.extension_runtime.clone(),
                self.extensions_enabled,
            );
        }
        let mut extensions = self.extensions.clone();
        for (name, overlay_value) in &overlay.extensions {
            if validate_reserved_key(name) {
                continue;
            }
            match extensions.get_mut(name) {
                Some(base) => merge_json(base, overlay_value),
                None => {
                    extensions.insert(name.clone(), overlay_value.clone());
                }
            }
        }
        let extensions_enabled = if self.extensions_enabled == Some(false) {
            Some(false)
        } else {
            overlay.extensions_enabled.or(self.extensions_enabled)
        };
        (
            extensions,
            self.extension_runtime
                .merged_with(&overlay.extension_runtime),
            extensions_enabled,
        )
    }
}

fn strip_enabled(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut stripped = object.clone();
            stripped.remove("enabled");
            Value::Object(stripped)
        }
        other => other.clone(),
    }
}

fn merge_json(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_json(existing, value),
                    None => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}
