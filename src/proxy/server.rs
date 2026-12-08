//! HTTP server setup and configuration.

use axum::extract::DefaultBodyLimit;
use axum::{
    error_handling::HandleErrorLayer,
    extract::State,
    http::StatusCode,
    middleware,
    response::Response,
    routing::{get, post},
    Router,
};
use reqwest::Client;
use sqlx::SqlitePool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceBuilder;
use tower_http::trace::TraceLayer;

use super::discovery;
use uuid::Uuid;

use super::circuit_breaker::CircuitBreakerRegistry;
use super::handlers;
use super::rate_limit::{client_key, too_many_requests, ClientRateLimiter};
use super::tokenstats::{self, MarketState};
use super::vault::VaultClient;
use crate::config::{ApiKey, Config};
use crate::router::Router as ProviderRouter;
use crate::storage::DbWriter;

/// How long a provider response may stall between bytes before the read
/// errors (120 seconds).
///
/// This is an **idle** timeout, not a total-request timeout: it only
/// fires when a read stalls, so an active stream is bounded by
/// [`STREAM_TOTAL_TIMEOUT`] alone, never by how long it has been
/// running. A stream that goes silent mid-flight (or a provider that
/// never sends response headers) errors after this long. It replaces a
/// 120s *total* client timeout, which aborted any stream longer than
/// two minutes mid-flight: the client saw a broken stream with no
/// `[DONE]`, no usage was extracted, and the forwarder spun on the
/// erroring body forever — the reservation left locked while the
/// provider still billed the operator for the tokens it had generated.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Total lifetime cap for a single request through the shared client
/// (30 minutes).
///
/// The idle timeout alone cannot bound a stream that never stalls — a
/// provider dripping SSE comments or emitting tokens forever would hold
/// the forwarder task, the upstream connection and the vault reservation
/// indefinitely. This ceiling ends those streams eventually; it is far
/// beyond any legitimate single completion. Requests that set their own
/// per-request timeout (vault, tokenstats, discovery) override it, and
/// non-streaming chats are bounded by the 30s retry+fallback deadline
/// in `handlers::RETRY_TIMEOUT` long before it matters.
const STREAM_TOTAL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Maximum accepted request body (32MB).
///
/// Axum's default is 2MB, which rejects normal LLM traffic: a
/// ~500K-character prompt (~125-170K tokens) already exceeds it, and
/// modern model contexts run to 200K-1M+ tokens. 32MB covers a 1M-token
/// text context with JSON overhead to spare. This raises the memory
/// ceiling with it — chat requests are fully buffered, so concurrent
/// large bodies sit in memory (off-loopback listens require auth, which
/// bounds who can send them). Multimodal bodies can still exceed it:
/// base64 image parts are large while the token estimate counts each
/// image at a fixed [`crate::proxy::types::IMAGE_PART_TOKENS`] (1,600), so image-heavy
/// requests can 413; raise the constant if that matters.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Build the HTTP client used for all outbound calls (providers, vault,
/// tokenstats, discovery).
///
/// Two timeouts compose: `total_timeout` caps the whole request from
/// `send()` through the end of the body (so a drip-forever stream still
/// ends), and `read_timeout` (`idle_timeout`, `STREAM_IDLE_TIMEOUT` in
/// production) bounds how long any single read may stall — an *idle*
/// timeout that resets on every byte, so a legitimate stream is never
/// cut off for running too long. Calls that set their own per-request
/// timeout (vault, tokenstats, discovery) replace the client total with
/// their shorter deadline; the non-streaming retry chain wraps its own
/// 30s deadline around the whole attempt sequence.
pub fn build_http_client(
    total_timeout: Duration,
    idle_timeout: Duration,
) -> Result<Client, reqwest::Error> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(idle_timeout)
        .timeout(total_timeout)
        .build()
}

