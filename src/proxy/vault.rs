//! Vault treasury integration for per-request billing.
//!
//! Implements the reserve/settle/release pattern against an arbstr vault
//! instance. When configured, every inference request:
//!
//! ```text
//! resolve_candidates() → reserve(estimated_cost) → route to provider
//!                      → settle(actual_cost)  [on success]
//!                      → release()            [on failure]
//! ```
//!
//! When vault is not configured, all methods are no-ops and arbstr runs
//! in free proxy mode.

use crate::config::ApiKey;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::config::VaultConfig;

/// Retry configuration for settle/release calls.
const MAX_RETRIES: u32 = 3;
const RETRY_BASE_MS: u64 = 100;

/// Timeout for vault HTTP calls.
const VAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// A reservation returned by the vault on successful reserve.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub id: String,
    pub reserved_msats: u64,
}

/// Metadata sent with a settle call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettleMetadata {
    pub tokens_in: Option<u32>,
    pub tokens_out: Option<u32>,
    pub provider: String,
    pub latency_ms: i64,
}

/// Response from a successful settle.
#[derive(Debug, Clone, Deserialize)]
pub struct SettleResponse {
    pub settled: bool,
    pub refunded_msats: Option<u64>,
    /// Amount vault actually charged. Vault caps a settle at the reserved
    /// amount, so this can be lower than what core asked to settle.
    pub actual_msats: Option<u64>,
}

impl SettleResponse {
    /// How far vault's charge fell short of `requested_msats`, if it capped the settle.
    pub fn shortfall_msats(&self, requested_msats: u64) -> Option<u64> {
        self.actual_msats
            .filter(|&charged| charged < requested_msats)
            .map(|charged| requested_msats - charged)
    }
}

/// Errors from vault API calls.
#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    /// Vault did not recognize the client's agent token (HTTP 401).
    #[error("Invalid agent token")]
    Unauthorized,

    /// Agent has insufficient balance (HTTP 402).
    #[error("Insufficient balance")]
    InsufficientBalance,

    /// Agent's policy denied the request (HTTP 403). Holds vault's `reason` code.
    #[error("{}", policy_denied_message(.0))]
    PolicyDenied(String),

    /// Rate limited by vault (HTTP 429).
    #[error("Vault rate limited")]
    RateLimited,

    /// Vault service is unreachable or returned a server error.
    #[error("Vault unavailable: {0}")]
    Unavailable(String),

    /// Unexpected response from vault.
    #[error("Vault error: {0}")]
    Other(String),
}

impl VaultError {
    /// Map a vault error to an HTTP status code for the client.
    pub fn status_code(&self) -> u16 {
        match self {
            VaultError::Unauthorized => 401,
            VaultError::InsufficientBalance => 402,
            VaultError::PolicyDenied(_) => 403,
            VaultError::RateLimited => 429,
            VaultError::Unavailable(_) => 503,
            VaultError::Other(_) => 500,
        }
    }
}

/// Client for the arbstr vault internal API.
///
/// How long a successful verify_agent result is trusted.
///
/// Every /v1/models and /v1/cost request otherwise costs a vault
/// round-trip. Only successful verifications are cached — failures always
/// hit the vault — and the money path (chat reserve) is never cached. A
/// revoked agent token therefore stays valid on the metadata routes for
/// at most this long.
const AGENT_VERIFY_CACHE_TTL: Duration = Duration::from_secs(30);

