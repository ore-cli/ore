//! Tests for gateway model discovery.
//!
//! These are written to fail against the behavior they replaced: a picker that
//! serves the static catalog no matter what the provider says. Where a weaker
//! assertion (a `contains`, a length check) would also pass against the static
//! catalog, the assertion here is on the exact merged list, in order.

use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_http_client::OutboundProxyPolicy;
use codex_models_manager::manager::StaticModelsManager;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;
use wiremock::matchers::query_param_is_missing;

use super::*;
use crate::provider::create_model_provider;
use codex_protocol::openai_models::ToolMode;

fn factory() -> HttpClientFactory {
    HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
}

fn discovered(id: &str) -> DiscoveredModel {
    DiscoveredModel {
        id: id.to_string(),
        display_name: None,
        context_window: None,
        reasoning_levels: None,
        default_reasoning_level: None,
    }
}

/// A static entry whose every interesting field differs from what synthesis
/// would produce, so "kept the static metadata" cannot pass by coincidence.
fn static_entry(slug: &str, priority: i32) -> ModelInfo {
    ModelInfo {
        display_name: format!("Curated {slug}"),
        description: Some(format!("the catalog description of {slug}")),
        default_reasoning_level: Some(ReasoningEffort::High),
        supported_reasoning_levels: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::High,
            description: "Thorough reasoning".to_string(),
        }],
        visibility: ModelVisibility::List,
        priority,
        context_window: Some(400_000),
        max_context_window: Some(400_000),
        ..model_info_from_slug(slug)
    }
}

/// The slugs a user is OFFERED.
///
/// A static entry the gateway did not list stays in the catalog carrying its
/// metadata, but hidden -- deleting it made `get_model_info` fall through to a
/// slug-shaped guess and hand a pinned model a context window its provider does
/// not have. These assertions are about the picker, so they filter to what the
/// picker shows.
fn slugs(models: &[ModelInfo]) -> Vec<&str> {
    models
        .iter()
        .filter(|model| model.visibility != ModelVisibility::Hide)
        .map(|model| model.slug.as_str())
        .collect()
}

/// Every slug in the catalog, visible or not — for assertions about metadata
/// retention rather than about the picker.
fn all_slugs(models: &[ModelInfo]) -> Vec<&str> {
    models.iter().map(|model| model.slug.as_str()).collect()
}

#[derive(Debug, Clone)]
enum FakeOutcome {
    Models(Vec<DiscoveredModel>),
    /// The list came back but its metadata did not: worth asking again.
    Incomplete(Vec<DiscoveredModel>),
    Failure,
}

#[derive(Debug)]
struct FakeDiscovery {
    outcome: FakeOutcome,
    calls: AtomicUsize,
}

impl FakeDiscovery {
    fn serving(ids: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            outcome: FakeOutcome::Models(ids.iter().map(|id| discovered(id)).collect()),
            calls: AtomicUsize::new(0),
        })
    }

    fn serving_models(models: Vec<DiscoveredModel>) -> Arc<Self> {
        Arc::new(Self {
            outcome: FakeOutcome::Models(models),
            calls: AtomicUsize::new(0),
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            outcome: FakeOutcome::Failure,
            calls: AtomicUsize::new(0),
        })
    }

    fn serving_incomplete(ids: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            outcome: FakeOutcome::Incomplete(ids.iter().map(|id| discovered(id)).collect()),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ModelListDiscovery for FakeDiscovery {
    fn discover(
        &self,
        _http_client_factory: HttpClientFactory,
    ) -> DiscoveryFuture<'_, Result<Discovered, DiscoveryError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let outcome = self.outcome.clone();
        Box::pin(async move {
            match outcome {
                FakeOutcome::Models(models) => Ok(Discovered {
                    models,
                    complete: true,
                }),
                FakeOutcome::Incomplete(models) => Ok(Discovered {
                    models,
                    complete: false,
                }),
                FakeOutcome::Failure => Err(DiscoveryError::new("gateway said no")),
            }
        })
    }
}

fn manager_over(
    static_models: Vec<ModelInfo>,
    discovery: Arc<dyn ModelListDiscovery>,
) -> DiscoveringModelsManager {
    DiscoveringModelsManager::new(
        Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            ModelsResponse {
                models: static_models,
            },
            codex_models_manager::ModelOrigin::Bundled,
        )),
        discovery,
        /*auth_manager*/ None,
    )
}

#[test]
fn a_discovered_slug_that_matches_a_static_entry_keeps_the_static_metadata() {
    let known = static_entry("gpt-5.3-codex", 0);

    let merged = merge_catalog(vec![known.clone()], &[discovered("gpt-5.3-codex")]);

    // Whole-struct equality: reasoning levels, context window, display name,
    // description and priority all have to survive discovery untouched.
    assert_eq!(merged, vec![known]);
}

#[test]
fn a_discovered_slug_the_catalog_does_not_know_is_still_selectable() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[DiscoveredModel {
            id: "qwen3-coder-480b".to_string(),
            display_name: Some("Qwen3 Coder 480B".to_string()),
            context_window: None,
            reasoning_levels: None,
            default_reasoning_level: None,
        }],
    );

    assert_eq!(slugs(&merged), vec!["qwen3-coder-480b"]);
    let synthesized = &merged[0];
    assert_eq!(synthesized.display_name, "Qwen3 Coder 480B");
    assert_eq!(
        synthesized.visibility,
        ModelVisibility::List,
        "a discovered model that is hidden from the picker was not discovered at all"
    );
    assert!(synthesized.supported_in_api);
    assert!(
        synthesized
            .model_messages
            .as_ref()
            .is_some_and(|messages| messages.instructions_template.is_some()),
        "a model with no instruction template would run with empty instructions"
    );
    assert_eq!(
        synthesized.description, None,
        "inheriting the template's description would describe a different model"
    );
    assert!(
        synthesized.supported_reasoning_levels.is_empty()
            && synthesized.default_reasoning_level.is_none(),
        "an unknown model must not be sent a reasoning parameter it may reject"
    );
}

