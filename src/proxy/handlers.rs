//! HTTP request handlers.

use std::sync::{Arc, Mutex};

use axum::{
    body::Body,
    extract::{Extension, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tokio::time::{timeout_at, Duration, Instant};

use super::circuit_breaker::{CircuitState, PermitType, ProbeGuard};
use super::retry::{format_retries_header, retry_with_fallback, AttemptRecord, CandidateInfo};
use super::server::{AppState, RequestId};
use super::types::ChatCompletionRequest;
use super::vault::{SettleMetadata, VaultClient, VaultError};
use crate::config::Tier;
use crate::error::Error;
use crate::router::{score_complexity, score_to_max_tier};
use crate::storage::logging::RequestLog;

pub use super::logs::logs_handler as logs;
pub use super::stats::stats_handler as stats;

/// Custom header for policy selection.
pub const ARBSTR_POLICY_HEADER: &str = "x-arbstr-policy";

/// Custom header for complexity tier override.
pub const ARBSTR_COMPLEXITY_HEADER: &str = "x-arbstr-complexity";

/// Response header: correlation ID (UUID v4).
pub const ARBSTR_REQUEST_ID_HEADER: &str = "x-arbstr-request-id";
/// Response header: actual cost in satoshis (decimal, e.g. "42.35").
pub const ARBSTR_COST_SATS_HEADER: &str = "x-arbstr-cost-sats";
/// Response header: wall-clock latency in milliseconds (integer).
pub const ARBSTR_LATENCY_MS_HEADER: &str = "x-arbstr-latency-ms";
/// Response header: provider name that handled the request.
pub const ARBSTR_PROVIDER_HEADER: &str = "x-arbstr-provider";
/// Response header: present with value "true" on streaming responses.
pub const ARBSTR_STREAMING_HEADER: &str = "x-arbstr-streaming";
/// Response header: retry attempt history (e.g. "2/provider-alpha, 1/provider-beta").
pub const ARBSTR_RETRIES_HEADER: &str = "x-arbstr-retries";
/// Response header: complexity score (3 decimal places, e.g. "0.423").
pub const ARBSTR_COMPLEXITY_SCORE_HEADER: &str = "x-arbstr-complexity-score";
/// Response header: complexity tier (local, standard, frontier).
pub const ARBSTR_TIER_HEADER: &str = "x-arbstr-tier";

/// Total timeout for the retry+fallback chain (30 seconds).
const RETRY_TIMEOUT: Duration = Duration::from_secs(30);

/// Outcome of a successful request, containing the response and metadata for logging.
pub(crate) struct RequestOutcome {
    pub(crate) response: Response,
    pub(crate) provider_name: String,
    pub(crate) input_tokens: Option<u32>,
    pub(crate) output_tokens: Option<u32>,
    pub(crate) cost_sats: Option<f64>,
    pub(crate) provider_cost_sats: Option<f64>,
}

/// Outcome of a failed request, containing the error and metadata for logging.
pub(crate) struct RequestError {
    /// Boxed so `Result<_, RequestError>` stays small (clippy::result_large_err)
    pub(crate) error: Box<Error>,
    pub(crate) provider_name: Option<String>,
    pub(crate) status_code: u16,
    pub(crate) message: String,
}

impl super::retry::HasStatusCode for RequestError {
    fn status_code(&self) -> u16 {
        self.status_code
    }
}

/// Extract token usage from a provider response.
///
/// Returns (prompt_tokens, completion_tokens) if the usage object is present
/// and contains both fields. Returns None if usage is missing or incomplete.
fn extract_usage(response: &serde_json::Value) -> Option<(u32, u32)> {
    let usage = response.get("usage")?;
    let input = usage.get("prompt_tokens")?.as_u64()? as u32;
    let output = usage.get("completion_tokens")?.as_u64()? as u32;
    Some((input, output))
}

/// Whether an HTTP status code should be recorded as a circuit breaker failure.
///
/// Returns true for 5xx server errors (aligned with retry::is_retryable).
/// Returns false for 4xx client errors and all other codes.
fn is_circuit_failure(status_code: u16) -> bool {
    (500..600).contains(&status_code)
}

/// Attach arbstr metadata headers to a response.
///
/// For non-streaming responses: sets request-id, latency, provider, and cost.
/// For streaming responses: sets request-id, provider, and streaming flag.
/// Cost and latency are omitted on streaming responses (not known at header-send time).
fn attach_arbstr_headers(
    response: &mut Response,
    request_id: &str,
    latency_ms: i64,
    provider: Option<&str>,
    cost_sats: Option<f64>,
    is_streaming: bool,
) {
    let headers = response.headers_mut();

    // Always present
    if let Ok(val) = HeaderValue::from_str(request_id) {
        headers.insert(HeaderName::from_static(ARBSTR_REQUEST_ID_HEADER), val);
    } else {
        tracing::error!(request_id, "Invalid request ID header value");
    }

    if is_streaming {
        headers.insert(
            HeaderName::from_static(ARBSTR_STREAMING_HEADER),
            HeaderValue::from_static("true"),
        );
        // Streaming: omit cost and latency (not known at header-send time)
    } else {
        // Non-streaming: always include latency
        headers.insert(
            HeaderName::from_static(ARBSTR_LATENCY_MS_HEADER),
            HeaderValue::from(latency_ms as u64),
        );
        // Non-streaming: include cost if known
        if let Some(cost) = cost_sats {
            let cost_str = format!("{:.2}", cost);
            if let Ok(val) = HeaderValue::from_str(&cost_str) {
                headers.insert(HeaderName::from_static(ARBSTR_COST_SATS_HEADER), val);
            } else {
                tracing::error!(cost_str, "Invalid cost header value");
            }
        }
    }

    // Provider: present when known
    if let Some(provider_name) = provider {
        if let Ok(val) = HeaderValue::from_str(provider_name) {
            headers.insert(HeaderName::from_static(ARBSTR_PROVIDER_HEADER), val);
        } else {
            tracing::error!(provider_name, "Invalid provider header value");
        }
    }
}

/// Shared context for a chat completion request.
struct RequestContext {
    correlation_id: String,
    model: String,
    policy_name: Option<String>,
    is_streaming: bool,
    start: std::time::Instant,
    /// Vault reservation ID, present when vault billing is active.
    reservation_id: Option<String>,
    /// Amount reserved for `reservation_id`, in msats.
    reserve_msats: u64,
}

/// Result of candidate resolution and circuit breaker filtering.
struct ResolvedCandidates {
    candidates: Vec<crate::router::SelectedProvider>,
    probe_provider: Option<String>,
    complexity_score: Option<f64>,
    tier: Tier,
}

/// Map a routing error to an HTTP status code.
fn routing_error_status(e: &Error) -> u16 {
    match e {
        Error::NoProviders { .. }
        | Error::NoPolicyMatch
        | Error::NoTierMatch { .. }
        | Error::BadRequest(_) => 400,
        _ => 500,
    }
}

/// Log a failed request to the database via the bounded writer.
#[allow(clippy::too_many_arguments)]
fn log_error_to_db(
    state: &AppState,
    ctx: &RequestContext,
    latency_ms: i64,
    provider: Option<String>,
    status_code: u16,
    message: String,
    complexity_score: Option<f64>,
    tier: Option<String>,
) {
    if let Some(writer) = &state.db_writer {
        writer.log_write(RequestLog {
            correlation_id: ctx.correlation_id.clone(),
            timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            model: ctx.model.clone(),
            provider,
            policy: ctx.policy_name.clone(),
            streaming: ctx.is_streaming,
            input_tokens: None,
            output_tokens: None,
            cost_sats: None,
            provider_cost_sats: None,
            latency_ms,
            success: false,
            error_status: Some(status_code),
            error_message: Some(message),
            complexity_score,
            tier,
        });
    }
}

/// Log a successful request outcome to the database via the bounded writer.
fn log_success_to_db(
    state: &AppState,
    ctx: &RequestContext,
    latency_ms: i64,
    outcome: &RequestOutcome,
    complexity_score: Option<f64>,
    tier: Option<String>,
) {
    if let Some(writer) = &state.db_writer {
        writer.log_write(RequestLog {
            correlation_id: ctx.correlation_id.clone(),
            timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            model: ctx.model.clone(),
            provider: Some(outcome.provider_name.clone()),
            policy: ctx.policy_name.clone(),
            streaming: ctx.is_streaming,
            input_tokens: outcome.input_tokens,
            output_tokens: outcome.output_tokens,
            cost_sats: outcome.cost_sats,
            provider_cost_sats: outcome.provider_cost_sats,
            latency_ms,
            success: true,
            error_status: None,
            error_message: None,
            complexity_score,
            tier,
        });
    }
}

/// Attach the `x-arbstr-retries` header if present.
fn attach_retries_header(response: &mut Response, retries_header: &Option<String>) {
    if let Some(retries_val) = retries_header {
        if let Ok(val) = HeaderValue::from_str(retries_val) {
            response
                .headers_mut()
                .insert(HeaderName::from_static(ARBSTR_RETRIES_HEADER), val);
        } else {
            tracing::error!(retries_val, "Invalid retries header value");
        }
    }
}

/// Select candidates and filter through circuit breakers.
///
/// Scores the request via the complexity scorer (or uses header override),
/// selects candidates at the scored tier, filters through circuit breakers,
/// and escalates one-way (Local -> Standard -> Frontier) if the tier has
/// no available providers.
///
/// Returns filtered candidates or an early-return error response (boxed:
/// a `Response` alone trips clippy::result_large_err).
async fn resolve_candidates(
    state: &AppState,
    ctx: &RequestContext,
    user_prompt: Option<&str>,
    messages: &[crate::proxy::types::Message],
    complexity_override: Option<Tier>,
) -> Result<ResolvedCandidates, Box<Response>> {
    let routing = &state.config.routing;

    // Determine max_tier: header override skips scorer
    let (complexity_score, max_tier) = if let Some(tier) = complexity_override {
        (None, tier)
    } else {
        let score = score_complexity(messages, &routing.complexity_weights);
        let tier = score_to_max_tier(
            score,
            routing.complexity_threshold_low,
            routing.complexity_threshold_high,
        );
        (Some(score), tier)
    };

    // Escalation loop wrapping both select_candidates AND circuit breaker filtering
    let mut current_tier = max_tier;
    loop {
        // Try select_candidates at current tier
        let candidates = match state.router.select_candidates(
            &ctx.model,
            ctx.policy_name.as_deref(),
            user_prompt,
            Some(current_tier),
        ) {
            Ok(c) => c,
            Err(Error::NoTierMatch { .. }) => {
                // No providers configured at this tier -- escalate
                if let Some(next) = current_tier.escalate() {
                    tracing::warn!(
                        from_tier = %current_tier,
                        to_tier = %next,
                        model = %ctx.model,
                        "Tier escalation: {} -> {} (no healthy providers at {})",
                        current_tier, next, current_tier
                    );
                    current_tier = next;
                    continue;
                }
                // At Frontier, can't escalate -- return error
                let latency_ms = ctx.start.elapsed().as_millis() as i64;
                let message = format!("No providers match any tier for model '{}'", ctx.model);
                log_error_to_db(
                    state,
                    ctx,
                    latency_ms,
                    None,
                    400,
                    message,
                    complexity_score,
                    Some(current_tier.to_string()),
                );
                let err = Error::NoTierMatch {
                    tier: current_tier,
                    model: ctx.model.clone(),
                };
                let mut response = err.into_response();
                attach_arbstr_headers(
                    &mut response,
                    &ctx.correlation_id,
                    latency_ms,
                    None,
                    None,
                    ctx.is_streaming,
                );
                return Err(Box::new(response));
            }
            Err(e) => {
                // Non-tier error (NoProviders, NoPolicyMatch, BadRequest) -- no escalation
                let latency_ms = ctx.start.elapsed().as_millis() as i64;
                let status_code = routing_error_status(&e);
                let message = e.to_string();
                log_error_to_db(
                    state,
                    ctx,
                    latency_ms,
                    None,
                    status_code,
                    message,
                    None,
                    None,
                );
                let mut response = e.into_response();
                attach_arbstr_headers(
                    &mut response,
                    &ctx.correlation_id,
                    latency_ms,
                    None,
                    None,
                    ctx.is_streaming,
                );
                return Err(Box::new(response));
            }
        };

        // Circuit breaker filtering
        let mut filtered = Vec::new();
        let mut probe_provider: Option<String> = None;
        for candidate in &candidates {
            match state.circuit_breakers.acquire_permit(&candidate.name).await {
                Ok(PermitType::Normal) => filtered.push(candidate.clone()),
                Ok(PermitType::Probe) => {
                    probe_provider = Some(candidate.name.clone());
                    filtered.insert(0, candidate.clone());
                }
                Err(open_err) => {
                    tracing::debug!(
                        provider = %candidate.name,
                        reason = %open_err.reason,
                        streaming = ctx.is_streaming,
                        "Skipping provider: circuit open"
                    );
                }
            }
        }

        if filtered.is_empty() {
            // All providers at this tier are circuit-broken -- try escalating (Pitfall 2)
            if let Some(next) = current_tier.escalate() {
                tracing::warn!(
                    from_tier = %current_tier,
                    to_tier = %next,
                    model = %ctx.model,
                    "Tier escalation: {} -> {} (all providers circuit-broken at {})",
                    current_tier, next, current_tier
                );
                current_tier = next;
                continue;
            }
            // At Frontier with all circuits open -- return 503
            let latency_ms = ctx.start.elapsed().as_millis() as i64;
            let message = format!("All providers have open circuits for model '{}'", ctx.model);
            log_error_to_db(
                state,
                ctx,
                latency_ms,
                None,
                503,
                message,
                complexity_score,
                Some(current_tier.to_string()),
            );
            let circuit_error = Error::CircuitOpen {
                model: ctx.model.clone(),
            };
            let mut response = circuit_error.into_response();
            attach_arbstr_headers(
                &mut response,
                &ctx.correlation_id,
                latency_ms,
                None,
                None,
                ctx.is_streaming,
            );
            return Err(Box::new(response));
        }

        return Ok(ResolvedCandidates {
            candidates: filtered,
            probe_provider,
            complexity_score,
            tier: current_tier,
        });
    }
}

/// Amount to settle for a request the provider completed.
///
/// Without provider-reported usage the real cost is unknown, so this charges
/// the full reservation (the ceiling the agent's policy already approved)
/// instead of nothing, and logs it so the operator can see which provider
/// omitted usage.
fn settle_msats(
    cost_sats: Option<f64>,
    reserve_msats: u64,
    reservation_id: &str,
    provider: &str,
) -> u64 {
    match cost_sats {
        Some(cost) => (cost * 1000.0) as u64,
        None => {
            tracing::warn!(
                reservation_id = %reservation_id,
                provider = %provider,
                reserve_msats,
                "Provider returned no usage; settling at the reservation"
            );
            reserve_msats
        }
    }
}

/// Fire-and-forget vault settle in a background task.
///
/// On failure after vault retries, writes to pending_settlements via direct sqlx.
fn spawn_vault_settle(
    vault: VaultClient,
    reservation_id: String,
    actual_msats: u64,
    metadata: SettleMetadata,
    db: Option<sqlx::SqlitePool>,
) {
    tokio::spawn(async move {
        match vault
            .settle(&reservation_id, actual_msats, metadata.clone())
            .await
        {
            Ok(resp) => {
                tracing::info!(
                    reservation_id = %reservation_id,
                    actual_msats = actual_msats,
                    refunded_msats = ?resp.refunded_msats,
                    "Vault settle successful"
                );
                if let Some(shortfall_msats) = resp.shortfall_msats(actual_msats) {
                    tracing::warn!(
                        reservation_id = %reservation_id,
                        requested_msats = actual_msats,
                        charged_msats = ?resp.actual_msats,
                        shortfall_msats = shortfall_msats,
                        "Vault capped settle at the reservation; request under-reserved"
                    );
                }
            }
            Err(e) => {
                tracing::error!(
                    reservation_id = %reservation_id,
                    error = %e,
                    "Vault settle failed, writing to pending settlements"
                );
                if let Some(pool) = &db {
                    let pending = super::vault::PendingSettlement {
                        settlement_type: "settle".to_string(),
                        reservation_id: reservation_id.clone(),
                        amount_msats: Some(actual_msats),
                        metadata: serde_json::to_string(&metadata).unwrap_or_default(),
                    };
                    if let Err(db_err) =
                        super::vault::insert_pending_settlement(pool, &pending).await
                    {
                        tracing::error!(
                            reservation_id = %reservation_id,
                            error = %db_err,
                            "CRITICAL: Failed to write pending settlement to DB"
                        );
                    }
                }
            }
        }
    });
}

/// Release a vault reservation (refund buyer). Fire-and-forget.
///
/// On failure after vault retries, writes to pending_settlements via direct sqlx.
fn spawn_vault_release(
    vault: VaultClient,
    reservation_id: String,
    reason: String,
    db: Option<sqlx::SqlitePool>,
) {
    tokio::spawn(async move {
        match vault.release(&reservation_id, &reason).await {
            Ok(()) => {
                tracing::info!(
                    reservation_id = %reservation_id,
                    "Vault release successful"
                );
            }
            Err(e) => {
                tracing::error!(
                    reservation_id = %reservation_id,
                    error = %e,
                    "Vault release failed, writing to pending settlements"
                );
                if let Some(pool) = &db {
                    let pending = super::vault::PendingSettlement {
                        settlement_type: "release".to_string(),
                        reservation_id: reservation_id.clone(),
                        amount_msats: None,
                        metadata: reason.clone(),
                    };
                    if let Err(db_err) =
                        super::vault::insert_pending_settlement(pool, &pending).await
                    {
                        tracing::error!(
                            reservation_id = %reservation_id,
                            error = %db_err,
                            "CRITICAL: Failed to write pending settlement to DB"
                        );
                    }
                }
            }
        }
    });
}

/// Handle POST /v1/chat/completions
pub async fn chat_completions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Json(request): Json<ChatCompletionRequest>,
) -> Result<Response, Error> {
    let start = std::time::Instant::now();
    let correlation_id = request_id.0.to_string();
    let model = request.model.clone();
    let is_streaming = request.stream.unwrap_or(false);

    let policy_name = headers
        .get(ARBSTR_POLICY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let user_prompt = request.user_prompt();

    tracing::info!(
        model = %request.model,
        policy = ?policy_name,
        stream = ?request.stream,
        "Received chat completion request"
    );

    let mut ctx = RequestContext {
        correlation_id,
        model,
        policy_name,
        is_streaming,
        start,
        reservation_id: None,
        reserve_msats: 0,
    };

    // Parse complexity header override
    let complexity_override: Option<Tier> = headers
        .get(ARBSTR_COMPLEXITY_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| match s.to_lowercase().as_str() {
            "high" => Some(Tier::Frontier),
            "medium" => Some(Tier::Standard),
            "low" => Some(Tier::Local),
            _ => None, // invalid -> fall through to scorer
        });

    let resolved = match resolve_candidates(
        &state,
        &ctx,
        user_prompt,
        &request.messages,
        complexity_override,
    )
    .await
    {
        Ok(r) => r,
        Err(response) => return Ok(*response),
    };

    // Vault billing: reserve funds before routing
    let mut request = request;
    if let Some(vault) = &state.vault {
        // Check backpressure (too many pending settlements)
        if vault.is_backpressured() {
            let latency_ms = ctx.start.elapsed().as_millis() as i64;
            log_error_to_db(
                &state,
                &ctx,
                latency_ms,
                None,
                503,
                "Payment service backpressure: too many pending settlements".to_string(),
                resolved.complexity_score,
                Some(resolved.tier.to_string()),
            );
            return Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "error": {
                            "message": "Payment service temporarily unavailable",
                            "type": "server_error",
                            "code": "vault_backpressure"
                        }
                    }))
                    .unwrap(),
                ))
                .unwrap());
        }

        // Extract agent token from Authorization header
        let agent_token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));

        let agent_token = match agent_token {
            Some(t) => t,
            None => {
                let latency_ms = ctx.start.elapsed().as_millis() as i64;
                log_error_to_db(
                    &state,
                    &ctx,
                    latency_ms,
                    None,
                    401,
                    "Missing bearer token for vault billing".to_string(),
                    resolved.complexity_score,
                    Some(resolved.tier.to_string()),
                );
                return Ok(Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "error": {
                                "message": "Authorization: Bearer <token> required",
                                "type": "authentication_error",
                                "code": "invalid_api_key"
                            }
                        }))
                        .unwrap(),
                    ))
                    .unwrap());
            }
        };

        // Inject max_tokens if absent to cap financial exposure
        if request.max_tokens.is_none() {
            request.max_tokens = Some(vault.default_reserve_tokens);
        }

        // Reserve at frontier (worst-case) rates.
        // This handles tier escalation safely -- if a local request escalates
        // to frontier on circuit break, the reservation already covers it.
        let (est_input, est_output) = request.estimate_tokens(vault.default_reserve_tokens);
        let (reserve_input_rate, reserve_output_rate, reserve_base_fee) =
            state.router.frontier_rates(&ctx.model).unwrap_or_else(|| {
                // Fallback to cheapest candidate if frontier_rates returns None
                // (should not happen since we already resolved candidates)
                let c = &resolved.candidates[0];
                (c.input_rate, c.output_rate, c.base_fee)
            });
        let reserve_msats = super::vault::estimate_reserve_msats(
            est_input,
            est_output,
            reserve_input_rate,
            reserve_output_rate,
            reserve_base_fee,
        );

        // Reserve funds from vault
        match vault
            .reserve(agent_token, reserve_msats, &ctx.correlation_id, &ctx.model)
            .await
        {
            Ok(reservation) => {
                tracing::info!(
                    reservation_id = %reservation.id,
                    reserve_msats = reserve_msats,
                    "Vault reserve successful"
                );
                ctx.reservation_id = Some(reservation.id);
                ctx.reserve_msats = reserve_msats;
            }
            Err(e) => {
                let latency_ms = ctx.start.elapsed().as_millis() as i64;
                let status_code = e.status_code();
                let message = e.to_string();
                tracing::warn!(
                    error = %message,
                    status = status_code,
                    "Vault reserve failed"
                );
                log_error_to_db(
                    &state,
                    &ctx,
                    latency_ms,
                    None,
                    status_code,
                    message.clone(),
                    resolved.complexity_score,
                    Some(resolved.tier.to_string()),
                );
                let mut error = serde_json::json!({
                    "message": message,
                    "type": "billing_error",
                    "code": format!("vault_{}", status_code)
                });
                if let VaultError::PolicyDenied(reason) = &e {
                    error["reason"] = serde_json::Value::from(reason.as_str());
                }
                return Ok(Response::builder()
                    .status(
                        StatusCode::from_u16(status_code)
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({ "error": error })).unwrap(),
                    ))
                    .unwrap());
            }
        }
    }

    if is_streaming {
        handle_streaming_path(state, ctx, request, resolved).await
    } else {
        handle_non_streaming_path(state, ctx, request, resolved).await
    }
}

