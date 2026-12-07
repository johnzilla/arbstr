//! The proxy must accept LLM-sized request bodies.
//!
//! Axum's default body limit is 2MB; a ~500K-character prompt
//! (~125-170K tokens — normal for modern model contexts) exceeds it and
//! would be rejected with a confusing 413 before any routing logic runs.
//! `create_router` lifts the limit to 32MB; these tests pin that.

mod common;

use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn large_prompt_body_is_not_rejected_as_too_large() {
    // Free mode with auth_token: the request must pass the auth middleware
    // AND the Json extractor (proving the body limit is lifted), then fail
    // on the unreachable provider — not with a 413 before routing.
    let app = common::setup_free_proxy_test_app_with_tokens(
        "http://127.0.0.1:9",
        Some("test-auth"),
        None,
    );

    // ~2.6MB of content: comfortably over axum's old 2MB default.
    let big_content = "x".repeat(2_600_000);
    let body = serde_json::json!({
        "model": "gpt-4o",
        "stream": true,
        "messages": [{"role": "user", "content": big_content}]
    })
    .to_string();
    assert!(
        body.len() > 2 * 1024 * 1024,
        "body must exceed axum's old 2MB default"
    );

    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer test-auth")
        .body(axum::body::Body::from(body))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::BAD_GATEWAY,
        "2.6MB prompt must reach the handler and fail on the dead upstream, not on the body limit"
    );
}

#[tokio::test]
async fn bodies_over_the_ceiling_are_still_rejected() {
    // The lift must not remove the limit: a body just over 32MB still
    // 413s at the extractor (with auth already passed).
    let app = common::setup_free_proxy_test_app_with_tokens(
        "http://127.0.0.1:9",
        Some("test-auth"),
        None,
    );

    let body = serde_json::json!({
        "model": "gpt-4o",
        "stream": true,
        "messages": [{"role": "user", "content": "x".repeat(33 * 1024 * 1024)}]
    })
    .to_string();
    assert!(
        body.len() > 32 * 1024 * 1024,
        "body must exceed the ceiling"
    );

    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer test-auth")
        .body(axum::body::Body::from(body))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "33MB body must still hit the 32MB ceiling"
    );
}

#[tokio::test]
async fn auth_still_applies_to_large_bodies() {
    // The lifted limit must not bypass auth: a large body without a bearer
    // is still 401.
    let app = common::setup_free_proxy_test_app_with_tokens(
        "http://127.0.0.1:9",
        Some("test-auth"),
        None,
    );

    let body = serde_json::json!({
        "model": "gpt-4o",
        "stream": true,
        "messages": [{"role": "user", "content": "x".repeat(2_600_000)}]
    })
    .to_string();

    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
