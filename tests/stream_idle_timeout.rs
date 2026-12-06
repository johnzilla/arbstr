//! Regression tests for the outbound HTTP client's timeout semantics and
//! the streaming path that depends on them.
//!
//! The client used to carry a 120s *total* timeout, which aborted any
//! streaming response longer than two minutes mid-flight: broken stream,
//! no `[DONE]`, no usage extracted, reservation neither settled nor
//! released. It now has a connect timeout, a *read* (idle) timeout that
//! resets on every byte, and a generous total ceiling so a drip-forever
//! stream still ends.
//!
//! The first four tests drive [`build_http_client`] directly against
//! local SSE servers, with small timeouts so the semantics are
//! observable in milliseconds instead of minutes. The last two drive the
//! full proxy with a mock vault: a stalled stream must end with the
//! reservation released (or settled at actual cost when usage arrived
//! first) — not spin the forwarder task and hold the reservation forever.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arbstr::proxy::build_http_client;
use axum::routing::post;
use bytes::Bytes;
use futures::StreamExt;
use http::Request;
use tower::ServiceExt;

/// Total timeout generous enough never to fire in the client-semantics
/// tests below (they all finish in ~1s).
const LOOSE_TOTAL: Duration = Duration::from_secs(5);

// ============================================================================
// Client semantics
// ============================================================================

