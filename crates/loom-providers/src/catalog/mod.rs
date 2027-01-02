use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, ModelRequest, Usage};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

mod overlay;

pub use overlay::{ModelCatalogOverlay, ModelOverride, VirtualModelDefinition};

/// Provider endpoint identifier (configured provider name).
pub type ProviderId = String;

/// Wire protocol identifier — the adapter key decoupled from vendor names and
/// model capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WireApi {
    AnthropicMessages,
    OpenAiChat,
    OpenAiResponses,
    Custom(String),
}

impl WireApi {
    pub fn as_str(&self) -> &str {
        match self {
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Map a canonical wire API identifier (`anthropic-messages`,
    /// `openai-chat`, `openai-responses`) or custom string.
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "anthropic-messages" => Self::AnthropicMessages,
            "openai-chat" => Self::OpenAiChat,
            "openai-responses" => Self::OpenAiResponses,
            other => Self::Custom(other.to_string()),
        }
    }

    /// Map a provider config `kind` or builtin provider name to its canonical
    /// wire protocol.
    pub fn from_provider_kind(kind: &str) -> Self {
        match kind.trim() {
            "anthropic" | "anthropic-messages" => Self::AnthropicMessages,
            "openai" | "openai-compatible" | "openai-chat" => Self::OpenAiChat,
            "openai-responses" => Self::OpenAiResponses,
            other => Self::Custom(other.to_string()),
        }
    }
}

impl fmt::Display for WireApi {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for WireApi {
    type Err = LoomError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(LoomError::config("wire api must not be empty"));
        }
        Ok(Self::parse(trimmed))
    }
}

impl Serialize for WireApi {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WireApi {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// Composite catalog identity separating wire protocol, provider endpoint, and
/// model id so protocol variants of the same model id coexist cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CatalogKey {
    pub api: WireApi,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    pub model_id: String,
}

impl CatalogKey {
    pub fn new(
        api: WireApi,
        provider: Option<impl Into<String>>,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            api,
            provider: provider
                .map(Into::into)
                .filter(|value| !value.trim().is_empty()),
            model_id: model_id.into(),
        }
    }
}

/// Structured-output mechanism supported by a model/protocol pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputSupport {
    /// Emit native schema-constrained output format on the wire.
    Native,
    /// Rely on the `final_answer` schema-carrying tool fallback.
    #[default]
    Tool,
    /// No structured output support declared.
    None,
}

/// Prompt-caching mechanism supported by a model/protocol pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCachingMode {
    /// No prompt caching support.
    #[default]
    None,
    /// Automatic prefix caching (e.g. OpenAI `prompt_cache_key`).
    Implicit,
    /// Explicit cache breakpoint markers on prompt blocks (e.g. Anthropic `cache_control`).
    ExplicitBreakpoints,
}

/// Provider-qualified model reference (`provider` + `model` id or alias).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
        }
    }

    /// Parse a `provider/model` string into a [`ModelRef`]. Returns `None` when
    /// the delimiter is missing or either side is blank.
    pub fn parse(raw: &str) -> Option<Self> {
        let (provider, model) = raw.trim().split_once('/')?;
        let provider = provider.trim();
        let model = model.trim();
        (!provider.is_empty() && !model.is_empty()).then(|| Self {
            provider: provider.to_string(),
            model: model.to_string(),
        })
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.provider, self.model)
    }
}

/// Provenance tracking which layer introduced or last replaced a catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    #[default]
    Builtin,
    Config,
    Extension,
    Remote,
    Custom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
    File,
}

impl Modality {
    pub fn name(self) -> &'static str {
        match self {
            Modality::Text => "text",
            Modality::Image => "image",
            Modality::Audio => "audio",
            Modality::Video => "video",
            Modality::File => "file",
        }
    }
}

/// Map a media block kind to the input modality a model must declare to
/// accept it.
pub fn media_kind_to_modality(kind: MediaKind) -> Modality {
    match kind {
        MediaKind::Image => Modality::Image,
        MediaKind::Audio => Modality::Audio,
        MediaKind::Video => Modality::Video,
        MediaKind::File => Modality::File,
    }
}

