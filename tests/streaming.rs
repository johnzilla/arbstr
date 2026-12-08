//! Streaming responses through the router: the client sees the provider's
//! events, then arbstr's trailing cost event, then exactly one `[DONE]`.

mod common;

use axum::http::Request;
use axum::routing::post;
use tower::ServiceExt;

async fn start_streaming_provider() -> String {
    let body = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n",
        "data: [DONE]\n\n",
    );
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(body))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{}", addr)
}

async fn start_rejecting_provider(status: axum::http::StatusCode) -> String {
    let app =
        axum::Router::new().route("/v1/chat/completions", post(move || async move { status }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{}", addr)
}

async fn start_failing_provider() -> String {
    start_rejecting_provider(axum::http::StatusCode::SERVICE_UNAVAILABLE).await
}

/// A streaming provider that counts how many times it was actually called.
async fn start_counting_stream_provider() -> (String, std::sync::Arc<std::sync::Mutex<u32>>) {
    let body = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n",
        "data: [DONE]\n\n",
    );
    let calls = std::sync::Arc::new(std::sync::Mutex::new(0));
    let calls_for_handler = calls.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls = calls_for_handler.clone();
            async move {
                *calls.lock().unwrap() += 1;
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{}", addr), calls)
}

#[tokio::test]
async fn stream_ends_with_cost_event_and_a_single_done() {
    let provider_url = start_streaming_provider().await;
    let app = common::setup_free_proxy_test_app(&provider_url);

    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({
                "model": "gpt-4o",
                "stream": true,
                "messages": [{"role": "user", "content": "hello"}]
            })
            .to_string(),
        ))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();

    assert_eq!(text.matches("[DONE]").count(), 1, "stream: {text}");
    assert!(text.trim_end().ends_with("data: [DONE]"), "stream: {text}");
    let cost_event = text.find("\"arbstr\"").expect("trailing arbstr event");
    assert!(cost_event < text.find("[DONE]").unwrap());
    assert!(
        text.contains("\"content\":\"hi\""),
        "provider events forwarded"
    );
}

#[tokio::test]
async fn streaming_retries_5xx_then_falls_back() {
    // The cheapest candidate always 503s; the fallback streams. Nothing
    // reaches the client before the fallback's 200 headers, so the retry is
    // transparent: the client sees one working stream.
    let failing_url = start_failing_provider().await;
    let stream_url = start_streaming_provider().await;

    let mut flaky = common::test_provider("flaky-cheap");
    flaky.url = format!("{}/v1", failing_url);
    flaky.input_rate = 1000.0;
    flaky.output_rate = 1000.0;
    let mut solid = common::test_provider("solid-stream");
    solid.url = format!("{}/v1", stream_url);

    let (app, registry) = common::setup_circuit_test_app(vec![flaky, solid]);

    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({
                "model": "gpt-4o",
                "stream": true,
                "messages": [{"role": "user", "content": "hello"}]
            })
            .to_string(),
        ))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);

    // The retry chain is visible to the operator: 3 failed attempts on the
    // primary. The successful fallback is not a retry — the winner is named
    // in the provider header.
    let retries = response
        .headers()
        .get("x-arbstr-retries")
        .and_then(|v| v.to_str().ok())
        .expect("retries header on a retried stream")
        .to_string();
    assert_eq!(retries, "3/flaky-cheap");
    let winner = response
        .headers()
        .get("x-arbstr-provider")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(winner, "solid-stream", "fallback served the stream");

    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        text.contains("\"content\":\"hi\""),
        "fallback stream forwarded: {text}"
    );
    assert_eq!(text.matches("[DONE]").count(), 1, "stream: {text}");

    // Each failed attempt records a circuit failure for the flaky provider
    assert_eq!(
        registry.failure_count("flaky-cheap"),
        Some(3),
        "three failed attempts must record three circuit failures"
    );
}

#[tokio::test]
async fn streaming_4xx_does_not_fall_back() {
    // A 400 is permanent: the chain must stop without calling the fallback.
    let rejecting_url = start_rejecting_provider(axum::http::StatusCode::BAD_REQUEST).await;
    let (stream_url, stream_calls) = start_counting_stream_provider().await;

    let mut rejecting = common::test_provider("rejecting-cheap");
    rejecting.url = format!("{}/v1", rejecting_url);
    rejecting.input_rate = 1000.0;
    rejecting.output_rate = 1000.0;
    let mut solid = common::test_provider("solid-stream");
    solid.url = format!("{}/v1", stream_url);

    let (app, _registry) = common::setup_circuit_test_app(vec![rejecting, solid]);

    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({
                "model": "gpt-4o",
                "stream": true,
                "messages": [{"role": "user", "content": "hello"}]
            })
            .to_string(),
        ))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert!(
        !response.status().is_success(),
        "a 400 must surface as an error, got {}",
        response.status()
    );

    let retries = response
        .headers()
        .get("x-arbstr-retries")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert_eq!(retries, "1/rejecting-cheap", "one attempt, no retry");

    assert_eq!(
        *stream_calls.lock().unwrap(),
        0,
        "a non-retryable 4xx must never reach the fallback"
    );
}