/// Start an SSE provider at `/v1/chat/completions` that sends each
/// `(delay, payload)` pair in order, sleeping for `delay` first. The stream
/// ends after the last payload; a long delay before a final payload
/// simulates a provider that stalls with the connection still open.
async fn start_sse_provider(schedule: Vec<(Duration, Bytes)>) -> String {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let schedule = schedule.clone();
            async move {
                let stream = futures::stream::unfold(schedule, |sched| async move {
                    let ((delay, payload), rest) = sched.split_first()?;
                    tokio::time::sleep(*delay).await;
                    Some((Ok::<_, std::io::Error>(payload.clone()), rest.to_vec()))
                });
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

/// Start an SSE provider that sends `payload` every `interval`, forever:
/// a stream that never stalls and never ends.
async fn start_dripping_provider(interval: Duration, payload: Bytes) -> String {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let payload = payload.clone();
            let interval = interval;
            async move {
                let stream = futures::stream::unfold(interval, move |interval| {
                    let payload = payload.clone();
                    async move {
                        tokio::time::sleep(interval).await;
                        Some((Ok::<_, std::io::Error>(payload), interval))
                    }
                });
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

fn sse(payload: &str) -> Bytes {
    Bytes::from(format!("data: {payload}\n\n"))
}

/// A stream whose *total* duration exceeds the idle timeout, but which
/// never stalls for the idle timeout, must complete in full. Under the old
/// total-timeout client this stream was cut off mid-flight.
#[tokio::test]
async fn long_stream_survives_beyond_the_idle_timeout() {
    let idle = Duration::from_millis(500);
    let gap = Duration::from_millis(50);

    // 22 events 50ms apart: ~1.1s total, no single gap anywhere near 500ms.
    let mut schedule: Vec<(Duration, Bytes)> = (0..20)
        .map(|i| {
            (
                gap,
                sse(&format!(
                    "{{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{i}\"}}}}]}}"
                )),
            )
        })
        .collect();
    schedule.push((
        gap,
        sse("{\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}"),
    ));
    schedule.push((gap, sse("[DONE]")));

    let url = start_sse_provider(schedule).await;
    let client = build_http_client(LOOSE_TOTAL, idle).unwrap();

    let started = Instant::now();
    let response = client
        .post(format!("{url}/chat/completions"))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body = response.bytes().await.expect("stream must complete");
    let text = String::from_utf8(body.to_vec()).unwrap();

    // The whole stream arrived: every chunk, the usage event, and [DONE].
    for i in 0..20 {
        assert!(
            text.contains(&format!("\"content\":\"{i}\"")),
            "chunk {i} missing"
        );
    }
    assert!(text.contains("prompt_tokens"));
    assert_eq!(text.matches("[DONE]").count(), 1);
    assert!(
        started.elapsed() >= idle,
        "total duration must exceed the idle timeout for this test to mean anything"
    );
}

/// A provider that accepts the connection but never sends response headers
/// must also error at the idle timeout, not hang the request forever
/// (the old total timeout bounded this case too).
#[tokio::test]
async fn silent_provider_errors_at_the_idle_timeout() {
    let idle = Duration::from_millis(500);

    // Accept connections and hold them open, never writing a byte.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });

    let client = build_http_client(LOOSE_TOTAL, idle).unwrap();
    let started = Instant::now();
    let err = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .send()
        .await
        .expect_err("silent provider must error, not hang");
    assert!(err.is_timeout(), "expected a timeout error, got: {err}");

    let elapsed = started.elapsed();
    assert!(
        elapsed >= idle,
        "errored before the idle timeout elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < idle + Duration::from_secs(5),
        "took far longer than the idle timeout: {elapsed:?}"
    );
}

/// A stream that stalls mid-flight (connection open, no bytes) must error
/// once the silence reaches the idle timeout — not hang forever.
#[tokio::test]
async fn stalled_stream_errors_at_the_idle_timeout() {
    let idle = Duration::from_millis(500);

    // One chunk, then silence: the next payload is scheduled 30s out and
    // never arrives. The connection stays open the whole time.
    let schedule = vec![
        (Duration::from_millis(10), sse("{\"choices\":[]}")),
        (Duration::from_secs(30), sse("[DONE]")),
    ];

    let url = start_sse_provider(schedule).await;
    let client = build_http_client(LOOSE_TOTAL, idle).unwrap();

    let started = Instant::now();
    let response = client
        .post(format!("{url}/chat/completions"))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let err = response
        .bytes()
        .await
        .expect_err("stalled stream must error, not hang");
    assert!(err.is_timeout(), "expected a timeout error, got: {err}");

    let elapsed = started.elapsed();
    assert!(
        elapsed >= idle,
        "errored before the idle timeout elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < idle + Duration::from_secs(5),
        "took far longer than the idle timeout: {elapsed:?}"
    );
}

/// A stream that never stalls — SSE comments every 100ms, faster than the
/// 500ms idle timeout — must still end at the *total* timeout: a
/// drip-forever provider cannot hold the connection, the forwarder task
/// and the reservation indefinitely.
#[tokio::test]
async fn drip_stream_is_cut_by_the_total_timeout() {
    let idle = Duration::from_millis(500);
    let total = Duration::from_secs(1);

    let url = start_dripping_provider(
        Duration::from_millis(100),
        Bytes::from_static(b": ping\n\n"),
    )
    .await;
    let client = build_http_client(total, idle).unwrap();

    let started = Instant::now();
    let response = client
        .post(format!("{url}/chat/completions"))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let err = response
        .bytes()
        .await
        .expect_err("drip stream must be cut by the total timeout");
    assert!(err.is_timeout(), "expected a timeout error, got: {err}");

    let elapsed = started.elapsed();
    assert!(
        elapsed >= total,
        "cut before the total timeout elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < total + Duration::from_secs(5),
        "took far longer than the total timeout: {elapsed:?}"
    );
}

// ============================================================================
// Proxy level: a stalled stream must settle or release, never hang
// ============================================================================

type CallLog = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

/// Minimal mock vault: logs reserve/settle/release calls.
async fn start_mock_vault() -> (String, CallLog) {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));

    let reserve_log = log.clone();
    let settle_log = log.clone();
    let release_log = log.clone();

    let app = axum::Router::new()
        .route(
            "/internal/reserve",
            post(move |body: axum::Json<serde_json::Value>| {
                let log = reserve_log.clone();
                async move {
                    log.lock().unwrap().push(("reserve".into(), body.0));
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"reservation_id": "res-test-123"})),
                    )
                }
            }),
        )
        .route(
            "/internal/settle",
            post(move |body: axum::Json<serde_json::Value>| {
                let log = settle_log.clone();
                async move {
                    log.lock().unwrap().push(("settle".into(), body.0));
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"settled": true, "refunded_msats": 0})),
                    )
                }
            }),
        )
        .route(
            "/internal/release",
            post(move |body: axum::Json<serde_json::Value>| {
                let log = release_log.clone();
                async move {
                    log.lock().unwrap().push(("release".into(), body.0));
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"released": true})),
                    )
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), log)
}

