use std::time::{Duration, SystemTime, UNIX_EPOCH};

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, ModelRequest, Usage};
use serde::{Deserialize, Serialize};

use crate::anthropic::AnthropicProvider;
pub use crate::catalog_overlay::{ModelCatalogOverlay, ModelOverride, VirtualModelDefinition};
use crate::openai::OpenAiProvider;
use crate::openai_responses::OpenAiResponsesProvider;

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
}

impl ModelPricing {
    /// Estimated cost in USD for one request; unknown prices contribute zero
    /// so partial pricing tables stay usable.
    pub fn estimate_cost(&self, usage: &Usage) -> f64 {
        let input = usage.input_tokens as f64 * self.input_per_million.unwrap_or(0.0);
        let output = usage.output_tokens as f64 * self.output_per_million.unwrap_or(0.0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0) as f64
            * self.cache_read_per_million.unwrap_or(0.0);
        let cache_write = usage.cache_creation_input_tokens.unwrap_or(0) as f64
            * self.cache_write_per_million.unwrap_or(0.0);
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
    #[serde(default)]
    pub prompt_caching: bool,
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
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
            declared: capabilities.clone(),
            effective: capabilities,
        }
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
    /// Duplicate ids (OpenAI Chat and Responses share ids) collapse via insert.
    pub fn builtin() -> Self {
        let mut catalog = Self::new();
        for info in AnthropicProvider::default_models()
            .into_iter()
            .chain(OpenAiProvider::default_models())
            .chain(OpenAiResponsesProvider::default_models())
        {
            catalog.insert(info);
        }
        catalog
    }

    pub fn new() -> Self {
        Self { models: Vec::new() }
    }

    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|model| model.id == id)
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

    /// Insert a model, replacing any existing entry with the same id. Returns
    /// the previous definition when one was replaced. Entries whose
    /// capabilities are invalid are skipped; use [`Self::try_upsert`] to
    /// observe the validation error.
    pub fn upsert(&mut self, info: ModelInfo) -> Option<ModelInfo> {
        self.try_upsert(info).ok().flatten()
    }

    /// Validate and insert a model, replacing any existing entry with the
    /// same id.
    pub fn try_upsert(&mut self, info: ModelInfo) -> Result<Option<ModelInfo>, LoomError> {
        validate_model_info(&info)?;
        Ok(self.upsert_unchecked(info))
    }

    fn upsert_unchecked(&mut self, info: ModelInfo) -> Option<ModelInfo> {
        if let Some(existing) = self.models.iter_mut().find(|model| model.id == info.id) {
            Some(std::mem::replace(existing, info))
        } else {
            self.models.push(info);
            None
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.models.len();
        self.models.retain(|model| model.id != id);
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

    /// Models sorted by id for deterministic display and discovery.
    pub fn list(&self) -> Vec<ModelInfo> {
        let mut models = self.models.clone();
        models.sort_by(|left, right| left.id.cmp(&right.id));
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
            if self.models.iter().any(|model| model.id == info.id) {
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
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = response.text().await.unwrap_or_default();
            return Err(crate::errors::classify_http_error(
                "catalog",
                status,
                retry_after.as_deref(),
                &body,
            ));
        }
        let etag = header_string(response.headers(), reqwest::header::ETAG);
        let last_modified = header_string(response.headers(), reqwest::header::LAST_MODIFIED);
        let body = response
            .text()
            .await
            .map_err(|error| crate::errors::classify_stream_read_error("catalog", &error))?;
        let document: CatalogDocument = serde_json::from_str(&body).map_err(|error| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("catalog document is not valid JSON: {error}"),
            )
            .with_phase(ErrorPhase::Setup)
        })?;
        let stats = self.try_merge_document(&document)?;
        cache_state.etag = etag;
        cache_state.last_modified = last_modified;
        cache_state.fetched_at_ms = Some(now_ms());
        Ok(CatalogRefreshOutcome::Updated(stats))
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

pub(crate) fn anthropic_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image, Modality::File],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: true,
        prompt_caching: true,
        pricing: Some(pricing),
    }
}

pub(crate) fn openai_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: true,
        pricing: Some(pricing),
    }
}