/// Cache of successful verify_agent results (see [`AGENT_VERIFY_CACHE_TTL`]).
struct AgentVerifyCache {
    ttl: Duration,
    inner: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl AgentVerifyCache {
    fn new() -> Self {
        Self::with_ttl(AGENT_VERIFY_CACHE_TTL)
    }

    fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Whether this token was successfully verified within the TTL.
    fn is_verified(&self, token: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .get(token)
            .is_some_and(|verified_at| verified_at.elapsed() < self.ttl)
    }

    /// Record a successful verification.
    fn record_success(&self, token: &str) {
        let mut inner = self.inner.lock().unwrap();
        // Prune on every insert so no token string outlives its TTL in the
        // map (an expired bearer must not linger once it no longer verifies).
        // The map is therefore bounded by the distinct tokens successfully
        // verified within the last TTL window.
        inner.retain(|_, verified_at| verified_at.elapsed() < self.ttl);
        inner.insert(token.to_string(), std::time::Instant::now());
    }
}

/// Handles reserve/settle/release calls with retry logic.
/// Pending settlement writes go through direct sqlx (not DbWriter)
/// to avoid double-silent-failure.
#[derive(Clone)]
pub struct VaultClient {
    client: Client,
    base_url: String,
    /// The vault internal token, kept as [`ApiKey`] so it is zeroized on
    /// drop and never exposed via Debug; only the `X-Internal-Token`
    /// header sites call `expose_secret()` on it.
    token: ApiKey,
    pub default_reserve_tokens: u32,
    pub pending_threshold: u32,
    /// Set to true when pending settlements exceed threshold.
    pub backpressure: Arc<AtomicBool>,
    /// Successful verify_agent results, shared across clones.
    verify_cache: Arc<AgentVerifyCache>,
}

impl VaultClient {
    /// Create a new vault client from config, reusing an existing reqwest client.
    pub fn new(client: Client, config: &VaultConfig) -> Self {
        Self {
            client,
            base_url: config.url.trim_end_matches('/').to_string(),
            token: config.internal_token.clone(),
            default_reserve_tokens: config.default_reserve_tokens,
            pending_threshold: config.pending_threshold,
            backpressure: Arc::new(AtomicBool::new(false)),
            verify_cache: Arc::new(AgentVerifyCache::new()),
        }
    }

    /// Check if backpressure is active (too many pending settlements).
    pub fn is_backpressured(&self) -> bool {
        self.backpressure.load(Ordering::Relaxed)
    }

    /// Reserve funds from a buyer's vault account before routing.
    ///
    /// The `agent_token` is the client's bearer token, forwarded to vault
    /// for authentication and agent identification. Vault validates it and
    /// returns a reservation_id.
    pub async fn reserve(
        &self,
        agent_token: &str,
        amount_msats: u64,
        correlation_id: &str,
        model: &str,
    ) -> Result<Reservation, VaultError> {
        let url = format!("{}/internal/reserve", self.base_url);

        let body = serde_json::json!({
            "agent_token": agent_token,
            "amount_msats": amount_msats,
            "correlation_id": correlation_id,
            "model": model,
        });

        let response = self
            .client
            .post(&url)
            .header("X-Internal-Token", self.token.expose_secret())
            .timeout(VAULT_TIMEOUT)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() || e.is_connect() {
                    VaultError::Unavailable(format!("Connection failed: {}", e))
                } else {
                    VaultError::Other(e.to_string())
                }
            })?;