/// Per-request correlation ID stored in request extensions.
#[derive(Clone, Debug)]
pub struct RequestId(pub Uuid);

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    pub router: Arc<ProviderRouter>,
    pub http_client: Client,
    pub config: Arc<Config>,
    pub db: Option<SqlitePool>,
    pub read_db: Option<SqlitePool>,
    pub db_writer: Option<DbWriter>,
    pub circuit_breakers: Arc<CircuitBreakerRegistry>,
    /// Vault treasury client. When Some, requests require vault billing.
    /// When None, arbstr runs in free proxy mode.
    pub vault: Option<VaultClient>,
    /// tokenstats market feed status (skipped sources, last poll, etc.).
    pub market: MarketState,
}

/// Extract the token from an `Authorization: Bearer <token>` header.
fn bearer_token(request: &axum::http::Request<axum::body::Body>) -> Option<&str> {
    request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// Compare tokens without short-circuiting on the first differing byte.
fn tokens_match(provided: &str, expected: &str) -> bool {
    let (a, b) = (provided.as_bytes(), expected.as_bytes());
    if b.is_empty() {
        return false;
    }
    // Walk the provided token, cycling through the expected one, and fold the
    // length check into the result instead of returning early: the time taken
    // depends only on the caller's own input, so it reveals neither the
    // expected token's bytes nor its length.
    let diff = a
        .iter()
        .enumerate()
        .fold((a.len() != b.len()) as u8, |acc, (i, x)| {
            acc | (x ^ b[i % b.len()])
        });
    diff == 0
}

fn json_error(status: StatusCode, error: serde_json::Value) -> Response {
    Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&serde_json::json!({ "error": error })).unwrap(),
        ))
        .unwrap()
}

fn invalid_token_response() -> Response {
    json_error(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({
            "message": "Invalid or missing bearer token",
            "type": "authentication_error",
            "code": "invalid_api_key"
        }),
    )
}

/// Middleware that requires `Authorization: Bearer <expected_token>`.
///
/// Used for `server.auth_token` on the proxy endpoints (free proxy mode) and
/// for `server.operator_token` on the analytics endpoints.
async fn auth_middleware(
    expected_token: Arc<ApiKey>,
    request: axum::http::Request<axum::body::Body>,
    next: middleware::Next,
) -> Response {
    match bearer_token(&request) {
        Some(token) if tokens_match(token, expected_token.expose_secret()) => {
            next.run(request).await
        }
        _ => invalid_token_response(),
    }
}

/// Middleware for the analytics endpoints in vault mode when no
/// `operator_token` is configured: refuse, and say how to enable them.
async fn operator_token_required(
    _request: axum::http::Request<axum::body::Body>,
    _next: middleware::Next,
) -> Response {
    json_error(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({
            "message": "This endpoint needs [server] operator_token, which is required when [vault] is configured",
            "type": "authentication_error",
            "code": "operator_token_not_configured"
        }),
    )
}

/// Middleware for cost-free proxy endpoints in vault mode: the bearer token
/// must be an agent token vault recognizes. Nothing is reserved.
async fn agent_token_middleware(
    State(state): State<AppState>,
    request: axum::http::Request<axum::body::Body>,
    next: middleware::Next,
) -> Response {
    let Some(vault) = state.vault.as_ref() else {
        return next.run(request).await;
    };
    let Some(token) = bearer_token(&request) else {
        return json_error(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({
                "message": "Authorization: Bearer <token> required",
                "type": "authentication_error",
                "code": "invalid_api_key"
            }),
        );
    };
    match vault.verify_agent(token).await {
        Ok(()) => next.run(request).await,
        Err(e) => {
            let status = e.status_code();
            tracing::warn!(error = %e, status, "Vault agent verify failed");
            json_error(
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                serde_json::json!({
                    "message": e.to_string(),
                    "type": "billing_error",
                    "code": format!("vault_{}", status)
                }),
            )
        }
    }
}