/// Streaming path: retry with fallback, but only before the first byte.
///
/// A streaming request can only be retried before anything reaches the
/// client: once SSE data has been forwarded, a replay would duplicate or
/// corrupt the stream. `send_to_provider` returns Ok only after the
/// provider's 200 headers arrive, so every error it returns — connect
/// failures, TLS errors, 5xx responses — happened before a single byte was
/// forwarded and is safe to retry, with the same budget as the non-streaming
/// path. Failures after that point (mid-stream hangs, dropped connections)
/// stay with the stream idle timeout and settle-at-observed-usage.
async fn handle_streaming_path(
    state: AppState,
    ctx: RequestContext,
    request: ChatCompletionRequest,
    resolved: ResolvedCandidates,
) -> Result<Response, Error> {
    let candidate_infos: Vec<CandidateInfo> = resolved
        .candidates
        .iter()
        .map(|c| CandidateInfo {
            name: c.name.clone(),
        })
        .collect();

    let probe_guard: Option<ProbeGuard<'_>> = resolved
        .probe_provider
        .as_ref()
        .map(|name| ProbeGuard::new(&state.circuit_breakers, name.clone()));

    let attempts: Arc<Mutex<Vec<AttemptRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let deadline = Instant::now() + RETRY_TIMEOUT;

    let timeout_result = timeout_at(
        deadline,
        retry_with_fallback(&candidate_infos, attempts.clone(), |info| {
            let provider = resolved.candidates.iter().find(|c| c.name == info.name);
            let provider = match provider {
                Some(p) => p,
                None => {
                    let name = info.name.clone();
                    return futures::future::Either::Left(async move {
                        Err(RequestError {
                            error: Box::new(Error::Internal(
                                "candidate info did not match any provider".into(),
                            )),
                            provider_name: Some(name),
                            status_code: 500,
                            message: "Internal routing error".into(),
                        })
                    });
                }
            };
            futures::future::Either::Right(send_to_provider(
                &state,
                &request,
                provider,
                &ctx.correlation_id,
                true,
                ctx.reservation_id.clone(),
                ctx.reserve_msats,
                resolved.complexity_score,
                Some(resolved.tier.to_string()),
            ))
        }),
    )
    .await;

    let latency_ms = ctx.start.elapsed().as_millis() as i64;

    let recorded_attempts = attempts.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let retries_header = format_retries_header(&recorded_attempts);

    // Record circuit breaker outcomes for failed attempts
    for attempt in &recorded_attempts {
        if is_circuit_failure(attempt.status_code) {
            state.circuit_breakers.record_failure(
                &attempt.provider_name,
                "5xx",
                &format!("HTTP {}", attempt.status_code),
            );
        }
    }

    // Resolve ProbeGuard before consuming timeout_result
    if let Some(guard) = probe_guard {
        let probe_name = resolved.probe_provider.as_deref().unwrap_or("");
        match &timeout_result {
            Ok(retry_outcome) => match &retry_outcome.result {
                Ok(outcome) if outcome.provider_name == probe_name => {
                    guard.success();
                }
                Ok(outcome) => {
                    state
                        .circuit_breakers
                        .record_success(&outcome.provider_name);
                    guard.failure("not_reached", "different provider succeeded");
                }
                Err(_) => {
                    guard.failure("5xx", "all providers failed");
                }
            },
            Err(_) => {
                guard.failure("timeout", "retry chain timed out");
            }
        }
    } else if let Ok(retry_outcome) = &timeout_result {
        if let Ok(outcome) = &retry_outcome.result {
            state
                .circuit_breakers
                .record_success(&outcome.provider_name);
        }
    }

    match timeout_result {
        Err(_elapsed) => {
            tracing::error!(
                latency_ms = latency_ms,
                attempts = recorded_attempts.len(),
                "Streaming retry+fallback timed out after 30 seconds"
            );

            let last_provider = recorded_attempts.last().map(|a| a.provider_name.clone());
            log_error_to_db(
                &state,
                &ctx,
                latency_ms,
                last_provider,
                504,
                "Request timed out after 30 seconds (retry budget exhausted)".to_string(),
                resolved.complexity_score,
                Some(resolved.tier.to_string()),
            );

            // Vault: release on timeout
            if let (Some(vault), Some(rid)) = (&state.vault, &ctx.reservation_id) {
                spawn_vault_release(
                    vault.clone(),
                    rid.clone(),
                    "timeout".to_string(),
                    state.db.clone(),
                );
            }

            let timeout_error = Error::Provider(
                "Request timed out after 30 seconds (retry budget exhausted)".to_string(),
            );
            let mut error_response = timeout_error.into_response();
            *error_response.status_mut() = StatusCode::GATEWAY_TIMEOUT;
            attach_arbstr_headers(
                &mut error_response,
                &ctx.correlation_id,
                latency_ms,
                None,
                None,
                true,
            );
            attach_retries_header(&mut error_response, &retries_header);
            Ok(error_response)
        }
        Ok(retry_outcome) => match retry_outcome.result {
            Ok(outcome) => {
                tracing::info!(
                    complexity_score = ?resolved.complexity_score,
                    tier = %resolved.tier,
                    provider = %outcome.provider_name,
                    "Request routed"
                );
                log_success_to_db(
                    &state,
                    &ctx,
                    latency_ms,
                    &outcome,
                    resolved.complexity_score,
                    Some(resolved.tier.to_string()),
                );
                let mut response = outcome.response;
                attach_arbstr_headers(
                    &mut response,
                    &ctx.correlation_id,
                    latency_ms,
                    Some(&outcome.provider_name),
                    outcome.cost_sats,
                    true,
                );
                // Complexity headers (known at header-send time for streaming)
                if let Some(score) = resolved.complexity_score {
                    let score_str = format!("{:.3}", score);
                    if let Ok(val) = HeaderValue::from_str(&score_str) {
                        response
                            .headers_mut()
                            .insert(HeaderName::from_static(ARBSTR_COMPLEXITY_SCORE_HEADER), val);
                    }
                }
                let tier_str = resolved.tier.to_string();
                if let Ok(val) = HeaderValue::from_str(&tier_str) {
                    response
                        .headers_mut()
                        .insert(HeaderName::from_static(ARBSTR_TIER_HEADER), val);
                }
                attach_retries_header(&mut response, &retries_header);
                Ok(response)
            }
            Err(outcome_err) => {
                log_error_to_db(
                    &state,
                    &ctx,
                    latency_ms,
                    outcome_err.provider_name.clone(),
                    outcome_err.status_code,
                    outcome_err.message.clone(),
                    resolved.complexity_score,
                    Some(resolved.tier.to_string()),
                );

                // Vault: release on streaming send failure
                if let (Some(vault), Some(rid)) = (&state.vault, &ctx.reservation_id) {
                    spawn_vault_release(
                        vault.clone(),
                        rid.clone(),
                        format!("streaming_send_error_{}", outcome_err.status_code),
                        state.db.clone(),
                    );
                }

                let mut error_response = (*outcome_err.error).into_response();
                attach_arbstr_headers(
                    &mut error_response,
                    &ctx.correlation_id,
                    latency_ms,
                    outcome_err.provider_name.as_deref(),
                    None,
                    true,
                );
                attach_retries_header(&mut error_response, &retries_header);
                Ok(error_response)
            }
        },
    }
}

