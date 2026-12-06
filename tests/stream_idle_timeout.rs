//! Regression tests for the outbound HTTP client's timeout semantics.
//!
//! The client used to carry a 120s *total* timeout, which aborted any
//! streaming response longer than two minutes mid-flight: broken stream,
//! no `[DONE]`, no usage extracted, generation released. It now has a
//! connect timeout plus a *read* (idle) timeout: a stream that keeps
//! sending data runs as long as it needs, and only a stalled stream
//! errors.
//!
//! These tests drive [`build_http_client`] directly against local SSE
//! servers, with a small idle timeout so the semantics are observable in
//! milliseconds instead of minutes.

use std::time::{Duration, Instant};

use arbstr::proxy::build_http_client;
use axum::routing::post;
use bytes::Bytes;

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
    let client = build_http_client(idle).unwrap();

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

    let client = build_http_client(idle).unwrap();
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
    let client = build_http_client(idle).unwrap();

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