/// Reject requests containing media whose modality the target model does not
/// declare as an input. Walks nested `ToolResult` content recursively so media
/// produced by tools is gated like user attachments, and never silently drops
/// or downgrades a block.
pub fn validate_request_capabilities(
    request: &ModelRequest,
    capabilities: &ModelCapabilities,
) -> Result<(), LoomError> {
    for message in request.all_messages() {
        validate_blocks_capabilities(&message.content, capabilities)?;
    }
    Ok(())
}

fn validate_blocks_capabilities(
    blocks: &[ContentBlock],
    capabilities: &ModelCapabilities,
) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Media {
                kind, media_type, ..
            } => {
                let modality = media_kind_to_modality(*kind);
                if !capabilities.supports_input(modality) {
                    return Err(LoomError::new(
                        ErrorKind::UnsupportedMedia,
                        format!(
                            "model does not support {} input required by {media_type}",
                            modality.name()
                        ),
                    )
                    .with_phase(ErrorPhase::Setup));
                }
            }
            ContentBlock::ToolResult { content, .. } => {
                validate_blocks_capabilities(content, capabilities)?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
    /// Optional 1-hour cache-write rate in USD per million tokens. When unset
    /// and `usage.cache_creation_1h_input_tokens` is present, falls back to
    /// `2.0 * input_per_million`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_per_million: Option<f64>,
}