/// Non-streaming path: retry with fallback and 30-second deadline.
async fn handle_non_streaming_path(
    state: AppState,
    ctx: RequestContext,
    request: ChatCompletionRequest,
    resolved: ResolvedCandidates,
) -> Result<Response, Error> {
    let candidate_infos: Vec<CandidateInfo> = resolved
        .candidates
        .iter()
        .map(|c| CandidateInfo {
            name: c.name.clone(),
        })
        .collect();

    let probe_guard: Option<ProbeGuard<'_>> = resolved
        .probe_provider
        .as_ref()
        .map(|name| ProbeGuard::new(&state.circuit_breakers, name.clone()));

    let attempts: Arc<Mutex<Vec<AttemptRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let deadline = Instant::now() + RETRY_TIMEOUT;

    let timeout_result = timeout_at(
        deadline,
        retry_with_fallback(&candidate_infos, attempts.clone(), |info| {
            let provider = resolved.candidates.iter().find(|c| c.name == info.name);
            let provider = match provider {
                Some(p) => p,
                None => {
                    let name = info.name.clone();
                    return futures::future::Either::Left(async move {
                        Err(RequestError {
                            error: Box::new(Error::Internal(
                                "candidate info did not match any provider".into(),
                            )),
                            provider_name: Some(name),
                            status_code: 500,
                            message: "Internal routing error".into(),
                        })
                    });
                }
            };
            futures::future::Either::Right(send_to_provider(
                &state,
                &request,
                provider,
                &ctx.correlation_id,
                false,
                None, // reservation_id not needed for non-streaming (settled in handler)
                0,
                resolved.complexity_score,
                Some(resolved.tier.to_string()),
            ))
        }),
    )
    .await;

    let latency_ms = ctx.start.elapsed().as_millis() as i64;

    let recorded_attempts = attempts.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let retries_header = format_retries_header(&recorded_attempts);

    // Record circuit breaker outcomes for failed attempts
    for attempt in &recorded_attempts {
        if is_circuit_failure(attempt.status_code) {
            state.circuit_breakers.record_failure(
                &attempt.provider_name,
                "5xx",
                &format!("HTTP {}", attempt.status_code),
            );
        }
    }

    // Resolve ProbeGuard before consuming timeout_result
    if let Some(guard) = probe_guard {
        let probe_name = resolved.probe_provider.as_deref().unwrap_or("");
        match &timeout_result {
            Ok(retry_outcome) => match &retry_outcome.result {
                Ok(outcome) if outcome.provider_name == probe_name => {
                    guard.success();
                }
                Ok(outcome) => {
                    state
                        .circuit_breakers
                        .record_success(&outcome.provider_name);
                    guard.failure("not_reached", "different provider succeeded");
                }
                Err(_) => {
                    guard.failure("5xx", "all providers failed");
                }
            },
            Err(_) => {
                guard.failure("timeout", "retry chain timed out");
            }
        }
    } else if let Ok(retry_outcome) = &timeout_result {
        if let Ok(outcome) = &retry_outcome.result {
            state
                .circuit_breakers
                .record_success(&outcome.provider_name);
        }
    }

    match timeout_result {
        Err(_elapsed) => {
            tracing::error!(
                latency_ms = latency_ms,
                attempts = recorded_attempts.len(),
                "Retry+fallback timed out after 30 seconds"
            );

            let last_provider = recorded_attempts.last().map(|a| a.provider_name.clone());
            log_error_to_db(
                &state,
                &ctx,
                latency_ms,
                last_provider,
                504,
                "Request timed out after 30 seconds (retry budget exhausted)".to_string(),
                resolved.complexity_score,
                Some(resolved.tier.to_string()),
            );

            // Vault: release on timeout
            if let (Some(vault), Some(rid)) = (&state.vault, &ctx.reservation_id) {
                spawn_vault_release(
                    vault.clone(),
                    rid.clone(),
                    "timeout".to_string(),
                    state.db.clone(),
                );
            }

            let timeout_error = Error::Provider(
                "Request timed out after 30 seconds (retry budget exhausted)".to_string(),
            );
            let mut error_response = timeout_error.into_response();
            *error_response.status_mut() = StatusCode::GATEWAY_TIMEOUT;
            attach_arbstr_headers(
                &mut error_response,
                &ctx.correlation_id,
                latency_ms,
                None,
                None,
                false,
            );
            attach_retries_header(&mut error_response, &retries_header);
            Ok(error_response)
        }
        Ok(retry_outcome) => match retry_outcome.result {
            Ok(outcome) => {
                tracing::info!(
                    complexity_score = ?resolved.complexity_score,
                    tier = %resolved.tier,
                    provider = %outcome.provider_name,
                    "Request routed"
                );
                log_success_to_db(
                    &state,
                    &ctx,
                    latency_ms,
                    &outcome,
                    resolved.complexity_score,
                    Some(resolved.tier.to_string()),
                );

                // Vault: async settle on success
                if let (Some(vault), Some(rid)) = (&state.vault, &ctx.reservation_id) {
                    let actual_msats = settle_msats(
                        outcome.cost_sats,
                        ctx.reserve_msats,
                        rid,
                        &outcome.provider_name,
                    );
                    spawn_vault_settle(
                        vault.clone(),
                        rid.clone(),
                        actual_msats,
                        SettleMetadata {
                            tokens_in: outcome.input_tokens,
                            tokens_out: outcome.output_tokens,
                            provider: outcome.provider_name.clone(),
                            latency_ms,
                        },
                        state.db.clone(),
                    );
                }

                let mut response = outcome.response;
                attach_arbstr_headers(
                    &mut response,
                    &ctx.correlation_id,
                    latency_ms,
                    Some(&outcome.provider_name),
                    outcome.cost_sats,
                    false,
                );
                // Complexity headers
                if let Some(score) = resolved.complexity_score {
                    let score_str = format!("{:.3}", score);
                    if let Ok(val) = HeaderValue::from_str(&score_str) {
                        response
                            .headers_mut()
                            .insert(HeaderName::from_static(ARBSTR_COMPLEXITY_SCORE_HEADER), val);
                    }
                }
                let tier_str = resolved.tier.to_string();
                if let Ok(val) = HeaderValue::from_str(&tier_str) {
                    response
                        .headers_mut()
                        .insert(HeaderName::from_static(ARBSTR_TIER_HEADER), val);
                }
                attach_retries_header(&mut response, &retries_header);
                Ok(response)
            }
            Err(outcome_err) => {
                log_error_to_db(
                    &state,
                    &ctx,
                    latency_ms,
                    outcome_err.provider_name.clone(),
                    outcome_err.status_code,
                    outcome_err.message.clone(),
                    resolved.complexity_score,
                    Some(resolved.tier.to_string()),
                );

                // Vault: release on provider error
                if let (Some(vault), Some(rid)) = (&state.vault, &ctx.reservation_id) {
                    spawn_vault_release(
                        vault.clone(),
                        rid.clone(),
                        format!("provider_error_{}", outcome_err.status_code),
                        state.db.clone(),
                    );
                }

                let mut error_response = (*outcome_err.error).into_response();
                attach_arbstr_headers(
                    &mut error_response,
                    &ctx.correlation_id,
                    latency_ms,
                    outcome_err.provider_name.as_deref(),
                    None,
                    false,
                );
                attach_retries_header(&mut error_response, &retries_header);
                Ok(error_response)
            }
        },
    }
}