        let status = response.status().as_u16();
        match status {
            200..=299 => {
                let resp: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| VaultError::Other(format!("Invalid reserve response: {}", e)))?;
                let id = resp
                    .get("reservation_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        VaultError::Other("Missing reservation_id in response".to_string())
                    })?
                    .to_string();
                Ok(Reservation {
                    id,
                    reserved_msats: amount_msats,
                })
            }
            401 => {
                // Vault returns 401 both for an unknown agent token (client's fault,
                // code `invalid_agent_token`) and for a wrong X-Internal-Token
                // (operator misconfiguration, code `invalid_internal_token`).
                // Only the former reaches the client as 401; any other 401 is
                // treated as a vault-side configuration error.
                let body = response.text().await.unwrap_or_default();
                match error_code(&body).as_deref() {
                    Some("invalid_agent_token") => Err(VaultError::Unauthorized),
                    Some("invalid_internal_token") => Err(VaultError::Other(format!(
                        "Vault rejected internal token (check VAULT_INTERNAL_TOKEN): {}",
                        body
                    ))),
                    _ => Err(VaultError::Other(format!(
                        "Unexpected 401 from vault reserve: {}",
                        body
                    ))),
                }
            }
            402 => Err(VaultError::InsufficientBalance),
            403 => {
                // Vault: {"error": {"code": "policy_denied", ...}, "reason": "exceeds_daily_limit"}
                let body = response.text().await.unwrap_or_default();
                let reason = policy_reason(&body).unwrap_or_else(|| "policy_denied".to_string());
                Err(VaultError::PolicyDenied(reason))
            }
            429 => Err(VaultError::RateLimited),
            500..=599 => {
                let body = response.text().await.unwrap_or_default();
                Err(VaultError::Unavailable(format!(
                    "HTTP {}: {}",
                    status, body
                )))
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                Err(VaultError::Other(format!("HTTP {}: {}", status, body)))
            }
        }
    }

    /// Check that an agent token belongs to a vault agent, without reserving.
    ///
    /// Used for endpoints that cost nothing (/v1/models, /v1/cost). Single
    /// attempt: the client can simply retry a failed listing or estimate.
    /// Successful verifications are cached for [`AGENT_VERIFY_CACHE_TTL`] —
    /// the metadata routes call this on every request, and a revoked token
    /// stays valid on them for at most that long. Only successes are cached.
    pub async fn verify_agent(&self, agent_token: &str) -> Result<(), VaultError> {
        if self.verify_cache.is_verified(agent_token) {
            return Ok(());
        }

        let url = format!("{}/internal/agents/verify", self.base_url);

        let response = self
            .client
            .post(&url)
            .header("X-Internal-Token", self.token.expose_secret())
            .timeout(VAULT_TIMEOUT)
            .json(&serde_json::json!({ "agent_token": agent_token }))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() || e.is_connect() {
                    VaultError::Unavailable(format!("Connection failed: {}", e))
                } else {
                    VaultError::Other(e.to_string())
                }
            })?;

        let status = response.status().as_u16();
        match status {
            200..=299 => {
                self.verify_cache.record_success(agent_token);
                Ok(())
            }
            401 => {
                // Same split as reserve: only invalid_agent_token is the client's fault
                let body = response.text().await.unwrap_or_default();
                match error_code(&body).as_deref() {
                    Some("invalid_agent_token") => Err(VaultError::Unauthorized),
                    Some("invalid_internal_token") => Err(VaultError::Other(format!(
                        "Vault rejected internal token (check VAULT_INTERNAL_TOKEN): {}",
                        body
                    ))),
                    _ => Err(VaultError::Other(format!(
                        "Unexpected 401 from vault verify: {}",
                        body
                    ))),
                }
            }
            404 => Err(VaultError::Other(
                "Vault has no /internal/agents/verify endpoint; upgrade arbstr-vault".to_string(),
            )),
            429 => Err(VaultError::RateLimited),
            500..=599 => {
                let body = response.text().await.unwrap_or_default();
                Err(VaultError::Unavailable(format!(
                    "HTTP {}: {}",
                    status, body
                )))
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                Err(VaultError::Other(format!("HTTP {}: {}", status, body)))
            }
        }
    }

    /// Settle a reservation after successful inference.
    ///
    /// Retries up to MAX_RETRIES times with exponential backoff.
    /// Returns the settle response on success, or the last error on failure.
    pub async fn settle(
        &self,
        reservation_id: &str,
        actual_msats: u64,
        metadata: SettleMetadata,
    ) -> Result<SettleResponse, VaultError> {
        let url = format!("{}/internal/settle", self.base_url);

        let body = serde_json::json!({
            "reservation_id": reservation_id,
            "actual_msats": actual_msats,
            "metadata": metadata,
        });

        self.call_with_retry(&url, &body).await.and_then(|resp| {
            serde_json::from_value::<SettleResponse>(resp)
                .map_err(|e| VaultError::Other(format!("Invalid settle response: {}", e)))
        })
    }

    /// Release a reservation (refund buyer) after failed inference.
    ///
    /// Retries up to MAX_RETRIES times with exponential backoff.
    pub async fn release(&self, reservation_id: &str, reason: &str) -> Result<(), VaultError> {
        let url = format!("{}/internal/release", self.base_url);

        let body = serde_json::json!({
            "reservation_id": reservation_id,
            "reason": reason,
        });

        self.call_with_retry(&url, &body).await.map(|_| ())
    }

    /// POST to a vault endpoint with retry logic.
    async fn call_with_retry(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, VaultError> {
        let mut last_err = VaultError::Other("no attempts made".to_string());

        for attempt in 0..MAX_RETRIES {
            if attempt > 0 {
                let delay = Duration::from_millis(RETRY_BASE_MS * 2u64.pow(attempt));
                tokio::time::sleep(delay).await;
            }

            match self
                .client
                .post(url)
                .header("X-Internal-Token", self.token.expose_secret())
                .timeout(VAULT_TIMEOUT)
                .json(body)
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status().as_u16();
                    match status {
                        200..=299 => {
                            return response.json().await.map_err(|e| {
                                VaultError::Other(format!("Invalid response body: {}", e))
                            });
                        }
                        500..=599 => {
                            let msg = response.text().await.unwrap_or_default();
                            last_err = VaultError::Unavailable(format!("HTTP {}: {}", status, msg));
                            tracing::warn!(
                                attempt = attempt + 1,
                                url,
                                status,
                                "Vault call failed, retrying"
                            );
                        }
                        _ => {
                            let msg = response.text().await.unwrap_or_default();
                            return Err(VaultError::Other(format!("HTTP {}: {}", status, msg)));
                        }
                    }
                }
                Err(e) => {
                    last_err = if e.is_timeout() || e.is_connect() {
                        VaultError::Unavailable(format!("Connection failed: {}", e))
                    } else {
                        VaultError::Other(e.to_string())
                    };
                    tracing::warn!(
                        attempt = attempt + 1,
                        url,
                        error = %e,
                        "Vault call failed, retrying"
                    );
                }
            }
        }

        Err(last_err)
    }
}