#[test]
fn a_static_model_the_provider_does_not_serve_is_dropped() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0), static_entry("gpt-5.1", 1)],
        &[discovered("gpt-5.1")],
    );

    assert_eq!(
        slugs(&merged),
        vec!["gpt-5.1"],
        "a curated gateway's omission is the whole signal"
    );
}

#[test]
fn known_models_keep_catalog_order_and_unknown_ones_follow() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0), static_entry("gpt-5.1", 1)],
        // Deliberately listed with the unknown model first and the catalog's
        // default model last.
        &[
            discovered("local-llama"),
            discovered("gpt-5.1"),
            discovered("gpt-5.3-codex"),
        ],
    );

    assert_eq!(
        slugs(&merged),
        vec!["gpt-5.3-codex", "gpt-5.1", "local-llama"]
    );
}

#[test]
fn a_namespaced_gateway_id_inherits_the_metadata_of_the_model_it_proxies() {
    let known = static_entry("gpt-5.3-codex", 0);

    let merged = merge_catalog(vec![known.clone()], &[discovered("openai/gpt-5.3-codex")]);

    assert_eq!(
        merged,
        vec![ModelInfo {
            // The wire needs the gateway's id...
            slug: "openai/gpt-5.3-codex".to_string(),
            // ...and everything else stays the metadata we trust.
            ..known
        }]
    );
}

#[test]
fn a_repeated_id_is_listed_once() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.1", 0)],
        &[discovered("gpt-5.1"), discovered("gpt-5.1")],
    );

    assert_eq!(slugs(&merged), vec!["gpt-5.1"]);
}

#[tokio::test]
async fn an_offline_listing_never_reaches_the_provider() {
    let discovery = FakeDiscovery::serving(&["gateway-only"]);
    let manager = manager_over(
        vec![static_entry("gpt-5.1", 0)],
        Arc::clone(&discovery) as _,
    );

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Offline, factory())
        .await;

    assert_eq!(
        discovery.calls(),
        0,
        "offline promised not to send anything"
    );
    assert_eq!(slugs(&catalog.models), vec!["gpt-5.1"]);
}

#[tokio::test]
async fn an_online_listing_serves_what_the_provider_lists() {
    let discovery = FakeDiscovery::serving(&["gpt-5.1", "gateway-only"]);
    let manager = manager_over(
        vec![static_entry("gpt-5.1", 0)],
        Arc::clone(&discovery) as _,
    );

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(discovery.calls(), 1);
    assert_eq!(slugs(&catalog.models), vec!["gpt-5.1", "gateway-only"]);
}

#[tokio::test]
async fn a_failed_discovery_yields_exactly_the_static_catalog() {
    let static_models = vec![static_entry("gpt-5.3-codex", 0), static_entry("gpt-5.1", 1)];
    let manager = manager_over(static_models.clone(), FakeDiscovery::failing());

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, static_models);
}

#[tokio::test]
async fn a_provider_that_lists_nothing_yields_the_static_catalog() {
    let static_models = vec![static_entry("gpt-5.1", 0)];
    let manager = manager_over(static_models.clone(), FakeDiscovery::serving(&[]));

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        catalog.models, static_models,
        "an empty picker is worse than a stale one"
    );
}

#[tokio::test]
async fn a_later_failure_does_not_leave_the_picker_disagreeing_with_itself() {
    let static_models = vec![static_entry("gpt-5.1", 0)];
    let discovery = Arc::new(SequencedDiscovery::new(vec![
        FakeOutcome::Models(vec![discovered("gateway-only")]),
        FakeOutcome::Failure,
    ]));
    let manager = manager_over(static_models.clone(), Arc::clone(&discovery) as _);

    let merged = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;
    assert_eq!(slugs(&merged.models), vec!["gateway-only"]);

    let fallback = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(fallback.models, static_models);
    assert_eq!(
        manager.get_remote_models().await,
        static_models,
        "metadata lookups must see the same catalog the picker does"
    );
}

/// Discovery that answers differently on each call, for state-over-time checks.
#[derive(Debug)]
struct SequencedDiscovery {
    outcomes: Mutex<std::collections::VecDeque<FakeOutcome>>,
}

impl SequencedDiscovery {
    fn new(outcomes: Vec<FakeOutcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes.into()),
        }
    }
}

impl ModelListDiscovery for SequencedDiscovery {
    fn discover(
        &self,
        _http_client_factory: HttpClientFactory,
    ) -> DiscoveryFuture<'_, Result<Discovered, DiscoveryError>> {
        let outcome = self
            .outcomes
            .lock()
            .expect("sequenced discovery lock should not be poisoned")
            .pop_front()
            .unwrap_or(FakeOutcome::Failure);
        Box::pin(async move {
            match outcome {
                FakeOutcome::Models(models) => Ok(Discovered {
                    models,
                    complete: true,
                }),
                FakeOutcome::Incomplete(models) => Ok(Discovered {
                    models,
                    complete: false,
                }),
                FakeOutcome::Failure => Err(DiscoveryError::new("gateway said no")),
            }
        })
    }
}

#[tokio::test]
async fn a_cached_listing_does_not_ask_twice() {
    let discovery = FakeDiscovery::serving(&["gateway-only"]);
    let manager = manager_over(
        vec![static_entry("gpt-5.1", 0)],
        Arc::clone(&discovery) as _,
    );

    for _ in 0..3 {
        let catalog = manager
            .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
            .await;
        assert_eq!(slugs(&catalog.models), vec!["gateway-only"]);
    }

    assert_eq!(discovery.calls(), 1);
}