/// Middleware that generates a correlation ID and stores it in request extensions.
async fn inject_request_id(
    mut request: axum::http::Request<axum::body::Body>,
    next: middleware::Next,
) -> Response {
    let request_id = Uuid::new_v4();
    request.extensions_mut().insert(RequestId(request_id));
    next.run(request).await
}

/// Create the axum router with all endpoints.
pub fn create_router(state: AppState) -> Router {
    let rate_limit_rps = state.config.server.rate_limit_rps;
    let client_rate_limit_rps = state.config.server.client_rate_limit_rps;
    let auth_token = state.config.server.auth_token.clone().map(Arc::new);
    let operator_token = state.config.server.operator_token.clone().map(Arc::new);
    let has_vault = state.vault.is_some();

    let require = |token: Arc<ApiKey>| {
        middleware::from_fn(move |req, next| auth_middleware(token.clone(), req, next))
    };

    // Chat completions: in vault mode the reserve call authenticates the agent.
    let mut chat_routes =
        Router::new().route("/v1/chat/completions", post(handlers::chat_completions));
    // Cost-free proxy endpoints: in vault mode, a vault-verified agent token.
    let mut client_routes = Router::new()
        .route("/v1/models", get(handlers::list_models))
        .route("/v1/cost", post(handlers::cost_estimate));
    // Analytics over every agent's traffic, and the provider/rate list: the
    // operator's token. /providers exposes upstream URLs and rates, so it
    // belongs with the operator routes, not with the always-open /health.
    let mut operator_routes = Router::new()
        .route("/v1/stats", get(handlers::stats))
        .route("/v1/requests", get(handlers::logs))
        .route("/providers", get(handlers::list_providers));

    if has_vault {
        client_routes = client_routes.layer(middleware::from_fn_with_state(
            state.clone(),
            agent_token_middleware,
        ));
        operator_routes = match operator_token {
            Some(token) => operator_routes.layer(require(token)),
            None => {
                tracing::warn!(
                    "[server] operator_token is not set: /v1/stats, /v1/requests and /providers will refuse all requests"
                );
                operator_routes.layer(middleware::from_fn(operator_token_required))
            }
        };
    } else {
        if let Some(token) = auth_token.clone() {
            chat_routes = chat_routes.layer(require(token.clone()));
            client_routes = client_routes.layer(require(token));
        }
        // operator_token, else auth_token, else open (local free proxy)
        if let Some(token) = operator_token.or(auth_token) {
            operator_routes = operator_routes.layer(require(token));
        }
    }

    let mut app = chat_routes
        .merge(client_routes)
        .merge(operator_routes)
        // Always open: liveness only. /providers moved to the operator
        // routes above — it exposes upstream URLs and rates.
        .route("/health", get(handlers::health))
        // State and middleware
        .with_state(state);

    // Axum's default body limit is 2MB — too small for LLM traffic: a
    // ~500K-character prompt (~125-170K tokens, normal for modern model
    // contexts) would be rejected with a confusing 413. 32MB covers a
    // 1M-token context with JSON overhead to spare; chat requests are
    // fully buffered and validated anyway, so this only lifts the ceiling.
    app = app.layer(DefaultBodyLimit::max(MAX_BODY_BYTES));

    // Apply rate limiting if configured (buffer + rate limit for Clone compatibility)
    if let Some(rps) = rate_limit_rps {
        if rps > 0 {
            tracing::info!(rps = rps, "Rate limiting enabled");
            app = app.layer(
                ServiceBuilder::new()
                    .layer(HandleErrorLayer::new(|_: tower::BoxError| async {
                        axum::http::StatusCode::TOO_MANY_REQUESTS
                    }))
                    .layer(tower::buffer::BufferLayer::new(1024))
                    .layer(tower::limit::RateLimitLayer::new(
                        rps,
                        Duration::from_secs(1),
                    )),
            );
        }
    }

    // Per-client limit, outside the global one so a refused client's requests
    // do not use up the shared budget. /health stays exempt for probes.
    if let Some(rps) = client_rate_limit_rps.filter(|rps| *rps > 0) {
        tracing::info!(rps, "Per-client rate limiting enabled");
        let limiter = Arc::new(ClientRateLimiter::new(rps));
        app = app.layer(middleware::from_fn(
            move |request: axum::http::Request<axum::body::Body>, next: middleware::Next| {
                let limiter = limiter.clone();
                async move {
                    if request.uri().path() == "/health"
                        || limiter.check(&client_key(&request), Instant::now())
                    {
                        next.run(request).await
                    } else {
                        too_many_requests()
                    }
                }
            },
        ));
    }

    app.layer(TraceLayer::new_for_http().make_span_with(
        |request: &axum::http::Request<axum::body::Body>| {
            let request_id = request
                .extensions()
                .get::<RequestId>()
                .map(|r| r.0)
                .unwrap_or_else(Uuid::new_v4);
            tracing::info_span!(
                "request",
                method = %request.method(),
                uri = %request.uri(),
                request_id = %request_id,
            )
        },
    ))
    .layer(middleware::from_fn(inject_request_id))
}

