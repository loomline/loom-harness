//! `[extensions]` config parsing, layering, and runtime settings.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::{
    BuiltinsSettings, CompactionSettings, Config, MediaSettings, ModelOverride, ModelParams,
    PackagesSettings, PermissionsSettings, ProviderSettings, ResourcesSettings, RetrySettings,
    SubagentDefinitionConfig, SubagentSettings, ToolsSettings, UiSettings,
};

pub const DEFAULT_MAX_CONSECUTIVE_TURNS: u32 = 16;
pub const DEFAULT_MAX_PENDING_INPUTS: usize = 64;
pub const DEFAULT_MODEL_JOB_TIMEOUT_MS: u64 = 120_000;

const RESERVED_KEYS: [&str; 3] = [
    "max_consecutive_turns",
    "max_pending_inputs",
    "model_job_timeout_ms",
];

/// Reserved scalar keys extracted from the `[extensions]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRuntimeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_consecutive_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pending_inputs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_job_timeout_ms: Option<u64>,
}

impl ExtensionRuntimeSettings {
    pub fn max_consecutive_turns(&self) -> u32 {
        self.max_consecutive_turns
            .unwrap_or(DEFAULT_MAX_CONSECUTIVE_TURNS)
    }

    pub fn max_pending_inputs(&self) -> usize {
        self.max_pending_inputs
            .unwrap_or(DEFAULT_MAX_PENDING_INPUTS)
    }

    pub fn model_job_timeout_ms(&self) -> u64 {
        self.model_job_timeout_ms
            .unwrap_or(DEFAULT_MODEL_JOB_TIMEOUT_MS)
    }

    pub fn model_job_timeout(&self) -> Duration {
        Duration::from_millis(self.model_job_timeout_ms())
    }

    pub fn is_default(&self) -> bool {
        self.max_consecutive_turns.is_none()
            && self.max_pending_inputs.is_none()
            && self.model_job_timeout_ms.is_none()
    }

    pub(crate) fn merged_with(&self, overlay: &Self) -> Self {
        Self {
            max_consecutive_turns: overlay.max_consecutive_turns.or(self.max_consecutive_turns),
            max_pending_inputs: overlay.max_pending_inputs.or(self.max_pending_inputs),
            model_job_timeout_ms: overlay.model_job_timeout_ms.or(self.model_job_timeout_ms),
        }
    }
}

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

/// Split the raw TOML `[extensions]` table into reserved runtime scalars and
/// per-extension JSON values.
fn split_extensions(
    block: BTreeMap<String, toml::Value>,
) -> Result<(BTreeMap<String, Value>, ExtensionRuntimeSettings), String> {
    let mut runtime = ExtensionRuntimeSettings::default();
    let mut configs = BTreeMap::new();
    for (key, value) in block {
        if key == "enabled" {
            return Err(
                "host-wide `[extensions].enabled` is not supported; disable extensions individually"
                    .to_string(),
            );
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
    Ok((configs, runtime))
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
        let (extensions, mut extension_runtime) =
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

    /// Merge project `[extensions]` only when the trusted base layer allows it.
    /// Per-extension objects merge key by key so a project table can override
    /// selected fields (including `enabled`) without dropping user fields.
    pub(crate) fn merge_extensions_with(
        &self,
        overlay: &Config,
        trusted: bool,
    ) -> (BTreeMap<String, Value>, ExtensionRuntimeSettings) {
        if !trusted {
            return (self.extensions.clone(), self.extension_runtime.clone());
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
        (
            extensions,
            self.extension_runtime
                .merged_with(&overlay.extension_runtime),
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