#[tokio::test]
async fn the_picker_lists_discovered_models() {
    let discovery = FakeDiscovery::serving(&["gpt-5.1", "gateway-only"]);
    let manager = manager_over(vec![static_entry("gpt-5.1", 0)], discovery);

    let presets = manager
        .list_models(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        presets
            .iter()
            .map(|preset| preset.model.as_str())
            .collect::<Vec<_>>(),
        vec!["gpt-5.1", "gateway-only"],
        "the merged catalog has to survive preset filtering to be selectable"
    );
}

fn gateway_provider_info(base_url: &str) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "litellm".to_string(),
        base_url: Some(base_url.to_string()),
        wire_api: WireApi::Chat,
        requires_openai_auth: false,
        experimental_bearer_token: Some("gateway-token".to_string().into()),
        ..ModelProviderInfo::default()
    }
}

fn anthropic_gateway_info(base_url: &str) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "anthropic".to_string(),
        base_url: Some(base_url.to_string()),
        wire_api: WireApi::Anthropic,
        requires_openai_auth: false,
        experimental_bearer_token: Some("gateway-token".to_string().into()),
        ..ModelProviderInfo::default()
    }
}

/// The catalog the provider would serve with no discovery at all: `Offline`
/// never opens a socket, so this is the static list by construction.
async fn static_catalog_of(manager: &SharedModelsManager) -> Vec<ModelInfo> {
    manager
        .raw_model_catalog(RefreshStrategy::Offline, factory())
        .await
        .models
}

#[tokio::test]
async fn an_openai_compatible_gateway_list_decides_which_models_are_offered() {
    let server = MockServer::start().await;
    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);
    let static_models = static_catalog_of(&manager).await;
    // The first model the PICKER would show, not the first the catalog holds.
    // `slugs()` drops hidden entries, so a `Hide` model here compares a filtered
    // actual against an unfiltered expectation and fails on a fixture detail --
    // which is what rust-v0.153.1 did by adding `gpt-6-astra`, visibility `hide`,
    // as the first entry in models.json.
    let known_model = static_models
        .iter()
        .find(|model| model.visibility != ModelVisibility::Hide)
        .cloned()
        .expect("the bundled catalog has a visible model");
    let known = known_model.slug.clone();

    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer gateway-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [
                {"id": "gateway-only-model", "object": "model"},
                {"id": known, "object": "model"},
                {"id": "text-embedding-3-large", "object": "embedding"},
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        slugs(&catalog.models),
        vec![known.as_str(), "gateway-only-model"],
        "non-model entries are ignored and the gateway's list is the catalog"
    );
    // Whole-struct equality but for the fields the merge is entitled to clear:
    // the bundled entry is an OpenAI model, so it arrives with responses-lite
    // and a code-mode-only tool mode, neither of which a gateway can serve.
    assert_eq!(
        catalog.models.first(),
        Some(&ModelInfo {
            use_responses_lite: false,
            tool_mode: None,
            ..known_model.clone()
        }),
        "a listed model keeps its catalog metadata"
    );
}

#[tokio::test]
async fn an_anthropic_gateway_list_is_read_with_the_credential_that_wire_expects() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        // The Messages API does not read `Authorization`.
        .and(header("x-api-key", "gateway-token"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "claude-opus-5", "display_name": "Claude Opus 5", "type": "model"},
                {"id": "claude-neue-9", "display_name": "Claude Neue 9", "type": "model"},
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = create_model_provider(
        anthropic_gateway_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);
    let static_models = static_catalog_of(&manager).await;

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        slugs(&catalog.models),
        vec!["claude-opus-5", "claude-neue-9"],
        "the shipped Claude catalog is longer than this; only what the gateway serves is offered"
    );
    assert!(
        static_models.len() > slugs(&catalog.models).len(),
        "this gateway is curated, so discovery must have narrowed what is OFFERED. \
         The unlisted entries remain in the catalog, hidden, so a model the user \
         pinned keeps its real metadata instead of falling through to a \
         slug-shaped guess."
    );
    assert_eq!(
        catalog.models[0].display_name, "Claude Opus 5",
        "a listed model keeps its catalog metadata"
    );
    assert!(
        !catalog.models[0].supported_reasoning_levels.is_empty(),
        "the static reasoning levels are the point of keeping static metadata"
    );
    assert_eq!(catalog.models[1].display_name, "Claude Neue 9");
}

#[tokio::test]
async fn a_gateway_without_a_models_endpoint_keeps_the_static_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);
    let static_models = static_catalog_of(&manager).await;

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, static_models);
    assert!(!catalog.models.is_empty());
}

#[tokio::test]
async fn a_gateway_that_answers_with_nonsense_keeps_the_static_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("<html><body>login required</body></html>"),
        )
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);
    let static_models = static_catalog_of(&manager).await;

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, static_models);
}

#[tokio::test]
async fn a_json_body_that_is_not_a_model_list_keeps_the_static_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"error": "unauthorized"})))
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);
    let static_models = static_catalog_of(&manager).await;

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, static_models);
}

#[tokio::test]
async fn a_gateway_that_never_answers_keeps_the_static_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_json(json!({"data": [{"id": "never-arrives", "object": "model"}]})),
        )
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let static_models = static_catalog_of(&provider.models_manager_without_cache(None)).await;
    let manager = DiscoveringModelsManager::new(
        Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            ModelsResponse {
                models: static_models.clone(),
            },
            codex_models_manager::ModelOrigin::Bundled,
        )),
        Arc::new(ProviderModelListDiscovery::with_timeout(
            provider,
            Duration::from_millis(250),
        )),
        /*auth_manager*/ None,
    );

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, static_models);
}

#[tokio::test]
async fn a_catalog_pinned_in_config_is_not_second_guessed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "gateway-only-model", "object": "model"}]
        })))
        .expect(0)
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let pinned = ModelsResponse {
        models: vec![static_entry("only-this-one", 0)],
    };

    let catalog = provider
        .models_manager_without_cache(Some(pinned.clone()))
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, pinned.models);
}