/// Send a request to a specific provider and handle the response.
///
/// This is the core provider-calling logic used by both the streaming
/// and non-streaming (retry) paths. Adds an `Idempotency-Key` header
/// with the correlation ID to allow providers to deduplicate retried
/// requests.
#[allow(clippy::too_many_arguments)]
async fn send_to_provider(
    state: &AppState,
    request: &ChatCompletionRequest,
    provider: &crate::router::SelectedProvider,
    correlation_id: &str,
    is_streaming: bool,
    reservation_id: Option<String>,
    reserve_msats: u64,
    complexity_score: Option<f64>,
    tier: Option<String>,
) -> std::result::Result<RequestOutcome, RequestError> {
    // Build upstream URL
    let upstream_url = format!("{}/chat/completions", provider.url.trim_end_matches('/'));

    // Inject stream_options for streaming requests (at send time; include_usage
    // is forced to true even if the client set it false — without upstream usage
    // the request would settle at the full reservation instead of actual cost)
    let request_body = if is_streaming {
        let mut modified = request.clone();
        crate::proxy::types::ensure_stream_options(&mut modified);
        modified
    } else {
        request.clone()
    };

    // Forward request to provider
    let mut upstream_request = state
        .http_client
        .post(&upstream_url)
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", correlation_id)
        .json(&request_body);

    if let Some(api_key) = &provider.api_key {
        upstream_request = upstream_request.header(
            header::AUTHORIZATION,
            format!("Bearer {}", api_key.expose_secret()),
        );
    }

    // Capture stream start time before send for streaming requests
    let stream_start = std::time::Instant::now();

    let upstream_response = upstream_request.send().await.map_err(|e| {
        tracing::error!(error = %e, provider = %provider.name, "Failed to reach provider");
        RequestError {
            error: Box::new(Error::Provider(format!(
                "Failed to reach provider '{}': {}",
                provider.name, e
            ))),
            provider_name: Some(provider.name.clone()),
            status_code: 502,
            message: format!("Failed to reach provider: {}", e),
        }
    })?;

    let status = upstream_response.status();
    if !status.is_success() {
        let error_body = upstream_response.text().await.unwrap_or_default();
        tracing::error!(
            status = %status,
            provider = %provider.name,
            body = %error_body,
            "Provider returned error"
        );
        // The body stays in the log above: it can carry details of the operator's
        // provider account (quota, organization), so clients only get the status.
        return Err(RequestError {
            error: Box::new(Error::Provider(format!(
                "Provider '{}' returned {}",
                provider.name, status
            ))),
            provider_name: Some(provider.name.clone()),
            status_code: status.as_u16(),
            message: format!("Provider returned {}", status),
        });
    }

    let expected = UsageExpectation {
        estimated_input: request.estimate_tokens(0).0,
        max_output: request.max_tokens,
    };

    if is_streaming {
        handle_streaming_response(
            upstream_response,
            provider,
            correlation_id.to_string(),
            state.db_writer.clone(),
            state.vault.clone(),
            reservation_id,
            reserve_msats,
            expected,
            state.db.clone(),
            stream_start,
            complexity_score,
            tier,
        )
        .await
    } else {
        let outcome = handle_non_streaming_response(upstream_response, provider).await?;
        if let (Some(input), Some(output)) = (outcome.input_tokens, outcome.output_tokens) {
            expected.check(&provider.name, input, output);
        }
        Ok(outcome)
    }
}