impl ModelPricing {
    /// Estimated cost in USD for one request; unknown prices contribute zero
    /// so partial pricing tables stay usable.
    pub fn estimate_cost(&self, usage: &Usage) -> f64 {
        let input = usage.input_tokens as f64 * self.input_per_million.unwrap_or(0.0);
        let output = usage.output_tokens as f64 * self.output_per_million.unwrap_or(0.0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0) as f64
            * self.cache_read_per_million.unwrap_or(0.0);
        let rate_5m = self.cache_write_per_million.unwrap_or(0.0);
        let rate_1h = self
            .cache_write_1h_per_million
            .unwrap_or_else(|| self.input_per_million.map_or(0.0, |rate| rate * 2.0));
        let total_write = usage.cache_creation_input_tokens.unwrap_or(0);
        let cache_write = if usage.cache_creation_5m_input_tokens.is_some()
            || usage.cache_creation_1h_input_tokens.is_some()
        {
            let write_5m = usage.cache_creation_5m_input_tokens.unwrap_or(0);
            let write_1h = usage.cache_creation_1h_input_tokens.unwrap_or(0);
            let unattributed = total_write.saturating_sub(write_5m.saturating_add(write_1h));
            write_5m.saturating_add(unattributed) as f64 * rate_5m + write_1h as f64 * rate_1h
        } else {
            total_write as f64 * rate_5m
        };
        (input + output + cache_read + cache_write) / 1e6
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub context_window: usize,
    pub max_output_tokens: usize,
    #[serde(default)]
    pub input_modalities: Vec<Modality>,
    #[serde(default)]
    pub output_modalities: Vec<Modality>,
    #[serde(default)]
    pub tool_call: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(default)]
    pub prompt_caching: bool,
    #[serde(default)]
    pub prompt_caching_mode: PromptCachingMode,
    #[serde(default)]
    pub structured_output: StructuredOutputSupport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl ModelCapabilities {
    pub fn supports_input(&self, modality: Modality) -> bool {
        self.input_modalities.contains(&modality)
    }

    pub fn estimate_cost(&self, usage: &Usage) -> Option<f64> {
        self.pricing
            .as_ref()
            .map(|pricing| pricing.estimate_cost(usage))
    }

    /// Set `prompt_caching_mode` while keeping the `prompt_caching` boolean coherent.
    pub fn with_prompt_caching_mode(mut self, mode: PromptCachingMode) -> Self {
        self.prompt_caching_mode = mode;
        self.prompt_caching = mode != PromptCachingMode::None;
        self
    }

    /// Effective caching mode, falling back to `Implicit` when a caller set
    /// only the boolean `prompt_caching: true`.
    pub fn effective_prompt_caching_mode(&self) -> PromptCachingMode {
        if self.prompt_caching_mode != PromptCachingMode::None {
            self.prompt_caching_mode
        } else if self.prompt_caching {
            PromptCachingMode::Implicit
        } else {
            PromptCachingMode::None
        }
    }

    /// Whether prompt caching is supported via either the boolean or mode field.
    pub fn supports_prompt_caching(&self) -> bool {
        self.prompt_caching || self.prompt_caching_mode != PromptCachingMode::None
    }

    /// Set supported reasoning effort levels (e.g. `["low", "medium", "high"]`).
    pub fn with_reasoning_levels<I, S>(mut self, levels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.reasoning_levels = levels.into_iter().map(Into::into).collect();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WireApi>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub source: CatalogSource,
    pub declared: ModelCapabilities,
    pub effective: ModelCapabilities,
}

impl ModelInfo {
    pub fn new(
        id: impl Into<String>,
        provider: impl Into<String>,
        capabilities: ModelCapabilities,
    ) -> Self {
        Self {
            id: id.into(),
            provider: provider.into(),
            api: None,
            aliases: Vec::new(),
            source: CatalogSource::Builtin,
            declared: capabilities.clone(),
            effective: capabilities,
        }
    }

    /// Bind this catalog entry to an explicit wire protocol axis.
    pub fn with_api(mut self, api: WireApi) -> Self {
        self.api = Some(api);
        self
    }

    /// Attach lookup aliases (deduplicated, trimmed, non-empty).
    pub fn with_aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut out = Vec::new();
        for alias in aliases {
            let trimmed = alias.into().trim().to_string();
            if !trimmed.is_empty() && !out.contains(&trimmed) {
                out.push(trimmed);
            }
        }
        self.aliases = out;
        self
    }

    /// Record the provenance layer that supplied this catalog entry.
    pub fn with_source(mut self, source: CatalogSource) -> Self {
        self.source = source;
        self
    }

    /// Provider-qualified reference to this model's canonical id.
    pub fn model_ref(&self) -> ModelRef {
        ModelRef::new(self.provider.as_str(), self.id.as_str())
    }

    /// Whether `query` matches one of this model's declared aliases.
    pub fn has_alias(&self, query: &str) -> bool {
        self.aliases.iter().any(|alias| alias == query)
    }

    /// Effective wire protocol: explicit `api` when set, otherwise inferred
    /// from `provider`.
    pub fn effective_api(&self) -> WireApi {
        self.api
            .clone()
            .unwrap_or_else(|| WireApi::from_provider_kind(&self.provider))
    }

    /// Composite catalog key `(api, provider, model_id)`.
    pub fn catalog_key(&self) -> CatalogKey {
        CatalogKey::new(
            self.effective_api(),
            (!self.provider.trim().is_empty()).then_some(self.provider.as_str()),
            self.id.as_str(),
        )
    }

    /// Override the runtime capabilities (e.g. after config clamping) while
    /// keeping the catalog's declared capabilities for diagnostics.
    pub fn with_effective(mut self, effective: ModelCapabilities) -> Self {
        self.effective = effective;
        self
    }

    pub fn declared_capabilities(&self) -> &ModelCapabilities {
        &self.declared
    }

    pub fn effective_capabilities(&self) -> &ModelCapabilities {
        &self.effective
    }
}

/// Remote catalog document shape: `{ "models": [ModelInfo, ...] }`. Reuses the
/// `ModelInfo` serde representation so documents round-trip with `ModelCatalog`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogDocument {
    #[serde(default)]
    pub models: Vec<ModelInfo>,
}

/// HTTP cache validators and fetch timestamp carried across catalog refreshes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCacheState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_ms: Option<u64>,
}