/// Estimate the reserve amount in millisatoshis for a request.
///
/// Rates are in **sats per 1M tokens** (RIP-05 / tokenstats).
/// `cost_sats = tokens * rate / 1_000_000`, then `msats = cost_sats * 1000`
/// ⇒ `msats = tokens * rate / 1000` (ceil for safety).
pub fn estimate_reserve_msats(
    estimated_input_tokens: u32,
    estimated_output_tokens: u32,
    input_rate: f64,
    output_rate: f64,
    base_fee: f64,
) -> u64 {
    let input_msats = ((estimated_input_tokens as f64 * input_rate) / 1000.0).ceil() as u64;
    let output_msats = ((estimated_output_tokens as f64 * output_rate) / 1000.0).ceil() as u64;
    let base_fee_msats = (base_fee * 1000.0).ceil() as u64;
    input_msats + output_msats + base_fee_msats
}

/// A pending settlement record for when vault is unreachable.
///
/// Stored in SQLite and replayed by the reconciliation task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingSettlement {
    /// "settle" or "release"
    pub settlement_type: String,
    pub reservation_id: String,
    /// Millisatoshis (for settle), None for release.
    pub amount_msats: Option<u64>,
    /// JSON-encoded metadata (SettleMetadata for settle, reason for release).
    pub metadata: String,
}

/// Maximum number of replay attempts before a pending settlement is
/// moved to the `evicted_settlements` dead-letter table.
const MAX_SETTLEMENT_ATTEMPTS: i64 = 10;

// ── Pending settlement persistence (direct sqlx, not DbWriter) ──

/// Insert a pending settlement into SQLite. Uses direct sqlx to guarantee
/// persistence even under backpressure (not routed through DbWriter channel).
pub async fn insert_pending_settlement(
    pool: &sqlx::SqlitePool,
    settlement: &PendingSettlement,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO pending_settlements (type, reservation_id, amount_msats, metadata, created_at, attempts)
         VALUES (?, ?, ?, ?, ?, 0)",
    )
    .bind(&settlement.settlement_type)
    .bind(&settlement.reservation_id)
    .bind(settlement.amount_msats.map(|v| v as i64))
    .bind(&settlement.metadata)
    .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    .execute(pool)
    .await?;
    Ok(())
}

/// Count pending settlements.
pub async fn count_pending(pool: &sqlx::SqlitePool) -> Result<i64, sqlx::Error> {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pending_settlements")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Fetch all pending settlements for replay.
///
/// Returns `(id, PendingSettlement, attempts)` tuples ordered by creation time.
pub async fn fetch_pending(
    pool: &sqlx::SqlitePool,
) -> Result<Vec<(i64, PendingSettlement, i64)>, sqlx::Error> {
    let rows: Vec<(i64, String, String, Option<i64>, String, i64)> = sqlx::query_as(
        "SELECT id, type, reservation_id, amount_msats, metadata, attempts FROM pending_settlements ORDER BY created_at ASC",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(id, typ, rid, amt, meta, attempts)| {
            (
                id,
                PendingSettlement {
                    settlement_type: typ,
                    reservation_id: rid,
                    amount_msats: amt.map(|v| v as u64),
                    metadata: meta,
                },
                attempts,
            )
        })
        .collect())
}

