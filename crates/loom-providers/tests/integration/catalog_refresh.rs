use std::time::{Duration, SystemTime, UNIX_EPOCH};

use loom_core::ErrorKind;
use loom_providers::{
    AnthropicMessagesProvider, CatalogCacheState, CatalogDocument, CatalogMergeStats,
    CatalogRefreshOutcome, Modality, ModelCapabilities, ModelCatalog, ModelInfo,
    OpenAiChatProvider, OpenAiResponsesProvider,
};
use wiremock::matchers::{header, header_regex, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn capabilities(context_window: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens: 1024,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: Default::default(),
        pricing: None,
        ..Default::default()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[test]
fn builtin_catalog_is_composed_from_provider_owned_defaults() {
    let anthropic = AnthropicMessagesProvider::default_models();
    let openai = OpenAiChatProvider::default_models();
    let responses = OpenAiResponsesProvider::default_models();
    assert_eq!(
        anthropic.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["claude-sonnet-4-5", "claude-haiku-4-5", "claude-opus-4-1"]
    );
    assert_eq!(
        openai.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["gpt-4o", "gpt-4o-mini", "gpt-4.1"]
    );
    assert_eq!(
        responses.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["gpt-4o", "gpt-4o-mini", "gpt-4.1"]
    );
    assert!(
        responses
            .iter()
            .all(|m| m.api == Some(loom_providers::WireApi::OpenAiResponses))
    );
    assert!(
        openai
            .iter()
            .all(|m| m.api == Some(loom_providers::WireApi::OpenAiChat))
    );

    let catalog = ModelCatalog::builtin();
    assert_eq!(catalog.len(), 9);
    for model in anthropic.into_iter().chain(openai).chain(responses) {
        let key = model.catalog_key();
        assert_eq!(
            catalog.get_by_key(&key.api, key.provider.as_deref(), &key.model_id),
            Some(&model)
        );
    }
    let sonnet = catalog.get("claude-sonnet-4-5").unwrap();
    assert_eq!(sonnet.declared.context_window, 200_000);
    assert_eq!(sonnet.declared.max_output_tokens, 64_000);
    let pricing = sonnet.declared.pricing.as_ref().unwrap();
    assert_eq!(pricing.input_per_million, Some(3.0));
    assert_eq!(pricing.output_per_million, Some(15.0));
    let gpt4o = catalog.get("gpt-4o").unwrap();
    assert_eq!(gpt4o.declared.context_window, 128_000);
    assert_eq!(gpt4o.declared.max_output_tokens, 16_384);
}

#[test]
fn merge_document_overrides_builtin_and_adds_new_models_before_app_overrides() {
    let mut catalog = ModelCatalog::builtin();
    let document = CatalogDocument {
        models: vec![
            ModelInfo::new("claude-sonnet-4-5", "anthropic", capabilities(300_000)),
            ModelInfo::new("custom-model", "custom", capabilities(8_192)),
        ],
    };
    let stats = catalog.merge_document(&document);
    assert_eq!(
        stats,
        CatalogMergeStats {
            added: 1,
            replaced: 1
        }
    );
    assert_eq!(
        catalog
            .get("claude-sonnet-4-5")
            .unwrap()
            .declared
            .context_window,
        300_000
    );
    assert_eq!(
        catalog.get("custom-model").unwrap().declared.context_window,
        8_192
    );

    // App/config inserts applied afterwards win over refreshed entries.
    catalog.insert(ModelInfo::new(
        "claude-sonnet-4-5",
        "anthropic",
        capabilities(400_000),
    ));
    assert_eq!(
        catalog
            .get("claude-sonnet-4-5")
            .unwrap()
            .declared
            .context_window,
        400_000
    );
}

#[tokio::test]
async fn refresh_from_url_merges_then_uses_conditional_get_and_handles_304() {
    let server = MockServer::start().await;
    let document = CatalogDocument {
        models: vec![
            ModelInfo::new("claude-sonnet-4-5", "anthropic", capabilities(300_000)),
            ModelInfo::new("remote-only", "remote", capabilities(16_000)),
        ],
    };
    let body = serde_json::to_vec(&document).unwrap();
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .insert_header("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT")
                .set_body_raw(body.clone(), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut catalog = ModelCatalog::builtin();
    let mut cache = CatalogCacheState::default();
    let url = format!("{}/catalog.json", server.uri());
    let client = reqwest::Client::new();
    let outcome = catalog
        .refresh_from_url(&url, &client, &mut cache)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        CatalogRefreshOutcome::Updated(CatalogMergeStats {
            added: 1,
            replaced: 1
        })
    );
    assert_eq!(catalog.len(), 10);
    assert_eq!(
        catalog
            .get("claude-sonnet-4-5")
            .unwrap()
            .declared
            .context_window,
        300_000
    );
    assert!(catalog.get("remote-only").is_some());
    assert_eq!(cache.etag.as_deref(), Some("\"v1\""));
    assert_eq!(
        cache.last_modified.as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
    assert!(cache.fetched_at_ms.is_some());
    let first_requests = server.received_requests().await.unwrap();
    assert!(first_requests[0].headers.get("if-none-match").is_none());
    assert!(first_requests[0].headers.get("if-modified-since").is_none());
    server.verify().await;

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .and(header("if-none-match", "\"v1\""))
        .and(header_regex(
            "if-modified-since",
            "^Wed, 21 Oct 2015 07:28:00 GMT$",
        ))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = catalog
        .refresh_from_url(&url, &client, &mut cache)
        .await
        .unwrap();
    assert_eq!(outcome, CatalogRefreshOutcome::NotModified);
    assert_eq!(catalog.len(), 10);
    assert_eq!(
        catalog
            .get("claude-sonnet-4-5")
            .unwrap()
            .declared
            .context_window,
        300_000
    );
    assert_eq!(cache.etag.as_deref(), Some("\"v1\""));
    assert_eq!(
        cache.last_modified.as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
    server.verify().await;
}

#[tokio::test]
async fn refresh_from_url_malformed_json_returns_error_and_leaves_catalog_unchanged() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"bad\"")
                .set_body_string("not json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut catalog = ModelCatalog::builtin();
    let before: Vec<ModelInfo> = catalog.iter().cloned().collect();
    let mut cache = CatalogCacheState::default();
    let error = catalog
        .refresh_from_url(
            &format!("{}/catalog.json", server.uri()),
            &reqwest::Client::new(),
            &mut cache,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
    assert_eq!(catalog.iter().cloned().collect::<Vec<_>>(), before);
    assert_eq!(cache, CatalogCacheState::default());
    server.verify().await;
}

#[tokio::test]
async fn refresh_from_url_http_error_returns_error_and_leaves_catalog_unchanged() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(ResponseTemplate::new(500).set_body_string("upstream down"))
        .expect(1)
        .mount(&server)
        .await;

    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new("local", "local", capabilities(4_000)));
    let before: Vec<ModelInfo> = catalog.iter().cloned().collect();
    let mut cache = CatalogCacheState {
        etag: Some("\"old\"".into()),
        last_modified: Some("old".into()),
        fetched_at_ms: Some(42),
    };
    let cache_before = cache.clone();
    let error = catalog
        .refresh_from_url(
            &format!("{}/catalog.json", server.uri()),
            &reqwest::Client::new(),
            &mut cache,
        )
        .await
        .unwrap_err();
    assert_ne!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(catalog.iter().cloned().collect::<Vec<_>>(), before);
    assert_eq!(cache, cache_before);
    server.verify().await;
}

#[test]
fn catalog_insert_and_upsert_reject_invalid_capabilities() {
    let mut zero = capabilities(4_000);
    zero.context_window = 0;
    let mut zero_max = capabilities(4_000);
    zero_max.max_output_tokens = 0;
    let mut oversized_max = capabilities(4_000);
    oversized_max.max_output_tokens = 5_000;
    let mut negative_pricing = capabilities(4_000);
    negative_pricing.pricing = Some(loom_providers::ModelPricing {
        input_per_million: Some(-0.5),
        ..loom_providers::ModelPricing::default()
    });
    let mut non_finite_pricing = capabilities(4_000);
    non_finite_pricing.pricing = Some(loom_providers::ModelPricing {
        output_per_million: Some(f64::INFINITY),
        ..loom_providers::ModelPricing::default()
    });

    let mut catalog = ModelCatalog::new();
    for (id, caps) in [
        ("zero-context", zero),
        ("zero-max", zero_max),
        ("oversized-max", oversized_max),
        ("negative-pricing", negative_pricing),
        ("non-finite-pricing", non_finite_pricing),
    ] {
        let info = ModelInfo::new(id, "custom", caps.clone());
        catalog.insert(info.clone());
        assert!(catalog.get(id).is_none(), "{id} must not enter via insert");
        assert!(catalog.try_insert(info.clone()).is_err(), "{id} try_insert");
        assert!(catalog.upsert(info.clone()).is_none(), "{id} upsert");
        assert!(
            catalog.try_upsert(info).is_err(),
            "{id} try_upsert must report the error"
        );
        assert!(catalog.get(id).is_none(), "{id} must remain absent");
    }

    let mut invalid_effective = capabilities(4_000);
    invalid_effective.max_output_tokens = 8_000;
    let info = ModelInfo::new("effective", "custom", capabilities(4_000))
        .with_effective(invalid_effective);
    catalog.insert(info.clone());
    assert!(catalog.get("effective").is_none());
    assert!(catalog.try_insert(info).is_err());

    let valid = ModelInfo::new("valid", "custom", capabilities(4_000));
    catalog.insert(valid.clone());
    assert_eq!(catalog.get("valid"), Some(&valid));
}

#[test]
fn merge_document_skips_invalid_entries_and_try_merge_is_atomic() {
    let valid = ModelInfo::new("valid", "custom", capabilities(4_000));
    let invalid = ModelInfo::new("invalid", "custom", capabilities(0));
    let document = CatalogDocument {
        models: vec![valid.clone(), invalid.clone()],
    };

    let mut catalog = ModelCatalog::new();
    let stats = catalog.merge_document(&document);
    assert_eq!(
        stats,
        CatalogMergeStats {
            added: 1,
            replaced: 0
        }
    );
    assert_eq!(catalog.get("valid"), Some(&valid));
    assert!(catalog.get("invalid").is_none());

    let mut atomic = ModelCatalog::new();
    let error = atomic.try_merge_document(&document).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(
        atomic.is_empty(),
        "rejected document must not mutate catalog"
    );
}

#[tokio::test]
async fn refresh_from_url_rejects_invalid_capabilities_without_mutation() {
    let server = MockServer::start().await;
    let document = CatalogDocument {
        models: vec![
            ModelInfo::new("remote-valid", "remote", capabilities(4_000)),
            ModelInfo::new("remote-invalid", "remote", capabilities(0)),
        ],
    };
    let body = serde_json::to_vec(&document).unwrap();
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"bad-caps\"")
                .set_body_raw(body, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut catalog = ModelCatalog::builtin();
    let before: Vec<ModelInfo> = catalog.iter().cloned().collect();
    let mut cache = CatalogCacheState {
        etag: Some("\"old\"".into()),
        ..CatalogCacheState::default()
    };
    let cache_before = cache.clone();
    let error = catalog
        .refresh_from_url(
            &format!("{}/catalog.json", server.uri()),
            &reqwest::Client::new(),
            &mut cache,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(catalog.iter().cloned().collect::<Vec<_>>(), before);
    assert_eq!(cache, cache_before);
    server.verify().await;
}

#[test]
fn cache_state_ttl_freshness() {
    let fresh = CatalogCacheState {
        fetched_at_ms: Some(now_ms()),
        ..Default::default()
    };
    assert!(fresh.is_fresh(Duration::from_secs(3600)));
    assert!(!fresh.is_fresh(Duration::from_secs(0)));

    let stale = CatalogCacheState {
        fetched_at_ms: Some(now_ms().saturating_sub(10_000)),
        ..Default::default()
    };
    assert!(!stale.is_fresh(Duration::from_secs(1)));
    assert!(!CatalogCacheState::default().is_fresh(Duration::from_secs(3600)));
}