/// This provider resolves to the ambient ChatGPT auth; reading that as
/// first-party served the bundled catalog instead of the gateway's list.
#[tokio::test]
async fn a_signed_in_user_still_gets_the_gateways_model_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(query_param(
            "client_version",
            codex_models_manager::client_version_to_whole(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": []
        })))
        // Upstream refreshes this catalog for an API-key provider only when its
        // own api_key_model_discovery is on; the gateway listing is what is tested.
        .expect(0..=1)
        .mount(&server)
        .await;
    // Discovery sends no `client_version`, so this mock matches its request and
    // nothing else.
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(query_param_is_missing("client_version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "gateway-only-model", "object": "model"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    );

    let catalog = provider
        .models_manager_without_cache(/*config_model_catalog*/ None)
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        slugs(&catalog.models),
        vec!["gateway-only-model"],
        "the gateway's own list must decide the picker, signed in or not"
    );
}

#[test]
fn the_first_party_provider_is_left_exactly_as_it_was() {
    let provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        /*auth_manager*/ None,
    );

    let wrapped = with_model_discovery(Arc::clone(&provider));

    assert!(
        Arc::ptr_eq(&provider, &wrapped),
        "the Codex backend already serves an authoritative catalog"
    );
}

#[tokio::test]
async fn discovery_does_not_change_anything_else_about_a_provider() {
    let info = anthropic_gateway_info("http://127.0.0.1:1");
    let undecorated: SharedModelProvider = Arc::new(crate::anthropic::AnthropicModelProvider::new(
        info.clone(),
        /*auth_manager*/ None,
    ));
    let decorated = create_model_provider(info, /*auth_manager*/ None);

    assert!(
        !Arc::ptr_eq(&undecorated, &decorated),
        "this provider is supposed to be discovering"
    );
    assert_eq!(decorated.capabilities(), undecorated.capabilities());
    assert_eq!(
        decorated.approval_review_preferred_model(),
        undecorated.approval_review_preferred_model()
    );
    assert_eq!(
        decorated.memory_extraction_preferred_model(),
        undecorated.memory_extraction_preferred_model()
    );
    assert_eq!(
        decorated.memory_consolidation_preferred_model(),
        undecorated.memory_consolidation_preferred_model()
    );
    assert_eq!(decorated.info().wire_api, undecorated.info().wire_api);
    assert_eq!(decorated.info().base_url, undecorated.info().base_url);
    assert_eq!(decorated.account_state(), undecorated.account_state());
    assert_eq!(
        decorated.supports_attestation(),
        undecorated.supports_attestation()
    );
}

/// A provider that cannot be reached at all must still produce a picker.
#[tokio::test]
async fn an_unreachable_provider_keeps_the_static_catalog() {
    let provider = create_model_provider(
        // Port 1 is never listening.
        gateway_provider_info("http://127.0.0.1:1/v1"),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);
    let static_models = static_catalog_of(&manager).await;

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(catalog.models, static_models);
    assert!(!catalog.models.is_empty());
}

#[test]
fn a_gemini_list_entry_loses_its_models_prefix() {
    // Google's ListModels names every entry `models/<slug>`. Keeping the prefix
    // sent `models/models/<slug>:streamGenerateContent` on the wire AND missed the
    // prefix-keyed facts table, cutting max_output_tokens from 65536 to the
    // unknown-model default of 8192 on every turn.
    let payload: DiscoveryPayload = serde_json::from_str(
        r#"{"models":[{"name":"models/gemini-2.5-pro","displayName":"Gemini 2.5 Pro"}]}"#,
    )
    .expect("parses");
    let models = payload.into_models();
    assert_eq!(models.len(), 1);
    assert_eq!(
        models[0].id, "gemini-2.5-pro",
        "the models/ prefix must be stripped"
    );
    assert_eq!(
        models[0].display_name.as_deref(),
        Some("Gemini 2.5 Pro"),
        "Gemini sends camelCase displayName; without the alias the picker shows the raw id"
    );
}

#[test]
fn a_namespaced_gateway_id_keeps_its_namespace() {
    // The other side of the prefix rule: `anthropic/claude-opus-5` is exactly what
    // LiteLLM accepts on the wire and must survive verbatim.
    let payload: DiscoveryPayload =
        serde_json::from_str(r#"{"data":[{"id":"anthropic/claude-opus-5"}]}"#).expect("parses");
    let models = payload.into_models();
    assert_eq!(models[0].id, "anthropic/claude-opus-5");
}

#[tokio::test]
async fn a_model_the_gateway_stopped_listing_keeps_its_metadata() {
    // LM Studio lists only the models it has LOADED, so a pinned model leaves the
    // list the moment it is unloaded -- and a resumed thread can carry a slug the
    // gateway no longer serves. The model must leave the PICKER (that omission is
    // the curated gateway's whole signal) while its metadata stays resolvable:
    // otherwise get_model_info guesses from the slug and hands a 128k model an
    // OpenAI-shaped 272k window, so auto-compaction sizes against a limit the
    // provider does not have and the turn fails instead of compacting.
    let static_models = vec![
        static_entry("kept-model", 1),
        static_entry("unloaded-model", 2),
    ];
    let manager = manager_over(static_models, FakeDiscovery::serving(&["kept-model"]));

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;
    assert_eq!(
        slugs(&catalog.models),
        vec!["kept-model"],
        "the gateway's list decides what is offered"
    );

    let info = manager
        .get_model_info("unloaded-model", &ModelsManagerConfig::default())
        .await;
    assert_eq!(
        info.context_window,
        Some(400_000),
        "a model the gateway stopped listing keeps its real limits, not a slug-shaped guess"
    );
    assert_eq!(info.display_name, "Curated unloaded-model");
    assert_ne!(
        info.origin,
        codex_models_manager::ModelOrigin::Synthetic,
        "resolving it must not be recorded as a metadata fallback"
    );
}

#[tokio::test]
async fn an_unreachable_gateway_is_not_re_probed_on_every_session() {
    // Failure clears `merged`, and OnlineIfUncached only short-circuits on a
    // present value -- so without remembering the failure an unreachable gateway
    // cost the full discovery timeout on EVERY root thread start, forever.
    let discovery = FakeDiscovery::failing();
    let manager = manager_over(
        vec![static_entry("kept-model", 1)],
        Arc::clone(&discovery) as _,
    );

    for _ in 0..3 {
        let catalog = manager
            .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
            .await;
        assert_eq!(slugs(&catalog.models), vec!["kept-model"]);
    }

    assert_eq!(
        discovery.calls(),
        1,
        "a remembered failure must not be re-probed by every session"
    );
}

#[tokio::test]
async fn an_explicit_refresh_retries_after_a_failure() {
    // The negative cache must never make a failure permanent.
    let discovery = FakeDiscovery::failing();
    let manager = manager_over(
        vec![static_entry("kept-model", 1)],
        Arc::clone(&discovery) as _,
    );

    manager
        .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
        .await;
    manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        discovery.calls(),
        2,
        "an explicit Online refresh is the user asking again and must re-probe"
    );
}