/// Run the HTTP server.
pub async fn run_server(mut config: Config) -> anyhow::Result<()> {
    // Re-validate after every caller has finished mutating the config: the
    // `--listen` flag replaces `server.listen` after `from_file_with_env`
    // already validated, and `--mock` builds a config that was never
    // validated at all. This is what stops `serve --listen 0.0.0.0:8080`
    // from starting an unauthenticated proxy on all interfaces.
    config.validate()?;

    let listen_addr = config.server.listen.clone();

    // Create HTTP client (needed for discovery before router init)
    let http_client = build_http_client(STREAM_TOTAL_TIMEOUT, STREAM_IDLE_TIMEOUT)?;

    // Discover models for auto_discover providers
    discovery::discover_models(&mut config.providers, &http_client).await;

    // Create provider router (after discovery so models are populated)
    let blend_ratio = config
        .tokenstats
        .as_ref()
        .map(|t| t.blend_ratio)
        .unwrap_or(3.0);
    let provider_router = ProviderRouter::with_blend_ratio(
        config.providers.clone(),
        config.policies.rules.clone(),
        config.policies.default_strategy.clone(),
        blend_ratio,
    );

    // Initialize database pool if configured
    let db = {
        let db_config = config.database();
        match crate::storage::init_pool(&db_config.path).await {
            Ok(pool) => {
                tracing::info!(path = %db_config.path, "Database initialized");
                Some(pool)
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to initialize database, logging disabled");
                None
            }
        }
    };

    // Initialize read-only database pool for stats queries
    let read_db = match &db {
        Some(_) => {
            let db_config = config.database();
            match crate::storage::init_read_pool(&db_config.path).await {
                Ok(pool) => {
                    tracing::info!("Read-only database pool initialized");
                    Some(pool)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to initialize read-only pool, stats disabled");
                    None
                }
            }
        }
        None => None,
    };

    // Initialize bounded DB writer if database is available
    let db_writer = db.as_ref().map(|pool| DbWriter::new(pool.clone()));

    // Initialize circuit breaker registry with one breaker per provider
    let provider_names: Vec<String> = config.providers.iter().map(|p| p.name.clone()).collect();
    let circuit_breakers = Arc::new(CircuitBreakerRegistry::new(&provider_names));

    // Initialize vault client if configured
    let vault = config.vault.as_ref().map(|vault_config| {
        tracing::info!(url = %vault_config.url, "Vault treasury integration enabled");
        VaultClient::new(http_client.clone(), vault_config)
    });

    let market = MarketState::new();
    let static_providers = config.providers.clone();
    let tokenstats_cfg = config.tokenstats.clone();

    let state = AppState {
        router: Arc::new(provider_router),
        http_client: http_client.clone(),
        config: Arc::new(config),
        db,
        read_db,
        db_writer,
        circuit_breakers,
        vault,
        market: market.clone(),
    };

    // Spawn reconciliation task if vault is configured and DB is available
    let reconciliation_cancel =
        if let (Some(vault_client), Some(db_pool)) = (&state.vault, &state.db) {
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
            let vault_clone = vault_client.clone();
            let pool_clone = db_pool.clone();
            tokio::spawn(super::vault::reconciliation_loop(
                vault_clone,
                pool_clone,
                Duration::from_secs(60),
                cancel_rx,
            ));
            tracing::info!("Vault reconciliation task started (60s interval)");
            Some(cancel_tx)
        } else {
            None
        };

    // Spawn tokenstats market poller when configured
    let tokenstats_cancel = if let Some(ts_cfg) = tokenstats_cfg {
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let router_clone = (*state.router).clone();
        let client_clone = http_client;
        let market_clone = market;
        tracing::info!(url = %ts_cfg.url, interval = ts_cfg.poll_interval_secs, "tokenstats market feed enabled");
        tokio::spawn(tokenstats::poll_loop(
            client_clone,
            ts_cfg,
            static_providers,
            router_clone,
            state.circuit_breakers.clone(),
            market_clone,
            cancel_rx,
        ));
        Some(cancel_tx)
    } else {
        None
    };

    let app = create_router(state);

    let listener = tokio::net::TcpListener::bind(&listen_addr).await?;
    tracing::info!(address = %listen_addr, "Starting arbstr proxy server");

    // Connect info gives the per-client rate limiter each peer's IP
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    // Signal background tasks to stop
    if let Some(cancel_tx) = tokenstats_cancel {
        let _ = cancel_tx.send(true);
    }
    if let Some(cancel_tx) = reconciliation_cancel {
        let _ = cancel_tx.send(true);
        // Give it a moment to complete the final reconciliation pass
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    tracing::info!("Server shutdown complete");
    Ok(())
}

/// Wait for a shutdown signal (SIGINT or SIGTERM on Unix, Ctrl+C on all platforms).
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Received SIGINT, starting graceful shutdown"),
        _ = terminate => tracing::info!("Received SIGTERM, starting graceful shutdown"),
    }
}