/// Delete a pending settlement after successful replay or eviction.
pub async fn delete_pending(pool: &sqlx::SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM pending_settlements WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Increment the attempt counter for a pending settlement.
async fn increment_attempts(pool: &sqlx::SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE pending_settlements SET attempts = attempts + 1 WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Move a pending settlement to the `evicted_settlements` dead-letter table.
///
/// The operator has already paid the provider for the tokens a dead-lettered
/// settlement describes, so the record must survive: it is the only trace of
/// what the vault still owes reconciliation (and the only input to a manual
/// replay). The insert runs before the delete in one transaction — if it
/// fails, the pending row stays and the next pass retries the move; a
/// financial record is never lost to a failed bookkeeping write.
async fn move_pending_to_evicted(
    pool: &sqlx::SqlitePool,
    id: i64,
    settlement: &PendingSettlement,
    attempts: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Preserve the original created_at for the audit trail.
    let (created_at,): (String,) =
        sqlx::query_as("SELECT created_at FROM pending_settlements WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;

    sqlx::query(
        "INSERT INTO evicted_settlements
         (type, reservation_id, amount_msats, metadata, created_at, attempts, evicted_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&settlement.settlement_type)
    .bind(&settlement.reservation_id)
    .bind(settlement.amount_msats.map(|v| v as i64))
    .bind(&settlement.metadata)
    .bind(&created_at)
    .bind(attempts)
    .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM pending_settlements WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(())
}

/// Replay a single pending settlement against vault.
async fn replay_one(vault: &VaultClient, settlement: &PendingSettlement) -> Result<(), VaultError> {
    match settlement.settlement_type.as_str() {
        "settle" => {
            let metadata: SettleMetadata =
                serde_json::from_str(&settlement.metadata).map_err(|e| {
                    VaultError::Other(format!("Failed to parse settle metadata: {}", e))
                })?;
            vault
                .settle(
                    &settlement.reservation_id,
                    settlement.amount_msats.unwrap_or(0),
                    metadata,
                )
                .await?;
            Ok(())
        }
        "release" => {
            vault
                .release(&settlement.reservation_id, &settlement.metadata)
                .await
        }
        other => Err(VaultError::Other(format!(
            "Unknown settlement type: {}",
            other
        ))),
    }
}

/// Background reconciliation task.
///
/// Runs in a loop every `interval`, replaying pending settlements against vault.
/// Updates the backpressure flag on the VaultClient based on pending count.
/// Stops when the cancellation token is triggered (graceful shutdown).
pub async fn reconciliation_loop(
    vault: VaultClient,
    pool: sqlx::SqlitePool,
    interval: Duration,
    cancel: tokio::sync::watch::Receiver<bool>,
) {
    // Initial replay (non-blocking, runs in background)
    let _ = reconcile_once(&vault, &pool).await;

    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let _ = reconcile_once(&vault, &pool).await;
            }
            _ = cancel_wait(&cancel) => {
                tracing::info!("Reconciliation task shutting down");
                // Final reconciliation attempt before exit
                let _ = reconcile_once(&vault, &pool).await;
                break;
            }
        }
    }
}

/// Wait for the cancellation signal.
async fn cancel_wait(cancel: &tokio::sync::watch::Receiver<bool>) {
    let mut cancel = cancel.clone();
    // Wait until the value becomes true
    while !*cancel.borrow_and_update() {
        if cancel.changed().await.is_err() {
            return; // Sender dropped
        }
    }
}

/// Run one reconciliation pass.
///
/// Returns `(replayed, failed, evicted)` counts for observability and testing.
/// Settlements with `attempts >= MAX_SETTLEMENT_ATTEMPTS` are moved to the
/// `evicted_settlements` dead-letter table (not deleted), logged at error level.
pub async fn reconcile_once(vault: &VaultClient, pool: &sqlx::SqlitePool) -> (u32, u32, u32) {
    // Update backpressure flag
    match count_pending(pool).await {
        Ok(count) => {
            let over_threshold = count >= vault.pending_threshold as i64;
            let was_backpressured = vault
                .backpressure
                .load(std::sync::atomic::Ordering::Relaxed);
            vault
                .backpressure
                .store(over_threshold, std::sync::atomic::Ordering::Relaxed);
            if over_threshold && !was_backpressured {
                tracing::warn!(
                    count = count,
                    threshold = vault.pending_threshold,
                    "Vault backpressure activated"
                );
            } else if !over_threshold && was_backpressured {
                tracing::info!("Vault backpressure cleared");
            }

            if count == 0 {
                return (0, 0, 0);
            }
            tracing::info!(count = count, "Replaying pending settlements");
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to count pending settlements");
            return (0, 0, 0);
        }
    }

    // Fetch and replay
    let pending = match fetch_pending(pool).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(error = %e, "Failed to fetch pending settlements");
            return (0, 0, 0);
        }
    };

    let mut replayed = 0u32;
    let mut failed = 0u32;
    let mut evicted = 0u32;

    for (id, settlement, attempts) in &pending {
        // Dead-letter stale settlements that have exceeded max retry attempts:
        // the record survives in evicted_settlements for audit and manual
        // replay instead of being deleted.
        if *attempts >= MAX_SETTLEMENT_ATTEMPTS {
            tracing::error!(
                reservation_id = %settlement.reservation_id,
                settlement_type = %settlement.settlement_type,
                attempts = attempts,
                "Dead-lettering stale pending settlement after max attempts"
            );
            if let Err(e) = move_pending_to_evicted(pool, *id, settlement, *attempts).await {
                tracing::error!(
                    id = id,
                    error = %e,
                    "Failed to dead-letter stale settlement; keeping it pending for the next pass"
                );
            } else {
                evicted += 1;
            }
            continue;
        }

        match replay_one(vault, settlement).await {
            Ok(()) => {
                if let Err(e) = delete_pending(pool, *id).await {
                    tracing::error!(id = id, error = %e, "Failed to delete replayed settlement");
                } else {
                    replayed += 1;
                }
            }
            Err(e) => {
                tracing::warn!(
                    id = id,
                    reservation_id = %settlement.reservation_id,
                    error = %e,
                    "Failed to replay pending settlement"
                );
                let _ = increment_attempts(pool, *id).await;
                failed += 1;
            }
        }
    }

    if replayed > 0 || failed > 0 || evicted > 0 {
        tracing::info!(
            replayed = replayed,
            failed = failed,
            evicted = evicted,
            "Reconciliation pass complete"
        );
    }

    (replayed, failed, evicted)
}