#[test]
fn a_synthesized_model_takes_the_context_window_the_gateway_published() {
    // Without this the window is inherited from whichever model happens to sort
    // first in the static catalog, so a 204k gateway model was handed an
    // OpenAI-shaped 400k budget and the first oversized turn was rejected by the
    // provider instead of compacted by us.
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[DiscoveredModel {
            id: "Qwen3.8-27B".to_string(),
            display_name: None,
            context_window: Some(204_800),
            reasoning_levels: None,
            default_reasoning_level: None,
        }],
    );

    let synthesized = &merged[0];
    assert_eq!(synthesized.slug, "Qwen3.8-27B");
    assert_eq!(synthesized.context_window, Some(204_800));
    assert_eq!(synthesized.max_context_window, Some(204_800));
    assert_eq!(
        synthesized.resolved_context_window(),
        Some(204_800),
        "the published budget must win over the template's"
    );
    assert_eq!(
        synthesized.auto_compact_token_limit, None,
        "an absolute limit derived from the template's window would compact at the wrong point"
    );
}

#[test]
fn a_synthesized_model_without_a_published_window_still_borrows_one() {
    // The pre-existing fallback: a gateway that publishes no budget is no worse
    // off than before, and must not end up with no window at all.
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[discovered("mystery-model")],
    );

    assert_eq!(merged[0].context_window, Some(400_000));
}

#[test]
fn a_curated_slug_ignores_the_window_the_gateway_published() {
    // Existence comes from the gateway, metadata from the catalog. A gateway
    // that misreports a known model must not be able to resize it.
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[DiscoveredModel {
            id: "gpt-5.3-codex".to_string(),
            display_name: None,
            context_window: Some(8_192),
            reasoning_levels: None,
            default_reasoning_level: None,
        }],
    );

    assert_eq!(merged[0].context_window, Some(400_000));
}

#[test]
fn the_published_window_is_read_from_either_spelling() {
    let payload: DiscoveryPayload = serde_json::from_str(
        r#"{"data":[
             {"id":"litellm-style","max_input_tokens":204800},
             {"id":"openrouter-style","context_length":131072},
             {"id":"no-window"}
           ]}"#,
    )
    .expect("parses");
    let models = payload.into_models();

    assert_eq!(models[0].context_window, Some(204_800));
    assert_eq!(models[1].context_window, Some(131_072));
    assert_eq!(models[2].context_window, None);
}

#[test]
fn a_non_positive_published_window_is_discarded() {
    // Taking a zero would drive the derived auto-compaction threshold to zero.
    let payload: DiscoveryPayload =
        serde_json::from_str(r#"{"data":[{"id":"broken","max_input_tokens":0}]}"#).expect("parses");

    assert_eq!(payload.into_models()[0].context_window, None);
}

#[test]
fn an_unknown_entry_field_does_not_cost_the_whole_list() {
    // LiteLLM decorates entries with `mode`, `owned_by` and `created`; a strict
    // parser would reject the list and fall back to the static catalog.
    let payload: DiscoveryPayload = serde_json::from_str(
        r#"{"data":[{"id":"Qwen3.8-27B","object":"model","created":1677610602,
             "owned_by":"openai","mode":"chat","max_input_tokens":204800}]}"#,
    )
    .expect("parses");
    let models = payload.into_models();

    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "Qwen3.8-27B");
    assert_eq!(models[0].context_window, Some(204_800));
}

/// Responses-lite prefixes an `additional_tools` item only the Codex backend
/// parses. vLLM 500s on it, and LiteLLM then cools the deployment down and
/// serves 429 to everything, so a whole session fails on a healthy gateway.
#[test]
fn no_gateway_model_is_served_in_responses_lite_mode() {
    // Set on the entry itself: the shared fixture leaves it clear, and three
    // tests assert whole-struct equality against that fixture.
    let lite = ModelInfo {
        use_responses_lite: true,
        tool_mode: Some(ToolMode::CodeModeOnly),
        ..static_entry("gpt-5.3-codex", 0)
    };

    // A known slug carries the flag directly; an unknown one inherits it from
    // the template. Both must come back clear.
    let merged = merge_catalog(
        vec![lite],
        &[discovered("gpt-5.3-codex"), discovered("Qwen3.8-27B")],
    );

    assert_eq!(merged.len(), 2);
    for model in &merged {
        assert!(
            !model.use_responses_lite,
            "{} would send additional_tools to a gateway",
            model.slug
        );
        assert_eq!(
            model.tool_mode, None,
            "{} keeps a code-mode-only tool mode a gateway host may not support",
            model.slug
        );
    }
}