/// What a request's usage should look like, for spotting implausible reports.
#[derive(Clone, Copy)]
struct UsageExpectation {
    estimated_input: u32,
    max_output: Option<u32>,
}

/// Reported input beyond this multiple of the estimate is flagged. The
/// estimate is rough (bytes / 4, a fixed cost per image), so the margin is wide.
const IMPLAUSIBLE_INPUT_FACTOR: u32 = 4;

impl UsageExpectation {
    /// Warn when provider-reported usage cannot be right for this request: more
    /// output than `max_tokens` allowed, or input far beyond the estimate.
    /// Returns whether it warned. Billing is unaffected (vault caps a settle at
    /// the reservation); this makes a misreporting provider visible.
    fn check(&self, provider: &str, input: u32, output: u32) -> bool {
        let output_over = self.max_output.is_some_and(|max| output > max);
        let input_over = input
            > self
                .estimated_input
                .saturating_mul(IMPLAUSIBLE_INPUT_FACTOR);
        if output_over || input_over {
            tracing::warn!(
                provider = %provider,
                reported_input = input,
                estimated_input = self.estimated_input,
                reported_output = output,
                max_tokens = ?self.max_output,
                "Provider reported implausible usage"
            );
        }
        output_over || input_over
    }
}

/// Handle a non-streaming provider response.
///
/// Extracts the usage object for token counts and calculates cost.
async fn handle_non_streaming_response(
    upstream_response: reqwest::Response,
    provider: &crate::router::SelectedProvider,
) -> std::result::Result<RequestOutcome, RequestError> {
    let mut response: serde_json::Value = upstream_response.json().await.map_err(|e| {
        tracing::error!(error = %e, "Failed to parse provider response");
        RequestError {
            error: Box::new(Error::Provider(format!(
                "Failed to parse response from '{}': {}",
                provider.name, e
            ))),
            provider_name: Some(provider.name.clone()),
            status_code: 502,
            message: format!("Failed to parse response: {}", e),
        }
    })?;

    // Extract usage for logging
    let usage = extract_usage(&response);
    let (input_tokens, output_tokens) = match usage {
        Some((input, output)) => (Some(input), Some(output)),
        None => (None, None),
    };

    // Calculate arbstr cost using config rates
    let cost_sats = match (input_tokens, output_tokens) {
        (Some(input), Some(output)) => Some(crate::router::actual_cost_sats(
            input,
            output,
            provider.input_rate,
            provider.output_rate,
            provider.base_fee,
        )),
        _ => None,
    };

    // Extract provider-reported cost (if present in response)
    let provider_cost_sats = response
        .get("usage")
        .and_then(|u| u.get("total_cost"))
        .and_then(|v| v.as_f64());

    // Add arbstr metadata to response
    if let Some(obj) = response.as_object_mut() {
        obj.insert(
            "arbstr_provider".to_string(),
            serde_json::Value::String(provider.name.clone()),
        );
    }

    let body_bytes = serde_json::to_vec(&response).map_err(|e| RequestError {
        error: Box::new(Error::Internal(format!(
            "Failed to serialize response: {e}"
        ))),
        provider_name: Some(provider.name.clone()),
        status_code: 500,
        message: format!("Failed to serialize response: {e}"),
    })?;

    let http_response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body_bytes))
        .map_err(|e| RequestError {
            error: Box::new(Error::Internal(format!("Failed to build response: {e}"))),
            provider_name: Some(provider.name.clone()),
            status_code: 500,
            message: format!("Failed to build response: {e}"),
        })?;

    Ok(RequestOutcome {
        response: http_response,
        provider_name: provider.name.clone(),
        input_tokens,
        output_tokens,
        cost_sats,
        provider_cost_sats,
    })
}

