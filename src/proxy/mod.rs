//! HTTP proxy server module.
//!
//! This module provides the OpenAI-compatible HTTP API that accepts
//! requests and forwards them to selected providers.

pub mod discovery;
mod handlers;
pub mod logs;
mod rate_limit;
pub mod retry;
mod server;
pub mod stats;
pub mod stream;
pub mod tokenstats;
pub mod types;
pub(crate) mod validation;
pub mod vault;

pub use server::{build_http_client, create_router, run_server, AppState, RequestId};
pub mod circuit_breaker;
pub use circuit_breaker::{
    CircuitBreakerRegistry, CircuitOpenError, CircuitSnapshot, CircuitState, PermitType, ProbeGuard,
};
pub use stream::{wrap_sse_stream, StreamResult, StreamResultHandle, StreamUsage};
pub use types::{
    ensure_stream_options, ChatCompletionRequest, ChatCompletionResponse, Message, MessageContent,
    StreamOptions,
};