#[test]
fn reasoning_levels_a_gateway_declares_reach_a_synthesized_model() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[DiscoveredModel {
            id: "Qwen3.8-27B".to_string(),
            display_name: None,
            context_window: None,
            reasoning_levels: Some(vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::XHigh,
            ]),
            default_reasoning_level: Some(ReasoningEffort::XHigh),
        }],
    );

    let synthesized = &merged[0];
    let efforts: Vec<_> = synthesized
        .supported_reasoning_levels
        .iter()
        .map(|preset| preset.effort.clone())
        .collect();
    assert_eq!(
        efforts,
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::XHigh
        ],
        "exactly the declared set, in the declared order -- no `high` invented"
    );
    assert_eq!(
        synthesized.default_reasoning_level,
        Some(ReasoningEffort::XHigh)
    );
}

#[test]
fn a_synthesized_model_without_declared_levels_offers_none() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[discovered("mystery-model")],
    );

    assert!(merged[0].supported_reasoning_levels.is_empty());
    assert_eq!(merged[0].default_reasoning_level, None);
}

#[test]
fn a_curated_slug_ignores_the_levels_the_gateway_declares() {
    let known = static_entry("gpt-5.3-codex", 0);
    let merged = merge_catalog(
        vec![known.clone()],
        &[DiscoveredModel {
            id: "gpt-5.3-codex".to_string(),
            display_name: None,
            context_window: None,
            reasoning_levels: Some(vec![ReasoningEffort::Low]),
            default_reasoning_level: Some(ReasoningEffort::Low),
        }],
    );

    assert_eq!(
        merged[0].supported_reasoning_levels,
        known.supported_reasoning_levels
    );
    assert_eq!(
        merged[0].default_reasoning_level,
        known.default_reasoning_level
    );
}

#[test]
fn model_info_is_read_into_declared_levels() {
    let payload: InfoPayload = serde_json::from_str(
        r#"{"data":[
             {"model_name":"Qwen3.8-27B","model_info":{
                "max_input_tokens":204800,
                "reasoning_effort_levels":["low","medium","xhigh"],
                "default_reasoning_effort":"xhigh"}},
             {"model_name":"no-levels","model_info":{"max_input_tokens":8192}},
             {"model_name":"stated-none","model_info":{"reasoning_effort_levels":[]}},
             {"model_name":"odd-default","model_info":{
                "reasoning_effort_levels":["low"],
                "default_reasoning_effort":"high"}},
             {"model_name":"vendor-level","model_info":{
                "reasoning_effort_levels":["deep",""]}}
           ]}"#,
    )
    .expect("parses");
    let models = payload.into_models();

    assert_eq!(models[0].id, "Qwen3.8-27B");
    assert_eq!(models[0].context_window, Some(204_800));
    assert_eq!(
        models[0].reasoning_levels,
        Some(vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::XHigh
        ])
    );
    assert_eq!(
        models[0].default_reasoning_level,
        Some(ReasoningEffort::XHigh)
    );
    assert_eq!(models[1].reasoning_levels, None, "absent is not stated");
    assert_eq!(models[2].reasoning_levels, Some(vec![]), "empty is stated");
    assert_eq!(
        models[3].default_reasoning_level, None,
        "a default outside the declared set is dropped, not sent"
    );
    assert_eq!(
        models[4].reasoning_levels,
        Some(vec![ReasoningEffort::Custom("deep".to_string())]),
        "an unknown effort is kept verbatim and an empty one is skipped"
    );
}

#[tokio::test]
async fn a_gateway_without_a_models_endpoint_is_listed_from_model_info() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/model/info"))
        .and(header("authorization", "Bearer gateway-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"model_name": "info-only-model", "model_info": {"max_input_tokens": 32000}},
                {"model_name": "another", "model_info": {}}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let catalog = provider
        .models_manager_without_cache(/*config_model_catalog*/ None)
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(slugs(&catalog.models), vec!["info-only-model", "another"]);
    assert_eq!(catalog.models[0].context_window, Some(32_000));
}

#[tokio::test]
async fn model_info_enriches_a_list_the_gateway_already_served() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "Qwen3.8-27B", "object": "model"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/model/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"model_name": "Qwen3.8-27B", "model_info": {
                    "max_input_tokens": 204800,
                    "reasoning_effort_levels": ["low", "medium", "xhigh"],
                    "default_reasoning_effort": "xhigh"}},
                {"model_name": "not-in-the-list", "model_info": {}}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let catalog = provider
        .models_manager_without_cache(/*config_model_catalog*/ None)
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;

    assert_eq!(
        slugs(&catalog.models),
        vec!["Qwen3.8-27B"],
        "/models decides membership; /model/info does not add to it"
    );
    let qwen = &catalog.models[0];
    assert_eq!(qwen.context_window, Some(204_800));
    let efforts: Vec<_> = qwen
        .supported_reasoning_levels
        .iter()
        .map(|preset| preset.effort.clone())
        .collect();
    assert_eq!(
        efforts,
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::XHigh
        ]
    );
    assert_eq!(qwen.default_reasoning_level, Some(ReasoningEffort::XHigh));
}

fn efforts(model: &ModelInfo) -> Vec<ReasoningEffort> {
    model
        .supported_reasoning_levels
        .iter()
        .map(|preset| preset.effort.clone())
        .collect()
}

#[test]
fn a_claude_id_on_an_openai_wire_borrows_the_anthropic_catalogs_levels() {
    // The static catalog here is the OpenAI-shaped one an OpenAI-compatible
    // provider carries; nothing in it matches a Claude id.
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[
            discovered("openrouter/anthropic/claude-sonnet-5"),
            discovered("openrouter/anthropic/claude-haiku-4-5"),
        ],
    );

    let sonnet = &merged[0];
    assert_eq!(
        efforts(sonnet),
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ],
        "the levels the anthropic wire would serve for this slug"
    );
    assert_eq!(sonnet.default_reasoning_level, Some(ReasoningEffort::High));
    assert!(
        efforts(&merged[1]).is_empty(),
        "haiku has no curated levels; borrowing must not invent any"
    );
}