/// Handle a streaming provider response.
///
/// Uses a channel-based body with a background task that:
/// 1. Wraps the upstream byte stream with `wrap_sse_stream` for observation
/// 2. Forwards chunks to the client via mpsc channel
/// 3. After stream ends: extracts usage, computes cost, sends trailing SSE event
/// 4. Fires DB UPDATE with tokens/cost/duration/completion status
///
/// The response is returned immediately with the channel-backed body.
/// Tokens/cost are filled by the background task's DB UPDATE, not the return value.
#[allow(clippy::too_many_arguments)]
async fn handle_streaming_response(
    upstream_response: reqwest::Response,
    provider: &crate::router::SelectedProvider,
    correlation_id: String,
    db_writer: Option<crate::storage::DbWriter>,
    vault: Option<VaultClient>,
    reservation_id: Option<String>,
    reserve_msats: u64,
    expected: UsageExpectation,
    db_pool: Option<sqlx::SqlitePool>,
    stream_start: std::time::Instant,
    complexity_score: Option<f64>,
    tier: Option<String>,
) -> std::result::Result<RequestOutcome, RequestError> {
    let provider_name = provider.name.clone();

    // Clone provider metadata for the spawned task
    let input_rate = provider.input_rate;
    let output_rate = provider.output_rate;
    let base_fee = provider.base_fee;
    let provider_name_for_vault = provider.name.clone();

    // Create mpsc channel for streaming body
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(32);

    // Wrap upstream byte stream with SSE observer
    let (observed_stream, result_handle) =
        crate::proxy::stream::wrap_sse_stream(upstream_response.bytes_stream());

    // Spawn background task for stream forwarding and post-stream work
    let cid = correlation_id.clone();
    tokio::spawn(async move {
        use futures::StreamExt;

        // Boxed rather than stack-pinned so it can be dropped below: the SSE
        // observer inside it writes its result (usage, [DONE]) on drop.
        let mut observed_stream = Box::pin(observed_stream);

        let mut client_connected = true;
        // The provider's [DONE] is held back; arbstr sends one after its cost event
        let mut done_filter = crate::proxy::stream::DoneFilter::default();

        // Forward loop: relay chunks to client, continue consuming on disconnect
        while let Some(chunk_result) = observed_stream.next().await {
            match chunk_result {
                Ok(bytes) => {
                    let bytes = done_filter.push(&bytes);
                    if client_connected && !bytes.is_empty() && tx.send(Ok(bytes)).await.is_err() {
                        client_connected = false;
                        tracing::info!(
                            correlation_id = %cid,
                            "Client disconnected during stream"
                        );
                    }
                    // If client disconnected, just consume to let SseObserver extract usage
                }
                Err(e) => {
                    // The upstream body is dead (idle/total timeout, reset).
                    // reqwest's timeout bodies re-error on every poll once
                    // fired and never yield None, so the loop must end
                    // here: without the break this task spins on a ready
                    // error stream and the settle/release code below never
                    // runs, leaving the reservation held forever.
                    if client_connected {
                        let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                        client_connected = false;
                    }
                    break;
                }
            }
        }

        // Stream ended -- measure duration
        let stream_duration_ms = stream_start.elapsed().as_millis() as i64;

        // Drop the stream first: its observer writes the result on drop, so
        // reading the handle while the stream is alive always finds nothing
        // (and a completed stream would be released instead of settled).
        drop(observed_stream);

        // Read result from handle
        let stream_result = result_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        // Compute tokens/cost from extracted usage
        let (input_tokens, output_tokens, cost_sats) = match &stream_result {
            Some(sr) => match &sr.usage {
                Some(usage) => {
                    expected.check(
                        &provider_name_for_vault,
                        usage.prompt_tokens,
                        usage.completion_tokens,
                    );
                    let cost = crate::router::actual_cost_sats(
                        usage.prompt_tokens,
                        usage.completion_tokens,
                        input_rate,
                        output_rate,
                        base_fee,
                    );
                    (
                        Some(usage.prompt_tokens),
                        Some(usage.completion_tokens),
                        Some(cost),
                    )
                }
                None => (None, None, None),
            },
            None => (None, None, None),
        };

        // Determine completion status
        let (success, error_message) = match &stream_result {
            Some(sr) if sr.done_received => {
                if client_connected {
                    (true, None) // Normal completion
                } else {
                    (true, Some("client_disconnected".to_string()))
                }
            }
            _ => (false, Some("stream_incomplete".to_string())),
        };

        // Emit trailing SSE event if client is still connected
        if client_connected {
            let tail = done_filter.finish();
            if !tail.is_empty() {
                let _ = tx.send(Ok(tail)).await;
            }
            let trailing = build_trailing_sse_event(
                cost_sats,
                stream_duration_ms,
                complexity_score,
                tier.clone(),
            );
            let _ = tx.send(Ok(bytes::Bytes::from(trailing))).await;
        }
        // tx is dropped here, closing the channel and signaling end-of-body

        // Fire DB UPDATE via bounded writer (always, regardless of client status)
        if let Some(writer) = &db_writer {
            writer.stream_completion_update(
                cid.clone(),
                input_tokens,
                output_tokens,
                cost_sats,
                stream_duration_ms,
                success,
                error_message.clone(),
                complexity_score,
                tier.clone(),
            );
        }

        // Vault: settle or release based on stream outcome
        if let (Some(vault), Some(rid)) = (vault, reservation_id) {
            if success || cost_sats.is_some() {
                // Stream completed OR usage data available: settle at actual cost
                let actual_msats =
                    settle_msats(cost_sats, reserve_msats, &rid, &provider_name_for_vault);
                match vault
                    .settle(
                        &rid,
                        actual_msats,
                        SettleMetadata {
                            tokens_in: input_tokens,
                            tokens_out: output_tokens,
                            provider: provider_name_for_vault.clone(),
                            latency_ms: stream_duration_ms,
                        },
                    )
                    .await
                {
                    Ok(resp) => {
                        tracing::info!(
                            reservation_id = %rid,
                            actual_msats,
                            refunded_msats = ?resp.refunded_msats,
                            "Vault settle (streaming) successful"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            reservation_id = %rid,
                            error = %e,
                            "Vault settle (streaming) failed, writing pending settlement"
                        );
                        if let Some(pool) = &db_pool {
                            let meta = SettleMetadata {
                                tokens_in: input_tokens,
                                tokens_out: output_tokens,
                                provider: provider_name_for_vault.clone(),
                                latency_ms: stream_duration_ms,
                            };
                            let pending = super::vault::PendingSettlement {
                                settlement_type: "settle".to_string(),
                                reservation_id: rid.clone(),
                                amount_msats: Some(actual_msats),
                                metadata: serde_json::to_string(&meta).unwrap_or_default(),
                            };
                            if let Err(db_err) =
                                super::vault::insert_pending_settlement(pool, &pending).await
                            {
                                tracing::error!(
                                    reservation_id = %rid,
                                    error = %db_err,
                                    "CRITICAL: Failed to write pending settlement to DB"
                                );
                            }
                        }
                    }
                }
            } else {
                // No usage data and stream incomplete: release fully
                match vault.release(&rid, "stream_incomplete_no_usage").await {
                    Ok(()) => {
                        tracing::info!(
                            reservation_id = %rid,
                            "Vault release (streaming incomplete) successful"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            reservation_id = %rid,
                            error = %e,
                            "Vault release (streaming) failed, writing pending settlement"
                        );
                        if let Some(pool) = &db_pool {
                            let pending = super::vault::PendingSettlement {
                                settlement_type: "release".to_string(),
                                reservation_id: rid.clone(),
                                amount_msats: None,
                                metadata: "stream_incomplete_no_usage".to_string(),
                            };
                            if let Err(db_err) =
                                super::vault::insert_pending_settlement(pool, &pending).await
                            {
                                tracing::error!(
                                    reservation_id = %rid,
                                    error = %db_err,
                                    "CRITICAL: Failed to write pending settlement to DB"
                                );
                            }
                        }
                    }
                }
            }
        }
    });

    // Build response with channel-backed body
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));

    let http_response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .map_err(|e| RequestError {
            error: Box::new(Error::Internal(format!(
                "Failed to build streaming response: {e}"
            ))),
            provider_name: Some(provider_name.clone()),
            status_code: 500,
            message: format!("Failed to build streaming response: {e}"),
        })?;

    // Tokens/cost will be filled by DB UPDATE from the spawned task
    Ok(RequestOutcome {
        response: http_response,
        provider_name,
        input_tokens: None,
        output_tokens: None,
        cost_sats: None,
        provider_cost_sats: None,
    })
}