#[cfg(test)]
mod tests {
    use super::{run_server, tokens_match};
    use crate::config::{Config, LoggingConfig, PoliciesConfig, RoutingConfig, ServerConfig};

    #[test]
    fn tokens_match_requires_exact_token() {
        assert!(tokens_match("secret-token", "secret-token"));
        assert!(!tokens_match("secret-tokeN", "secret-token"));
        assert!(!tokens_match("secret-token-x", "secret-token"));
        assert!(!tokens_match("secret", "secret-token"));
        assert!(!tokens_match("", "secret-token"));
        // A repeat of the expected token must not match by wrapping around.
        assert!(!tokens_match("abcabc", "abc"));
        assert!(!tokens_match("", ""));
    }

    #[tokio::test]
    async fn run_server_rejects_open_listen_without_auth() {
        // The --listen flag replaces server.listen AFTER from_file_with_env
        // validated, so run_server itself must re-validate: an open listen
        // with no auth_token and no [vault] must fail before the bind.
        let config = Config {
            server: ServerConfig {
                listen: "0.0.0.0:18080".to_string(),
                rate_limit_rps: None,
                client_rate_limit_rps: None,
                auth_token: None,
                operator_token: None,
            },
            database: None,
            vault: None,
            tokenstats: None,
            providers: vec![],
            policies: PoliciesConfig::default(),
            logging: LoggingConfig::default(),
            routing: RoutingConfig::default(),
        };
        let err = run_server(config).await.unwrap_err();
        assert!(err.to_string().contains("auth_token"), "{err}");
    }
}