/// Start an SSE provider that streams `prefix` chunks, then goes silent
/// with the connection held open: the stream never yields another byte.
async fn start_stalling_provider(prefix: Vec<Bytes>) -> String {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let prefix = prefix.clone();
            async move {
                let head = futures::stream::iter(prefix.into_iter().map(Ok::<_, std::io::Error>));
                let stream = head.chain(futures::stream::pending());
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Poll the vault call log for `op` for up to ~3s, returning its body.
async fn wait_for_vault_op(log: &CallLog, op: &str) -> Option<serde_json::Value> {
    for _ in 0..60 {
        let found = {
            let calls = log.lock().unwrap();
            calls
                .iter()
                .rev()
                .find(|(o, _)| o == op)
                .map(|(_, body)| body.clone())
        };
        if let Some(body) = found {
            return Some(body);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

fn streaming_request() -> http::Request<axum::body::Body> {
    Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer agent-token-abc")
        .body(axum::body::Body::from(
            r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        ))
        .unwrap()
}

/// A stream that stalls before any usage event must release the
/// reservation — not hold it forever while the forwarder spins on the
/// erroring body.
#[tokio::test]
async fn stalled_stream_releases_the_reservation() {
    let (vault_url, vault_log) = start_mock_vault().await;
    // One content chunk, then silence: no usage, no [DONE].
    let provider_url = start_stalling_provider(vec![sse(
        "{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}",
    )])
    .await;

    // 500ms idle timeout so the stall is observable in milliseconds.
    let app = common::setup_vault_test_app_with_client(
        &vault_url,
        &provider_url,
        None,
        None,
        build_http_client(LOOSE_TOTAL, Duration::from_millis(500)).unwrap(),
    );

    let response = app.oneshot(streaming_request()).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);

    // The client's body errors once the proxy's read-idle timeout fires.
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect_err("stalled stream must error the client body, not hang");

    // The reservation is released, not settled: no usage ever arrived.
    let release = wait_for_vault_op(&vault_log, "release")
        .await
        .expect("reservation must be released after a stalled stream");
    assert_eq!(release["reservation_id"], "res-test-123");
    assert_eq!(release["reason"], "stream_incomplete_no_usage");
    assert!(
        vault_log
            .lock()
            .unwrap()
            .iter()
            .all(|(op, _)| op != "settle"),
        "no usage was extracted, so nothing should settle"
    );
}

/// A stream that stalls *after* a usage event must settle at actual cost —
/// the tokens were generated and the provider will bill for them.
#[tokio::test]
async fn stalled_stream_after_usage_settles_at_actual_cost() {
    let (vault_url, vault_log) = start_mock_vault().await;
    // Content, then usage, then silence before [DONE].
    let provider_url = start_stalling_provider(vec![
        sse("{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}"),
        sse("{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}"),
    ])
    .await;

    let app = common::setup_vault_test_app_with_client(
        &vault_url,
        &provider_url,
        None,
        None,
        build_http_client(LOOSE_TOTAL, Duration::from_millis(500)).unwrap(),
    );

    let response = app.oneshot(streaming_request()).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);

    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect_err("stalled stream must error the client body, not hang");

    // Usage was already extracted, so the reservation settles at cost.
    let settle = wait_for_vault_op(&vault_log, "settle")
        .await
        .expect("reservation must settle once usage was extracted");
    assert_eq!(settle["reservation_id"], "res-test-123");
    // cheap-local rates are 1000/5000 sats per 1M tokens: 10 prompt +
    // 2 completion tokens = 0.02 sats = 20 msats. Pin the exact value so a
    // zero-cost settle cannot pass.
    assert_eq!(settle["actual_msats"], 20, "settle body: {settle}");
    assert!(
        vault_log
            .lock()
            .unwrap()
            .iter()
            .all(|(op, _)| op != "release"),
        "usage arrived, so the reservation must not be released"
    );
}