/// Build a trailing SSE event containing arbstr metadata.
///
/// Format: `data: {"arbstr":{"cost_sats":<value_or_null>,"latency_ms":<i64>,"complexity_score":<value_or_null>,"tier":<string_or_null>}}\n\ndata: [DONE]\n\n`
///
/// If cost_sats is None or NaN, the JSON value is null.
fn build_trailing_sse_event(
    cost_sats: Option<f64>,
    latency_ms: i64,
    complexity_score: Option<f64>,
    tier: Option<String>,
) -> Vec<u8> {
    let cost_value = cost_sats
        .and_then(|c| serde_json::Number::from_f64(c).map(serde_json::Value::Number))
        .unwrap_or(serde_json::Value::Null);

    let score_value = complexity_score
        .and_then(|s| serde_json::Number::from_f64(s).map(serde_json::Value::Number))
        .unwrap_or(serde_json::Value::Null);

    let event_json = serde_json::json!({
        "arbstr": {
            "cost_sats": cost_value,
            "latency_ms": latency_ms,
            "complexity_score": score_value,
            "tier": tier,
        }
    });

    let json_str = serde_json::to_string(&event_json).unwrap_or_else(|e| {
        tracing::error!(error = %e, "Failed to serialize trailing SSE event");
        String::new()
    });
    format!("data: {}\n\ndata: [DONE]\n\n", json_str).into_bytes()
}

/// Handle GET /v1/models - list available models across all providers
pub async fn list_models(State(state): State<AppState>) -> impl IntoResponse {
    let mut models: Vec<serde_json::Value> = vec![];
    let mut seen = std::collections::HashSet::new();

    for provider in state.router.providers() {
        for model in &provider.models {
            if seen.insert(model.clone()) {
                models.push(serde_json::json!({
                    "id": model,
                    "object": "model",
                    "owned_by": "routstr",
                }));
            }
        }
    }

    Json(serde_json::json!({
        "object": "list",
        "data": models
    }))
}

/// Response body for the enhanced `/health` endpoint.
#[derive(Debug, serde::Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub providers: std::collections::HashMap<String, ProviderHealth>,
}

/// Per-provider health entry in the `/health` response.
#[derive(Debug, serde::Serialize)]
pub struct ProviderHealth {
    pub state: String,
    pub failure_count: u32,
    pub tier: String,
}

/// Handle GET /health
///
/// Returns per-provider circuit breaker state and a computed top-level status:
/// - `"ok"` (HTTP 200) when all circuits are closed or zero providers configured
/// - `"degraded"` (HTTP 200) when some circuits are open or half-open
/// - `"unhealthy"` (HTTP 503) when ALL circuits are open
pub async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let snapshots = state.circuit_breakers.all_states();

    let tier_map: std::collections::HashMap<String, String> = state
        .router
        .providers()
        .iter()
        .map(|p| (p.name.clone(), p.tier.to_string()))
        .collect();

    let providers: std::collections::HashMap<String, ProviderHealth> = snapshots
        .iter()
        .map(|snap| {
            let tier = tier_map
                .get(&snap.name)
                .cloned()
                .unwrap_or_else(|| "standard".to_string());
            (
                snap.name.clone(),
                ProviderHealth {
                    state: snap.state.as_str().to_string(),
                    failure_count: snap.failure_count,
                    tier,
                },
            )
        })
        .collect();

    let (status_text, status_code) = if snapshots.is_empty() {
        ("ok", StatusCode::OK)
    } else if snapshots.iter().all(|s| s.state == CircuitState::Open) {
        ("unhealthy", StatusCode::SERVICE_UNAVAILABLE)
    } else if snapshots
        .iter()
        .any(|s| s.state == CircuitState::Open || s.state == CircuitState::HalfOpen)
    {
        ("degraded", StatusCode::OK)
    } else {
        ("ok", StatusCode::OK)
    };

    (
        status_code,
        Json(HealthResponse {
            status: status_text.to_string(),
            providers,
        }),
    )
}

