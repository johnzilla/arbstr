//! Regression tests for market-provider circuit breakers.
//!
//! The `CircuitBreakerRegistry` used to be built once at startup from the
//! static provider names and never updated: providers swapped in by the
//! tokenstats poller were unknown to it, so `acquire_permit` let them
//! through unconditionally and `record_failure` was a silent no-op. A
//! failing market provider never tripped, kept receiving traffic, and
//! never appeared in `/health`.
//!
//! `poll_once` now syncs the registry with the merged provider list after
//! every tokenstats poll.

use std::collections::HashMap;

use arbstr::config::TokenstatsConfig;
use arbstr::proxy::circuit_breaker::{CircuitBreakerRegistry, CircuitState};
use arbstr::proxy::tokenstats::{poll_once, MarketState};
use arbstr::router::Router;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ts_config(base: String) -> TokenstatsConfig {
    let mut keys = HashMap::new();
    keys.insert("openrouter".to_string(), "sk-test-key".to_string());
    TokenstatsConfig {
        url: base,
        poll_interval_secs: 60,
        min_reliability: 0.5,
        stale_after_secs: 600,
        blend_ratio: 3.0,
        source: None,
        keys,
        allowed_hosts: vec!["openrouter.ai".to_string()],
        max_price_sats_per_1m: 1_000_000.0,
        require_verified_identity: false,
        require_healthy: false,
    }
}

/// Mount the three endpoints tokenstats polls on a fresh mock server,
/// serving `quotes` on `/api/quotes`.
async fn start_feed(quotes: Value) -> MockServer {
    start_feed_with_status(quotes, "ok").await
}

/// A feed whose `/health` reports the given status. `"down"` and
/// `"starting"` make `poll_once` keep the last provider set (early
/// return) instead of merging.
async fn start_feed_with_status(quotes: Value, status: &str) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "quotes": 1, "status": status
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/nodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/quotes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(quotes))
        .mount(&mock)
        .await;
    mock
}

/// One fresh, healthy, in-budget OpenRouter quote.
fn openrouter_quote() -> Value {
    json!([{
        "source": "openrouter",
        "provider": "OpenRouter",
        "provider_id": "openrouter",
        "model": "gpt-4o",
        "price_in_sats": 5.0,
        "price_out_sats": 10.0,
        "endpoint": "https://openrouter.ai/api/v1",
        "observed_at": chrono::Utc::now().to_rfc3339(),
        "reliability_24h": 1.0,
        "identity_verified": true,
        "healthy": true
    }])
}

#[tokio::test]
async fn market_providers_get_circuit_breakers() {
    let mock = start_feed(openrouter_quote()).await;

    let cfg = ts_config(mock.uri());
    let router = Router::new(vec![], vec![], "cheapest".to_string());
    let breakers = CircuitBreakerRegistry::new(&[]);
    let market = MarketState::new();
    let client = reqwest::Client::new();

    // Before the first poll: nothing routable, no breakers.
    assert!(router.providers().is_empty());

    poll_once(&client, &cfg, &[], &router, &breakers, &market).await;

    // The merged market provider is routable and has a Closed breaker —
    // previously `state()` was None and failures were silently dropped.
    let providers = router.providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "openrouter-OpenRouter");
    assert_eq!(
        breakers.state("openrouter-OpenRouter"),
        Some(CircuitState::Closed)
    );

    // A failing market provider now trips its breaker like a static one.
    for _ in 0..3 {
        breakers.record_failure("openrouter-OpenRouter", "5xx", "HTTP 500");
    }
    assert_eq!(
        breakers.state("openrouter-OpenRouter"),
        Some(CircuitState::Open)
    );

    // A later poll of the same board preserves that state: the provider
    // is still routable and its breaker is still Open (sync must not
    // reset a breaker for a provider that stayed in the feed).
    poll_once(&client, &cfg, &[], &router, &breakers, &market).await;
    assert_eq!(router.providers().len(), 1);
    assert_eq!(
        breakers.state("openrouter-OpenRouter"),
        Some(CircuitState::Open)
    );

    // A poll from a feed that is `down` keeps the last provider set
    // (early return): router and breakers stay paired — the provider is
    // still routable and its breaker is still Open.
    let down = start_feed_with_status(openrouter_quote(), "down").await;
    let cfg = ts_config(down.uri());
    poll_once(&client, &cfg, &[], &router, &breakers, &market).await;
    assert_eq!(router.providers().len(), 1);
    assert_eq!(
        breakers.state("openrouter-OpenRouter"),
        Some(CircuitState::Open)
    );

    // A later poll from a feed with an empty board: the market provider
    // is gone and its breaker is removed, keeping the registry in sync
    // with the routable set.
    let empty = start_feed(json!([])).await;
    let cfg = ts_config(empty.uri());
    poll_once(&client, &cfg, &[], &router, &breakers, &market).await;
    assert!(router.providers().is_empty());
    assert_eq!(breakers.state("openrouter-OpenRouter"), None);
}