/// Extract `error.code` from a vault error body (`{"error": {"code": ..., "message": ...}}`).
fn error_code(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("error")?
        .get("code")?
        .as_str()
        .map(str::to_string)
}

/// Extract the top-level `reason` from a vault 403 body.
fn policy_reason(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("reason")?
        .as_str()
        .filter(|r| !r.is_empty())
        .map(str::to_string)
}

/// Client-facing message for a vault policy denial reason.
fn policy_denied_message(reason: &str) -> String {
    match reason {
        "exceeds_max_transaction" | "exceeds_max_transaction_requires_approval" => {
            "Request denied: its estimated cost exceeds this agent's per-request spending limit. \
             Set or lower max_tokens, or ask the operator to raise the limit."
                .to_string()
        }
        "exceeds_daily_limit" => {
            "Request denied: this agent has reached its daily spending limit.".to_string()
        }
        "no_policy_configured" | "deny_all_policy" => {
            "Request denied: this agent has no spending policy. Ask the operator to set one."
                .to_string()
        }
        other => format!("Request denied by agent policy ({other})."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_estimate_reserve_msats() {
        // Rates per 1M: 10_000 / 30_000 (= legacy 10 / 30 per 1k)
        // 100 * 10000 / 1000 = 1000 msats
        // 200 * 30000 / 1000 = 6000 msats
        // base 1 sat = 1000 msats → total 8000
        let result = estimate_reserve_msats(100, 200, 10_000.0, 30_000.0, 1.0);
        assert_eq!(result, 8000);
    }

    #[test]
    fn test_estimate_reserve_zero_tokens() {
        let result = estimate_reserve_msats(0, 0, 10_000.0, 30_000.0, 5.0);
        assert_eq!(result, 5000);
    }

    #[test]
    fn test_estimate_reserve_large_request() {
        // 1000 * 10000 / 1000 = 10000 msats
        // 4096 * 30000 / 1000 = 122880 msats (ceil)
        let result = estimate_reserve_msats(1000, 4096, 10_000.0, 30_000.0, 0.0);
        assert_eq!(result, 10000 + 122880);
    }

    #[test]
    fn test_estimate_reserve_frontier_rates() {
        let result = estimate_reserve_msats(100, 4096, 10_000.0, 30_000.0, 2.0);
        assert_eq!(result, 125880);
    }

    #[test]
    fn test_settle_shortfall() {
        let resp = |actual| SettleResponse {
            settled: true,
            refunded_msats: Some(0),
            actual_msats: actual,
        };
        // Vault capped 2450 at the 2330 reservation
        assert_eq!(resp(Some(2330)).shortfall_msats(2450), Some(120));
        assert_eq!(resp(Some(2450)).shortfall_msats(2450), None);
        // Older vault without actual_msats: nothing to compare
        assert_eq!(resp(None).shortfall_msats(2450), None);
    }

    #[test]
    fn test_settle_response_without_actual_msats() {
        let resp: SettleResponse =
            serde_json::from_str(r#"{"settled":true,"refunded_msats":10}"#).unwrap();
        assert_eq!(resp.actual_msats, None);
    }

    #[test]
    fn test_agent_verify_cache_ttl() {
        // Generous margins so a loaded CI runner cannot flake the test:
        // the hit assert would need a >500ms stall between adjacent
        // statements to fail.
        let cache = AgentVerifyCache::with_ttl(Duration::from_millis(500));

        // Miss before any success
        assert!(!cache.is_verified("vtk_a"));

        // Hit after success
        cache.record_success("vtk_a");
        assert!(cache.is_verified("vtk_a"));
        assert!(!cache.is_verified("vtk_b"), "other tokens are unaffected");

        // Expired after the TTL
        std::thread::sleep(Duration::from_millis(700));
        assert!(!cache.is_verified("vtk_a"));
    }

    #[test]
    fn test_agent_verify_cache_prunes_expired_on_insert() {
        // Expired entries must not linger in the map once their TTL passes:
        // a later insert prunes them, so no bearer string outlives its TTL.
        let cache = AgentVerifyCache::with_ttl(Duration::from_millis(50));
        cache.record_success("vtk_old");
        std::thread::sleep(Duration::from_millis(80));

        cache.record_success("vtk_new");

        let inner = cache.inner.lock().unwrap();
        assert!(
            !inner.contains_key("vtk_old"),
            "expired entry pruned on insert"
        );
        assert!(inner.contains_key("vtk_new"));
    }

    #[test]
    fn test_error_code_parsing() {
        assert_eq!(
            error_code(r#"{"error":{"code":"invalid_agent_token","message":"x"}}"#).as_deref(),
            Some("invalid_agent_token")
        );
        assert_eq!(error_code(r#"{"error":"flat string"}"#), None);
        assert_eq!(error_code("not json"), None);
        assert_eq!(error_code(""), None);
    }

    #[test]
    fn test_policy_reason_parsing() {
        // Body arbstr-vault sends from /internal/reserve on a policy denial
        let body = r#"{"error":{"code":"policy_denied","message":"Reservation denied by agent policy: exceeds_daily_limit"},"reason":"exceeds_daily_limit"}"#;
        assert_eq!(policy_reason(body).as_deref(), Some("exceeds_daily_limit"));
        assert_eq!(policy_reason(r#"{"reason":""}"#), None);
        assert_eq!(policy_reason(r#"{"error":"mock vault error"}"#), None);
        assert_eq!(policy_reason("not json"), None);
    }

    #[test]
    fn test_policy_denied_message() {
        let msg = |r: &str| VaultError::PolicyDenied(r.into()).to_string();
        assert!(msg("exceeds_max_transaction").contains("max_tokens"));
        assert_eq!(
            msg("exceeds_max_transaction_requires_approval"),
            msg("exceeds_max_transaction")
        );
        assert!(msg("exceeds_daily_limit").contains("daily spending limit"));
        assert!(msg("deny_all_policy").contains("no spending policy"));
        assert!(msg("no_policy_configured").contains("no spending policy"));
        assert_eq!(
            msg("policy_engine_error"),
            "Request denied by agent policy (policy_engine_error)."
        );
        // Never echo a raw vault body
        assert!(!msg("exceeds_daily_limit").contains('{'));
    }

    #[test]
    fn test_vault_error_status_codes() {
        assert_eq!(VaultError::Unauthorized.status_code(), 401);
        assert_eq!(VaultError::InsufficientBalance.status_code(), 402);
        assert_eq!(VaultError::PolicyDenied("x".into()).status_code(), 403);
        assert_eq!(VaultError::RateLimited.status_code(), 429);
        assert_eq!(VaultError::Unavailable("x".into()).status_code(), 503);
        assert_eq!(VaultError::Other("x".into()).status_code(), 500);
    }
}