/// Handle POST /v1/cost - estimate request cost without proxying.
///
/// Accepts the same `ChatCompletionRequest` body as `/v1/chat/completions`.
/// Returns the selected provider, estimated token counts, and cost in sats.
/// Does NOT call any upstream provider.
pub async fn cost_estimate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ChatCompletionRequest>,
) -> Result<impl IntoResponse, Error> {
    // Extract policy name from X-Arbstr-Policy header (same as chat_completions)
    let policy_name = headers
        .get(ARBSTR_POLICY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Extract user prompt for heuristic policy matching
    let prompt = request.user_prompt().map(|s| s.to_string());

    // Select cheapest provider via router (no upstream call)
    let provider = state.router.select(
        &request.model,
        policy_name.as_deref(),
        prompt.as_deref(),
        None,
    )?;

    // Estimate tokens using shared estimation logic (256 default for display)
    let (estimated_input_tokens, estimated_output_tokens) = request.estimate_tokens(256);

    // Calculate estimated cost
    let estimated_cost_sats = crate::router::actual_cost_sats(
        estimated_input_tokens,
        estimated_output_tokens,
        provider.input_rate,
        provider.output_rate,
        provider.base_fee,
    );

    Ok(Json(serde_json::json!({
        "model": request.model,
        "provider": provider.name,
        "estimated_input_tokens": estimated_input_tokens,
        "estimated_output_tokens": estimated_output_tokens,
        "estimated_cost_sats": estimated_cost_sats,
        "rates": {
            "input_rate_sats_per_1m": provider.input_rate,
            "output_rate_sats_per_1m": provider.output_rate,
            "base_fee_sats": provider.base_fee,
        },
        "rate_unit": "sats_per_1m_tokens",
    })))
}

/// Handle GET /providers - list routable providers + market feed status.
///
/// The `market` object explains why expected sources may be missing
/// (missing API keys, low reliability, stale quotes, feed errors).
pub async fn list_providers(State(state): State<AppState>) -> impl IntoResponse {
    let providers: Vec<serde_json::Value> = state
        .router
        .providers()
        .iter()
        .map(|p| {
            serde_json::json!({
                "name": p.name,
                "url": p.url,
                "models": p.models,
                "input_rate_sats_per_1m": p.input_rate,
                "output_rate_sats_per_1m": p.output_rate,
                "base_fee_sats": p.base_fee,
                "model_rate_count": p.model_rates.len(),
                "tier": p.tier.to_string(),
                "source": p.source,
                "provider_id": p.provider_id,
                "routable": true,
                // The response says whether a key is set, never any of the key
                "has_api_key": p.api_key.is_some(),
            })
        })
        .collect();

    let market = state.market.snapshot();

    Json(serde_json::json!({
        "providers": providers,
        "market": market,
        "rate_unit": "sats_per_1m_tokens",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_usage_expectation_flags_implausible_reports() {
        let expected = UsageExpectation {
            estimated_input: 100,
            max_output: Some(50),
        };
        assert!(!expected.check("p", 100, 50), "at the limits is plausible");
        assert!(
            !expected.check("p", 400, 0),
            "4x the estimate is still plausible"
        );
        assert!(expected.check("p", 401, 10), "input beyond 4x the estimate");
        assert!(expected.check("p", 80, 51), "output beyond max_tokens");

        let no_max = UsageExpectation {
            estimated_input: 100,
            max_output: None,
        };
        assert!(
            !no_max.check("p", 100, 100_000),
            "no max_tokens, no output bound"
        );
    }

    #[test]
    fn test_settle_msats_uses_reported_cost() {
        assert_eq!(settle_msats(Some(1.58), 2_400, "res", "p"), 1_580);
    }

    #[test]
    fn test_settle_msats_without_usage_charges_reservation() {
        assert_eq!(settle_msats(None, 2_400, "res", "p"), 2_400);
    }

    #[test]
    fn test_extract_usage_present() {
        let response = serde_json::json!({
            "id": "chatcmpl-123",
            "choices": [],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 200,
                "total_tokens": 300
            }
        });
        let usage = extract_usage(&response);
        assert_eq!(usage, Some((100, 200)));
    }

    #[test]
    fn test_extract_usage_missing() {
        let response = serde_json::json!({
            "id": "chatcmpl-123",
            "choices": []
        });
        let usage = extract_usage(&response);
        assert_eq!(usage, None);
    }

    #[test]
    fn test_extract_usage_partial() {
        let response = serde_json::json!({
            "id": "chatcmpl-123",
            "choices": [],
            "usage": {
                "prompt_tokens": 100
            }
        });
        let usage = extract_usage(&response);
        assert_eq!(usage, None);
    }

    #[test]
    fn test_extract_usage_null() {
        let response = serde_json::json!({
            "id": "chatcmpl-123",
            "choices": [],
            "usage": null
        });
        let usage = extract_usage(&response);
        assert_eq!(usage, None);
    }

    #[test]
    fn test_attach_headers_non_streaming() {
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap();
        attach_arbstr_headers(
            &mut response,
            "550e8400-e29b-41d4-a716-446655440000",
            1523,
            Some("provider-alpha"),
            Some(42.35),
            false,
        );
        let headers = response.headers();
        assert_eq!(
            headers.get("x-arbstr-request-id").unwrap(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(headers.get("x-arbstr-latency-ms").unwrap(), "1523");
        assert_eq!(headers.get("x-arbstr-cost-sats").unwrap(), "42.35");
        assert_eq!(headers.get("x-arbstr-provider").unwrap(), "provider-alpha");
        assert!(headers.get("x-arbstr-streaming").is_none());
    }

    #[test]
    fn test_attach_headers_streaming() {
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap();
        attach_arbstr_headers(
            &mut response,
            "550e8400-e29b-41d4-a716-446655440000",
            500,
            Some("provider-beta"),
            Some(10.00), // cost provided but should be ignored for streaming
            true,
        );
        let headers = response.headers();
        assert_eq!(
            headers.get("x-arbstr-request-id").unwrap(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(headers.get("x-arbstr-streaming").unwrap(), "true");
        assert_eq!(headers.get("x-arbstr-provider").unwrap(), "provider-beta");
        // Streaming omits cost and latency
        assert!(headers.get("x-arbstr-cost-sats").is_none());
        assert!(headers.get("x-arbstr-latency-ms").is_none());
    }

    #[test]
    fn test_attach_headers_error_no_provider() {
        let mut response = Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::empty())
            .unwrap();
        attach_arbstr_headers(
            &mut response,
            "abcd1234-0000-0000-0000-000000000000",
            50,
            None, // no provider (pre-route error)
            None, // no cost
            false,
        );
        let headers = response.headers();
        assert_eq!(
            headers.get("x-arbstr-request-id").unwrap(),
            "abcd1234-0000-0000-0000-000000000000"
        );
        assert_eq!(headers.get("x-arbstr-latency-ms").unwrap(), "50");
        assert!(headers.get("x-arbstr-provider").is_none());
        assert!(headers.get("x-arbstr-cost-sats").is_none());
        assert!(headers.get("x-arbstr-streaming").is_none());
    }

    #[test]
    fn test_attach_headers_no_cost() {
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap();
        attach_arbstr_headers(
            &mut response,
            "11111111-2222-3333-4444-555555555555",
            200,
            Some("provider-gamma"),
            None, // cost unknown
            false,
        );
        let headers = response.headers();
        assert_eq!(
            headers.get("x-arbstr-request-id").unwrap(),
            "11111111-2222-3333-4444-555555555555"
        );
        assert_eq!(headers.get("x-arbstr-latency-ms").unwrap(), "200");
        assert_eq!(headers.get("x-arbstr-provider").unwrap(), "provider-gamma");
        assert!(headers.get("x-arbstr-cost-sats").is_none());
    }

    #[test]
    fn test_attach_headers_cost_formatting() {
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap();
        attach_arbstr_headers(
            &mut response,
            "00000000-0000-0000-0000-000000000000",
            100,
            Some("provider"),
            Some(0.10), // should format as "0.10" not "0.1"
            false,
        );
        assert_eq!(
            response.headers().get("x-arbstr-cost-sats").unwrap(),
            "0.10"
        );
    }

    #[test]
    fn test_build_trailing_sse_event_with_cost() {
        let event = build_trailing_sse_event(Some(42.35), 1200, None, None);
        let text = String::from_utf8(event).unwrap();

        // Verify SSE format: data line + empty line + data: [DONE] + empty line
        assert!(text.contains("data: "));
        assert!(text.ends_with("data: [DONE]\n\n"));

        // Extract JSON payload
        let data_line = text.lines().next().unwrap();
        let json_str = data_line.strip_prefix("data: ").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap();

        assert!((parsed["arbstr"]["cost_sats"].as_f64().unwrap() - 42.35).abs() < f64::EPSILON);
        assert_eq!(parsed["arbstr"]["latency_ms"].as_i64().unwrap(), 1200);
    }

    #[test]
    fn test_build_trailing_sse_event_null_cost() {
        let event = build_trailing_sse_event(None, 500, None, None);
        let text = String::from_utf8(event).unwrap();

        let data_line = text.lines().next().unwrap();
        let json_str = data_line.strip_prefix("data: ").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap();

        assert!(parsed["arbstr"]["cost_sats"].is_null());
        assert_eq!(parsed["arbstr"]["latency_ms"].as_i64().unwrap(), 500);
    }
}