#[test]
fn levels_the_gateway_declares_outrank_the_sibling_catalog() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[DiscoveredModel {
            id: "openrouter/anthropic/claude-sonnet-5".to_string(),
            display_name: None,
            context_window: None,
            reasoning_levels: Some(vec![ReasoningEffort::Low]),
            default_reasoning_level: Some(ReasoningEffort::Low),
        }],
    );

    assert_eq!(efforts(&merged[0]), vec![ReasoningEffort::Low]);
    assert_eq!(
        merged[0].default_reasoning_level,
        Some(ReasoningEffort::Low)
    );
}

#[test]
fn an_id_no_catalog_knows_still_gets_no_levels() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[discovered("Qwen3.5-9B")],
    );
    assert!(efforts(&merged[0]).is_empty());
    assert_eq!(merged[0].default_reasoning_level, None);
}

#[test]
fn enrich_fills_from_model_info_without_changing_membership() {
    let list = vec![
        discovered("a"),
        DiscoveredModel {
            context_window: Some(1_000),
            ..discovered("b")
        },
    ];
    let info = vec![
        DiscoveredModel {
            id: "a".to_string(),
            display_name: None,
            context_window: Some(64_000),
            reasoning_levels: Some(vec![ReasoningEffort::Low]),
            default_reasoning_level: Some(ReasoningEffort::Low),
        },
        DiscoveredModel {
            context_window: Some(2_000),
            ..discovered("b")
        },
        discovered("only-in-info"),
    ];

    let merged = enrich(list, info);

    assert_eq!(
        merged.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(merged[0].context_window, Some(64_000));
    assert_eq!(merged[0].reasoning_levels, Some(vec![ReasoningEffort::Low]));
    assert_eq!(
        merged[0].default_reasoning_level,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(
        merged[1].context_window,
        Some(1_000),
        "the list's own value is not overwritten"
    );
}

#[test]
fn a_version_written_with_dots_still_matches_a_catalog_that_uses_dashes() {
    // OpenRouter spells the version `4.6`; ore's Anthropic catalog spells it
    // `4-6`. Both spellings, and the dashed one, must reach the same entry.
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[
            discovered("openrouter/anthropic/claude-sonnet-4.6"),
            discovered("openrouter/anthropic/claude-sonnet-4-6"),
            discovered("claude-opus-4.8"),
        ],
    );

    let sonnet = vec![
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::Max,
    ];
    let opus = vec![
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
    ];
    assert_eq!(efforts(&merged[0]), sonnet, "dotted spelling");
    assert_eq!(efforts(&merged[1]), sonnet, "dashed spelling");
    assert_eq!(efforts(&merged[2]), opus, "dotted, no namespace");
}

#[test]
fn folding_the_separator_does_not_invent_a_match() {
    let merged = merge_catalog(
        vec![static_entry("gpt-5.3-codex", 0)],
        &[discovered("openrouter/anthropic/claude-sonnet-9.9")],
    );
    assert!(efforts(&merged[0]).is_empty());
}

#[tokio::test]
async fn an_incomplete_probe_is_asked_again_on_the_next_uncached_listing() {
    let discovery = FakeDiscovery::serving_incomplete(&["gateway-model"]);
    let manager = manager_over(vec![static_entry("gpt-5.3-codex", 0)], discovery.clone());

    for _ in 0..2 {
        let catalog = manager
            .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
            .await;
        assert_eq!(slugs(&catalog.models), vec!["gateway-model"]);
    }

    assert_eq!(
        discovery.calls(),
        2,
        "a merge missing its metadata must not pin the session"
    );
}

#[tokio::test]
async fn an_offline_listing_still_serves_an_incomplete_merge() {
    let discovery = FakeDiscovery::serving_incomplete(&["gateway-model"]);
    let manager = manager_over(vec![static_entry("gpt-5.3-codex", 0)], discovery.clone());

    manager
        .raw_model_catalog(RefreshStrategy::Online, factory())
        .await;
    let offline = manager
        .raw_model_catalog(RefreshStrategy::Offline, factory())
        .await;

    assert_eq!(slugs(&offline.models), vec!["gateway-model"]);
    assert_eq!(discovery.calls(), 1, "Offline must not open a socket");
}

#[tokio::test]
async fn a_transient_model_info_failure_is_retried_and_then_enriches() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "Qwen3.8-27B", "object": "model"}]
        })))
        .expect(2)
        .mount(&server)
        .await;
    // First answer: the endpoint exists and fails. Second: it works.
    Mock::given(method("GET"))
        .and(path("/model/info"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/model/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"model_name": "Qwen3.8-27B", "model_info": {
                "reasoning_effort_levels": ["low", "xhigh"],
                "default_reasoning_effort": "xhigh"}}]
        })))
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);

    let first = manager
        .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
        .await;
    assert_eq!(slugs(&first.models), vec!["Qwen3.8-27B"]);
    assert!(
        efforts(&first.models[0]).is_empty(),
        "nothing invented on failure"
    );

    let second = manager
        .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
        .await;
    assert_eq!(
        efforts(&second.models[0]),
        vec![ReasoningEffort::Low, ReasoningEffort::XHigh],
        "the uncached listing asked again and picked the levels up"
    );
}

#[tokio::test]
async fn a_gateway_without_model_info_is_not_asked_again() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "gateway-model", "object": "model"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/model/info"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    let provider = create_model_provider(
        gateway_provider_info(&server.uri()),
        /*auth_manager*/ None,
    );
    let manager = provider.models_manager_without_cache(/*config_model_catalog*/ None);

    for _ in 0..2 {
        let catalog = manager
            .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
            .await;
        assert_eq!(slugs(&catalog.models), vec!["gateway-model"]);
    }
}