impl CatalogCacheState {
    /// Optional TTL check: true when a successful fetch was recorded within
    /// `ttl`, letting callers skip a refresh entirely.
    pub fn is_fresh(&self, ttl: Duration) -> bool {
        let Some(fetched_at_ms) = self.fetched_at_ms else {
            return false;
        };
        now_ms().saturating_sub(fetched_at_ms) < duration_ms(ttl)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CatalogMergeStats {
    pub added: usize,
    pub replaced: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogRefreshOutcome {
    Updated(CatalogMergeStats),
    NotModified,
}

#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
}

impl ModelCatalog {
    /// Builtin catalog composed from each adapter's owned default models.
    /// Entries are keyed by `(api, provider, model_id)` so protocol variants
    /// sharing a model id coexist cleanly.
    pub fn builtin() -> Self {
        crate::factory::ProviderFactory::builtin().builtin_catalog()
    }

    pub fn new() -> Self {
        Self { models: Vec::new() }
    }

    /// Lookup a model by canonical id, falling back to declared aliases.
    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.models
            .iter()
            .find(|model| model.id == id)
            .or_else(|| self.models.iter().find(|model| model.has_alias(id)))
    }

    /// Lookup a model matching both provider name and model id (or alias).
    pub fn get_for_provider(&self, provider: &str, id: &str) -> Option<&ModelInfo> {
        self.models
            .iter()
            .find(|model| model.provider == provider && model.id == id)
            .or_else(|| {
                self.models
                    .iter()
                    .find(|model| model.provider == provider && model.has_alias(id))
            })
    }

    /// Resolve a provider-qualified [`ModelRef`] (matching exact id or alias).
    pub fn resolve_ref(&self, model_ref: &ModelRef) -> Option<&ModelInfo> {
        self.get_for_provider(&model_ref.provider, &model_ref.model)
    }

    /// Lookup a model by composite key `(api, provider, model_id)`. Exact ids
    /// take precedence over aliases. When `provider` is `None`, matches the
    /// first entry with the given `api` and `model_id`.
    pub fn get_by_key(
        &self,
        api: &WireApi,
        provider: Option<&str>,
        id: &str,
    ) -> Option<&ModelInfo> {
        let matches_scope = |model: &&ModelInfo| {
            model.effective_api() == *api
                && match provider {
                    Some(provider) => model.provider == provider,
                    None => true,
                }
        };
        self.models
            .iter()
            .find(|model| matches_scope(model) && model.id == id)
            .or_else(|| {
                self.models
                    .iter()
                    .find(|model| matches_scope(model) && model.has_alias(id))
            })
    }

    /// Lookup a model matching the most specific composite constraints
    /// supplied (`api`, `provider`, `id`). When `api` is omitted and
    /// `provider` is given, prefers the canonical wire API inferred from
    /// `provider` before matching any entry owned by `provider`.
    pub fn get_matching(
        &self,
        api: Option<&WireApi>,
        provider: Option<&str>,
        id: &str,
    ) -> Option<&ModelInfo> {
        match (api, provider) {
            (Some(api), provider) => self.get_by_key(api, provider, id),
            (None, Some(provider)) => self
                .get_by_key(&WireApi::from_provider_kind(provider), Some(provider), id)
                .or_else(|| self.get_for_provider(provider, id)),
            (None, None) => self.get(id),
        }
    }

    /// Insert a model, silently skipping entries whose capabilities fail
    /// [`validate_model_capabilities`]. Use [`Self::try_insert`] when the
    /// caller needs the validation error.
    pub fn insert(&mut self, info: ModelInfo) {
        let _ = self.try_insert(info);
    }

    /// Validate and insert a model, returning the capability error instead of
    /// skipping the entry.
    pub fn try_insert(&mut self, info: ModelInfo) -> Result<(), LoomError> {
        validate_model_info(&info)?;
        self.upsert_unchecked(info);
        Ok(())
    }

    /// Insert a model, replacing any existing entry with the same composite key
    /// `(api, provider, model_id)`. Returns the previous definition when one
    /// was replaced. Entries whose capabilities are invalid are skipped; use
    /// [`Self::try_upsert`] to observe the validation error.
    pub fn upsert(&mut self, info: ModelInfo) -> Option<ModelInfo> {
        self.try_upsert(info).ok().flatten()
    }

    /// Validate and insert a model, replacing any existing entry with the
    /// same composite key `(api, provider, model_id)`.
    pub fn try_upsert(&mut self, info: ModelInfo) -> Result<Option<ModelInfo>, LoomError> {
        validate_model_info(&info)?;
        Ok(self.upsert_unchecked(info))
    }

    fn upsert_unchecked(&mut self, info: ModelInfo) -> Option<ModelInfo> {
        let key = info.catalog_key();
        if let Some(existing) = self
            .models
            .iter_mut()
            .find(|model| model.catalog_key() == key)
        {
            Some(std::mem::replace(existing, info))
        } else {
            self.models.push(info);
            None
        }
    }

    pub(crate) fn upsert_entry(&mut self, info: ModelInfo) -> Option<ModelInfo> {
        self.upsert_unchecked(info)
    }

    pub(crate) fn models_mut(&mut self) -> &mut Vec<ModelInfo> {
        &mut self.models
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.models.len();
        self.models.retain(|model| model.id != id);
        self.models.len() != before
    }

    /// Remove entries matching both provider name and model id.
    pub fn remove_for_provider(&mut self, provider: &str, id: &str) -> bool {
        let before = self.models.len();
        self.models
            .retain(|model| !(model.provider == provider && model.id == id));
        self.models.len() != before
    }

    /// Remove an entry matching the composite key `(api, provider, model_id)`.
    pub fn remove_by_key(&mut self, api: &WireApi, provider: Option<&str>, id: &str) -> bool {
        let before = self.models.len();
        self.models.retain(|model| {
            !(model.id == id
                && model.effective_api() == *api
                && match provider {
                    Some(provider) => model.provider == provider,
                    None => true,
                })
        });
        self.models.len() != before
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ModelInfo> {
        self.models.iter()
    }

    /// All models in deterministic insertion order.
    pub fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    /// Models sorted by `(id, api, provider)` for deterministic display and
    /// discovery.
    pub fn list(&self) -> Vec<ModelInfo> {
        let mut models = self.models.clone();
        models.sort_by(|left, right| {
            (
                left.id.as_str(),
                left.effective_api(),
                left.provider.as_str(),
            )
                .cmp(&(
                    right.id.as_str(),
                    right.effective_api(),
                    right.provider.as_str(),
                ))
        });
        models
    }

    /// Models for one provider sorted by id.
    pub fn list_for_provider(&self, provider: &str) -> Vec<ModelInfo> {
        let mut models = self
            .models
            .iter()
            .filter(|model| model.provider == provider)
            .cloned()
            .collect::<Vec<_>>();
        models.sort_by(|left, right| left.id.cmp(&right.id));
        models
    }

    /// Case-insensitive substring search over model ids and providers.
    pub fn search(&self, query: &str) -> Vec<ModelInfo> {
        let needle = query.trim().to_ascii_lowercase();
        let mut models = self
            .models
            .iter()
            .filter(|model| {
                needle.is_empty()
                    || model.id.to_ascii_lowercase().contains(&needle)
                    || model.provider.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect::<Vec<_>>();
        models.sort_by(|left, right| left.id.cmp(&right.id));
        models
    }

    /// Sorted unique provider names known to the catalog.
    pub fn providers(&self) -> Vec<String> {
        let mut providers = self
            .models
            .iter()
            .map(|model| model.provider.clone())
            .collect::<Vec<_>>();
        providers.sort();
        providers.dedup();
        providers
    }

    /// Merge a catalog document into this catalog. Entries replace existing
    /// definitions with the same id, so a refreshed document overrides builtin
    /// definitions; callers can apply app/config overrides afterwards with
    /// `insert`. Entries with invalid capabilities are skipped and excluded
    /// from the returned counts; use [`Self::try_merge_document`] for an
    /// all-or-nothing merge that rejects the whole document.
    pub fn merge_document(&mut self, document: &CatalogDocument) -> CatalogMergeStats {
        let mut stats = CatalogMergeStats::default();
        for info in &document.models {
            if validate_model_info(info).is_err() {
                continue;
            }
            let key = info.catalog_key();
            if self.models.iter().any(|model| model.catalog_key() == key) {
                stats.replaced += 1;
            } else {
                stats.added += 1;
            }
            self.upsert_unchecked(info.clone());
        }
        stats
    }

    /// Validate every model in a document before mutating the catalog. A
    /// document with any invalid entry is rejected without partial changes.
    pub fn try_merge_document(
        &mut self,
        document: &CatalogDocument,
    ) -> Result<CatalogMergeStats, LoomError> {
        for info in &document.models {
            validate_model_info(info)?;
        }
        Ok(self.merge_document(document))
    }

    /// Fetch a catalog document over HTTP with conditional GET validators from
    /// `cache_state`. A 304 response returns `NotModified` without touching the
    /// catalog; malformed JSON or HTTP failures return a structured error and
    /// leave both the catalog and cache state unchanged.
    pub async fn refresh_from_url(
        &mut self,
        url: &str,
        client: &reqwest::Client,
        cache_state: &mut CatalogCacheState,
    ) -> Result<CatalogRefreshOutcome, LoomError> {
        let mut request = client.get(url);
        if let Some(etag) = &cache_state.etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &cache_state.last_modified {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
        }
        let response = request
            .send()
            .await
            .map_err(|error| crate::errors::classify_transport_error("catalog", &error))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            // RFC 9110 allows 304 responses to carry refreshed validators; keep
            // them so the next conditional request sends the latest values.
            if let Some(etag) = header_string(response.headers(), reqwest::header::ETAG) {
                cache_state.etag = Some(etag);
            }
            if let Some(last_modified) =
                header_string(response.headers(), reqwest::header::LAST_MODIFIED)
            {
                cache_state.last_modified = Some(last_modified);
            }
            cache_state.fetched_at_ms = Some(now_ms());
            return Ok(CatalogRefreshOutcome::NotModified);
        }
        if !status.is_success() {
            let raw_headers = response.headers().clone();
            let body = response.text().await.unwrap_or_default();
            return Err(crate::errors::classify_http_error(
                "catalog",
                status,
                &raw_headers,
                &body,
            ));
        }
        let etag = header_string(response.headers(), reqwest::header::ETAG);
        let last_modified = header_string(response.headers(), reqwest::header::LAST_MODIFIED);
        let body = response
            .text()
            .await
            .map_err(|error| crate::errors::classify_stream_read_error("catalog", &error))?;
        let mut document: CatalogDocument = serde_json::from_str(&body).map_err(|error| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("catalog document is not valid JSON: {error}"),
            )
            .with_phase(ErrorPhase::Setup)
        })?;
        for info in &mut document.models {
            info.source = CatalogSource::Remote;
        }
        let stats = self.try_merge_document(&document)?;
        cache_state.etag = etag;
        cache_state.last_modified = last_modified;
        cache_state.fetched_at_ms = Some(now_ms());
        Ok(CatalogRefreshOutcome::Updated(stats))
    }

    /// Fetch and merge a remote catalog document using a default HTTP client.
    pub async fn refresh_from_url_default(
        &mut self,
        url: &str,
        cache_state: &mut CatalogCacheState,
    ) -> Result<CatalogRefreshOutcome, LoomError> {
        let client = crate::spec::default_shared_http_client();
        self.refresh_from_url(url, &client, cache_state).await
    }
}

fn header_string(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn validate_model_info(info: &ModelInfo) -> Result<(), LoomError> {
    validate_model_capabilities(&info.declared).map_err(|error| {
        LoomError::new(
            error.kind,
            format!(
                "model `{}` declared capabilities: {}",
                info.id, error.message
            ),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
    })?;
    validate_model_capabilities(&info.effective).map_err(|error| {
        LoomError::new(
            error.kind,
            format!(
                "model `{}` effective capabilities: {}",
                info.id, error.message
            ),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
    })?;
    Ok(())
}

/// Validate capability invariants shared by provider catalogs and overlays.
pub fn validate_model_capabilities(capabilities: &ModelCapabilities) -> Result<(), LoomError> {
    let error = |message: String| {
        LoomError::new(ErrorKind::Config, message)
            .with_retryable(false)
            .with_phase(ErrorPhase::Setup)
    };
    if capabilities.context_window == 0 {
        return Err(error(
            "model capabilities context_window must be greater than 0".to_string(),
        ));
    }
    if capabilities.max_output_tokens == 0 {
        return Err(error(
            "model capabilities max_output_tokens must be greater than 0".to_string(),
        ));
    }
    if capabilities.max_output_tokens > capabilities.context_window {
        return Err(error(format!(
            "model capabilities max_output_tokens ({}) exceeds context_window ({})",
            capabilities.max_output_tokens, capabilities.context_window
        )));
    }
    if let Some(pricing) = &capabilities.pricing {
        let prices = [
            ("input_per_million", pricing.input_per_million),
            ("output_per_million", pricing.output_per_million),
            ("cache_read_per_million", pricing.cache_read_per_million),
            ("cache_write_per_million", pricing.cache_write_per_million),
            (
                "cache_write_1h_per_million",
                pricing.cache_write_1h_per_million,
            ),
        ];
        for (name, value) in prices {
            if let Some(value) = value
                && (!value.is_finite() || value < 0.0)
            {
                return Err(error(format!(
                    "model capabilities pricing.{name} must be a finite non-negative number"
                )));
            }
        }
    }
    Ok(())
}