#[tokio::test]
async fn a_model_with_no_patch_tool_gets_apply_patch_on_the_wires_ore_encodes() {
    let without_patch = ModelInfo {
        apply_patch_tool_type: None,
        ..static_entry("gateway-model", 1)
    };
    for (wire_api, expected) in [
        (WireApi::Chat, Some(ApplyPatchToolType::Freeform)),
        (WireApi::Anthropic, Some(ApplyPatchToolType::Freeform)),
        (WireApi::Gemini, Some(ApplyPatchToolType::Freeform)),
        (WireApi::Responses, None),
    ] {
        let manager = manager_over(
            vec![without_patch.clone()],
            FakeDiscovery::serving(&["gateway-model"]),
        )
        .with_wire(wire_api);

        let info = manager
            .get_model_info("gateway-model", &ModelsManagerConfig::default())
            .await;

        assert_eq!(info.apply_patch_tool_type, expected, "{wire_api:?}");
    }
}

#[test]
fn a_model_the_gateway_describes_is_not_fallback_metadata() {
    let template = static_entry("provider-default", 0);
    let described = DiscoveredModel {
        context_window: Some(262_144),
        ..discovered("Qwen3.8-27B")
    };

    let guessed = guessed_metadata(&[template], &[described, discovered("undescribed")]);

    assert!(!guessed.contains("Qwen3.8-27B"));
    assert!(guessed.contains("undescribed"));
}

#[tokio::test]
async fn a_model_the_gateway_does_not_describe_resolves_as_synthetic() {
    // Core reads Synthetic as "unknown model": a per-turn warning, and no use
    // as a subagent, review or guardian model. A described model must escape
    // that; an undescribed one must not.
    let described = DiscoveredModel {
        context_window: Some(262_144),
        ..discovered("described")
    };
    let manager = manager_over(
        vec![static_entry("provider-default", 0)],
        FakeDiscovery::serving_models(vec![described, discovered("undescribed")]),
    );
    let catalog = manager
        .model_catalog_with_origins(RefreshStrategy::Online, factory())
        .await;
    let origin_of = |slug: &str| {
        catalog
            .iter()
            .find(|entry| entry.model.slug == slug)
            .map(|entry| entry.origin)
    };
    assert_eq!(
        origin_of("described"),
        Some(codex_models_manager::ModelOrigin::Provider)
    );
    assert_eq!(
        origin_of("undescribed"),
        Some(codex_models_manager::ModelOrigin::Synthetic)
    );

    let config = ModelsManagerConfig::default();
    assert_eq!(
        manager.get_model_info("described", &config).await.origin,
        codex_models_manager::ModelOrigin::Provider
    );
    assert_eq!(
        manager.get_model_info("undescribed", &config).await.origin,
        codex_models_manager::ModelOrigin::Synthetic
    );
}

/// A gateway model whose only metadata is the window the gateway publishes, as
/// a vLLM deployment behind LiteLLM is.
fn published(id: &str, window: i64) -> DiscoveredModel {
    DiscoveredModel {
        context_window: Some(window),
        ..discovered(id)
    }
}

async fn assert_resolves_published_window(manager: &DiscoveringModelsManager, when: &str) {
    let info = manager
        .get_model_info("gateway-only", &ModelsManagerConfig::default())
        .await;
    assert_eq!(
        info.context_window,
        Some(1_048_576),
        "{when}: the window the gateway published, not the 272k slug guess"
    );
    assert_ne!(
        info.origin,
        codex_models_manager::ModelOrigin::Synthetic,
        "{when}: must not be reported as missing metadata"
    );
}

#[tokio::test]
async fn a_turns_auth_refresh_keeps_the_gateways_metadata() {
    // Core reports a possible auth change at the start of every turn. Voiding
    // the merge there left every turn's lookup to guess from the slug, because
    // `get_model_info` never lists: a 1M-token model ran with a 258k budget
    // and the session warned that its metadata was missing.
    let discovery = FakeDiscovery::serving_models(vec![published("gateway-only", 1_048_576)]);
    let manager = manager_over(vec![static_entry("gpt-5.1", 1)], discovery.clone());
    manager
        .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
        .await;
    assert_resolves_published_window(&manager, "at session start").await;

    manager.refresh_after_auth_change(factory()).await;
    assert_resolves_published_window(&manager, "after a turn's auth refresh").await;

    manager
        .refresh_if_new_etag("etag-2".to_string(), factory())
        .await;
    assert_resolves_published_window(&manager, "after a new catalog etag").await;

    assert_eq!(
        discovery.calls(),
        1,
        "rebuilding the merge must not ask the gateway again on every turn"
    );
}

/// Discovery whose applicability can be withdrawn, as a sign-in that routes to
/// the Codex backend withdraws it.
#[derive(Debug)]
struct WithdrawableDiscovery {
    inner: Arc<FakeDiscovery>,
    applies: std::sync::atomic::AtomicBool,
}

impl ModelListDiscovery for WithdrawableDiscovery {
    fn applies(&self) -> DiscoveryFuture<'_, bool> {
        let applies = self.applies.load(Ordering::SeqCst);
        Box::pin(async move { applies })
    }

    fn discover(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> DiscoveryFuture<'_, Result<Discovered, DiscoveryError>> {
        self.inner.discover(http_client_factory)
    }
}

#[tokio::test]
async fn an_auth_change_that_ends_discovery_still_drops_the_gateways_list() {
    let discovery = Arc::new(WithdrawableDiscovery {
        inner: FakeDiscovery::serving_models(vec![published("gateway-only", 1_048_576)]),
        applies: std::sync::atomic::AtomicBool::new(true),
    });
    let manager = manager_over(vec![static_entry("gpt-5.1", 1)], discovery.clone());
    manager
        .raw_model_catalog(RefreshStrategy::OnlineIfUncached, factory())
        .await;
    assert_resolves_published_window(&manager, "before the auth change").await;

    discovery.applies.store(false, Ordering::SeqCst);
    manager.refresh_after_auth_change(factory()).await;

    assert_eq!(
        all_slugs(&manager.get_remote_models().await),
        vec!["gpt-5.1"],
        "a gateway list the new credential may not see must not outlive the change"
    );
}
