//! LLM Client Trait and Retry Logic
//!
//! This module provides a unified interface for LLM providers with robust retry logic,
//! exponential backoff, and proper error classification.
//!
//! # Architecture
//!
//! - `LlmClient` trait: Async interface for LLM providers (DeepSeek, `OpenAI`, etc.)
//! - `RetryConfig`: Configurable retry behavior with exponential backoff and jitter
//! - `LlmError`: Classified errors with retryability information

//! - `with_retry`: Generic retry wrapper for any async operation
//!
//! # Example
//!
//! ```ignore
//! use crate::llm_client::{LlmClient, RetryConfig, with_retry};
//!
//! let config = RetryConfig::default();
//! let result = with_retry(&config, || async {
//!     client.create_message(request).await
//! }, None).await;
//! ```

pub mod rate_limit;

use crate::config::{RateLimitRetryPolicy, RetryPolicy};
use crate::models::{MessageRequest, MessageResponse, StreamEvent};
use anyhow::Result;
use serde_json::Value;
use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(test)]
pub mod mock;

// === LlmClient Trait ===

/// Type alias for boxed stream of SSE events
pub type StreamEventBox =
    Pin<Box<dyn futures_util::Stream<Item = Result<StreamEvent>> + Send + 'static>>;

/// Marks local preparation performed during dispatch on an ordinary route.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct DeferredStreamPreparationError(pub anyhow::Error);

/// Request-local preparation reused by transport retries, never a global cache.
/// Provider payloads remain opaque to the Engine and are not logged or serialized.
#[derive(Clone)]
pub struct PreparedStreamCall {
    pub request: MessageRequest,
    pub operation_identity: Option<String>,
    pub(crate) requires_native_tool_calls: bool,
    /// The decoder has seen a native batch whose events are still buffered.
    pub(crate) responses_tool_seen: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) extra_mixed_replay_tokens: usize,
    pub(crate) request_admission: Option<crate::config::ModelRequestAdmission>,
    transport: Option<Arc<dyn Any + Send + Sync>>,
}

impl PreparedStreamCall {
    #[must_use]
    pub fn plain(request: MessageRequest) -> Self {
        Self {
            request,
            operation_identity: None,
            requires_native_tool_calls: false,
            responses_tool_seen: None,
            extra_mixed_replay_tokens: 0,
            request_admission: None,
            transport: None,
        }
    }
    #[must_use]
    pub fn with_transport<T: Any + Send + Sync>(
        request: MessageRequest,
        identity: String,
        payload: T,
    ) -> Self {
        Self::with_optional_transport(request, Some(identity), payload)
    }
    pub(crate) fn with_optional_transport<T: Any + Send + Sync>(
        request: MessageRequest,
        identity: Option<String>,
        payload: T,
    ) -> Self {
        Self {
            request,
            operation_identity: identity,
            requires_native_tool_calls: false,
            responses_tool_seen: None,
            extra_mixed_replay_tokens: 0,
            request_admission: None,
            transport: Some(Arc::new(payload)),
        }
    }
    pub(crate) fn responses_tool_seen(&self) -> bool {
        self.responses_tool_seen
            .as_ref()
            .is_some_and(|seen| seen.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(crate) fn reset_responses_tool_seen(&self) {
        if let Some(seen) = &self.responses_tool_seen {
            seen.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    #[must_use]
    pub fn transport<T: Any>(&self) -> Option<&T> {
        self.transport.as_ref()?.downcast_ref()
    }

    pub(crate) fn shared_transport<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.transport.as_ref()?.clone().downcast::<T>().ok()
    }
}

/// Compatibility identity for callers explicitly requesting a conservative
/// caller-request hash. The Engine also uses it as a private recovery identity
/// when no prepared transport identity is available; it never enables a wire header.
pub fn caller_stream_operation_identity(
    provider: &str,
    base_url: Option<&str>,
    request: &MessageRequest,
) -> Result<String> {
    Ok(crate::hashing::sha256_hex(&serde_json::to_vec(&(
        provider, base_url, request,
    ))?))
}

/// Unified interface for LLM providers.
///
/// This trait abstracts over different LLM APIs (DeepSeek, `OpenAI`, etc.)
/// allowing the agent to work with any provider that implements this interface.
///
/// # Implementation Notes
///
/// - All methods are async and require `Send + Sync` for thread safety
/// - The `create_message_stream` method returns a pinned boxed stream for SSE
/// - Implementations should handle their own authentication and base URL configuration
#[allow(async_fn_in_trait, dead_code)] // Trait methods are part of the LLM provider interface
pub trait LlmClient: Send + Sync {
    /// Returns the provider name (e.g., "openai", "deepseek")
    fn provider_name(&self) -> &'static str;

    /// Returns the model identifier being used
    fn model(&self) -> &str;

    /// Creates a non-streaming message completion
    fn create_message(
        &self,
        request: MessageRequest,
    ) -> impl Future<Output = Result<MessageResponse>> + Send;

    /// Creates a streaming message completion
    ///
    /// Returns a stream of SSE events that should be consumed until completion.
    fn create_message_stream(
        &self,
        request: MessageRequest,
    ) -> impl Future<Output = Result<StreamEventBox>> + Send;

    /// Dispatch one logical call. Retry owners reuse the ID; a new call gets
    /// a new ID even when its prompt is identical. Existing providers retain
    /// their behavior unless they explicitly opt into transport idempotency.
    fn create_message_for_operation(
        &self,
        request: MessageRequest,
        _operation_id: Uuid,
    ) -> impl Future<Output = Result<MessageResponse>> + Send {
        self.create_message(request)
    }

    /// Creates a non-streaming message completion WITHOUT consulting or
    /// updating the process-global response cache. Default: the ordinary
    /// cached path. Round-29: the Auto-Review guardian consult goes through
    /// this override — the reviewer is deliberately stateless
    /// (`core/engine/reviewer.rs`), and a replayed verdict is a verdict
    /// nobody reached this time: a cached ALLOW would execute a call the
    /// guardian was never asked about (probe-pinned: two sibling tests whose
    /// mock servers collided on a reused ephemeral port saw the deny test
    /// replay the allow test's cached verdict and run the call). The Auto
    /// router classifier already bypasses the cache for the same reason.
    fn create_message_without_response_cache(
        &self,
        request: MessageRequest,
    ) -> impl Future<Output = Result<MessageResponse>> + Send {
        self.create_message(request)
    }

    /// Live-guardian variant of [`Self::create_message_without_response_cache`]:
    /// the consult still goes out UNCACHED — a replayed verdict is a verdict
    /// nobody reached this time — but it remains an ORDINARY production call
    /// for scheduling. The shared provider rate bucket, the configured
    /// concurrency limiter, and the operation permit all stay in force, so
    /// the consult is accounted through the same pacing every concurrent
    /// request observes. Default: the preview-uncached path, which is right
    /// for mocks and adapters that carry no provider scheduling state.
    /// Round-31: the live reviewer reused the preview helper, whose
    /// isolation deliberately detaches exactly those, and a real consult on
    /// the child's configured provider could then run while that provider's
    /// shared slots were full, invisible to the limiter.
    fn create_message_uncached_shared_scheduling(
        &self,
        request: MessageRequest,
    ) -> impl Future<Output = Result<MessageResponse>> + Send {
        self.create_message_without_response_cache(request)
    }

    fn create_message_stream_for_operation(
        &self,
        request: MessageRequest,
        _operation_id: Uuid,
    ) -> impl Future<Output = Result<StreamEventBox>> + Send {
        self.create_message_stream(request)
    }

    fn prepare_stream_call(&self, request: MessageRequest) -> Result<PreparedStreamCall> {
        Ok(PreparedStreamCall::plain(request))
    }

    fn create_prepared_message_stream_for_operation(
        &self,
        prepared: PreparedStreamCall,
        operation_id: Uuid,
    ) -> impl Future<Output = Result<StreamEventBox>> + Send {
        self.create_message_stream_for_operation(prepared.request, operation_id)
    }

    /// Dispatch a prepared call that will remain available for transport retry.
    fn dispatch_prepared_message_stream(
        &self,
        prepared: &PreparedStreamCall,
        operation_id: Uuid,
    ) -> impl Future<Output = Result<StreamEventBox>> + Send {
        self.create_prepared_message_stream_for_operation(prepared.clone(), operation_id)
    }

    /// Conservative fallback identity over the full caller request, including
    /// local metadata. It may split retries whose normalized wire bodies match.
    /// Transports that opt into real idempotency headers must override this
    /// with their prepared wire body, endpoint and route identity.
    fn stream_operation_identity(&self, request: &MessageRequest) -> Result<String> {
        caller_stream_operation_identity(self.provider_name(), self.billing_base_url(), request)
    }

    /// Optional health check to verify API connectivity
    fn health_check(&self) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(true) }
    }

    /// The concrete base URL requests go to, when the implementation knows it.
    ///
    /// Background cost accrual uses this for billing provenance only: it is
    /// reduced to a non-secret surface classification and a SHA-256 fingerprint
    /// before being recorded, and the URL itself is never persisted or logged
    /// (#4318). The default is `None` so an implementation that cannot report a
    /// stable endpoint yields "unknown endpoint" — which fails closed — rather
    /// than being assumed to be the provider's public API.
    fn billing_base_url(&self) -> Option<&str> {
        None
    }

    /// Non-secret limits frozen with the resolved route, when available.
    fn route_limits(&self) -> Option<codewhale_config::route::RouteLimits> {
        None
    }

    /// Output cap for a request sent through this exact client route.
    fn effective_max_output_tokens(&self, requested_model: &str) -> u32 {
        let route = self.effective_route_envelope(requested_model, chrono::Utc::now());
        crate::route_budget::effective_max_output_tokens_for_route(
            route.provider,
            &route.model,
            self.route_limits(),
        )
    }

    /// Freeze the non-secret effective route immediately before a request is
    /// dispatched. Implementations with richer configured identity/billing
    /// facts should override this fail-closed default.
    fn effective_route_envelope(
        &self,
        requested_model: &str,
        dispatched_at: chrono::DateTime<chrono::Utc>,
    ) -> crate::cost_status::EffectiveRouteEnvelope {
        let provider = crate::config::ApiProvider::parse(self.provider_name())
            .unwrap_or(crate::config::ApiProvider::Custom);
        crate::cost_status::EffectiveRouteEnvelope::capture(
            None,
            provider,
            self.provider_name(),
            requested_model,
            self.billing_base_url(),
            dispatched_at,
        )
    }
}

// === Authentication diagnostics ===

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticationErrorDetail {
    message: String,
}

impl AuthenticationErrorDetail {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub fn to_user_message(&self) -> String {
        self.message.clone()
    }
}

impl From<String> for AuthenticationErrorDetail {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for AuthenticationErrorDetail {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

// === LlmError - Classified Error Types ===

/// Evidence captured when an HTTP response explicitly identifies plan quota
/// exhaustion. The private field prevents callers outside this parser module
/// from manufacturing the durable classification from arbitrary text.
#[derive(Debug)]
pub struct QuotaExhaustionError {
    message: String,
}

impl QuotaExhaustionError {
    fn from_http_message(message: String) -> Self {
        Self { message }
    }

    pub(crate) fn into_message(self) -> String {
        self.message
    }
}

/// Classified LLM errors with retryability information.
///
/// This enum categorizes API errors to enable smart retry decisions.
/// Some errors (rate limits, transient server errors) are retryable,
/// while others (auth failures, invalid requests) should fail immediately.
#[derive(Debug)]
pub enum LlmError {
    /// Rate limit exceeded (HTTP 429)
    /// Contains optional Retry-After duration from server
    RateLimited {
        message: String,
        retry_after: Option<Duration>,
    },
    /// A long-lived quota window. Preserve the checkpoint; resume requires task policy or user action.
    QuotaWindow {
        message: String,
        retry_after: Option<Duration>,
    },

    /// The provider explicitly reported that the account's plan quota is exhausted.
    ///
    /// Unlike an ordinary 429 rate limit, retrying the same request after a short
    /// backoff cannot resolve this condition. This variant is constructed only at
    /// the provider HTTP response boundary from explicit quota evidence.
    QuotaExhausted(QuotaExhaustionError),

    /// Server error (HTTP 5xx)
    ServerError { status: u16, message: String },

    /// Network connectivity error
    NetworkError(String),

    /// Request timed out
    Timeout(Duration),

    /// Authentication failed (HTTP 401, selected HTTP 403, or provider-native codes)
    AuthenticationError(AuthenticationErrorDetail),

    /// Authorization or provider-side blocking failed (HTTP 403)
    AuthorizationError(String),

    /// Invalid request parameters (HTTP 400)
    InvalidRequest { status: u16, message: String },

    /// Model-specific error (model not found, etc.)
    ModelError(String),

    /// Content policy violation (safety filters)
    ContentPolicyError(String),

    /// Failed to parse API response
    ParseError(String),

    /// Context length exceeded
    ContextLengthError(String),

    /// Catch-all for other errors
    Other(String),
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlmError::QuotaWindow {
                message,
                retry_after,
            } => write!(
                f,
                "Rate limit exceeded: {message}; quota window reset in {retry_after:?}"
            ),
            LlmError::RateLimited { message, .. } => write!(f, "Rate limit exceeded: {message}"),
            LlmError::QuotaExhausted(error) => {
                write!(f, "Provider plan quota exhausted: {}", error.message)
            }
            LlmError::ServerError { status, message } => {
                write!(f, "Server error ({status}): {message}")
            }
            LlmError::NetworkError(msg) => write!(f, "Network error: {msg}"),
            LlmError::Timeout(d) => write!(f, "Request timed out after {d:?}"),
            LlmError::AuthenticationError(auth) => {
                write!(f, "Authentication failed: {}", auth.to_user_message())
            }
            LlmError::AuthorizationError(msg) => write!(f, "Authorization failed: {msg}"),
            LlmError::InvalidRequest { status, message } => {
                write!(f, "Invalid request ({status}): {message}")
            }
            LlmError::ModelError(msg) => write!(f, "Model error: {msg}"),
            LlmError::ContentPolicyError(msg) => write!(f, "Content policy violation: {msg}"),
            LlmError::ParseError(msg) => write!(f, "Response parsing error: {msg}"),
            LlmError::ContextLengthError(msg) => write!(f, "Context length exceeded: {msg}"),
            LlmError::Other(msg) => write!(f, "LLM error: {msg}"),
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    fn for_recovery_budget(self, remaining: Duration) -> Self {
        match self {
            Self::RateLimited {
                message,
                retry_after: Some(minimum),
            } if minimum >= remaining => Self::QuotaWindow {
                message,
                retry_after: Some(minimum),
            },
            error => error,
        }
    }

    /// Determines if this error is potentially transient and worth retrying.
    ///
    /// Retryable errors:
    /// - Rate limits (with backoff)
    /// - Server errors (5xx)
    /// - Network errors (connection issues)
    /// - Timeouts
    ///
    /// Non-retryable errors:
    /// - Provider plan quota exhaustion
    /// - Authentication failures
    /// - Invalid requests
    /// - Content policy violations
    /// - Context length errors
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            LlmError::RateLimited { .. }
                | LlmError::ServerError { .. }
                | LlmError::NetworkError(_)
                | LlmError::Timeout(_)
        )
    }

    /// Returns the server-suggested retry delay if available.
    ///
    /// This is typically present for rate limit errors when the server
    /// provides a Retry-After header.
    pub fn suggested_retry_delay(&self) -> Option<Duration> {
        match self {
            LlmError::RateLimited { retry_after, .. }
            | LlmError::QuotaWindow { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Constructs an `LlmError` from HTTP status code and response body.
    ///
    /// Performs heuristic classification based on:
    /// - Status code (429 = rate limit, 401/403 = auth, 499/5xx = transient upstream error)
    /// - Response body keywords (`context_length`, `content_policy`, safety, etc.)
    pub fn from_http_response(status: u16, body: &str) -> Self {
        if matches!(status, 400 | 402 | 429) && has_explicit_quota_evidence(body) {
            return LlmError::QuotaExhausted(QuotaExhaustionError::from_http_message(
                body.to_string(),
            ));
        }

        match status {
            429 => LlmError::RateLimited {
                message: body.to_string(),
                retry_after: None,
            },
            401 => Self::authentication_error(body),
            403 => {
                if looks_like_authentication_failure(body) {
                    Self::authentication_error(body)
                } else {
                    LlmError::AuthorizationError(body.to_string())
                }
            }
            400 => {
                // Classify 400 errors by examining the response body
                let body_lower = body.to_lowercase();
                // An "unsupported parameter" 400 names the offending field
                // (often `max_output_tokens` or another *token* field), which
                // the generic keyword rules below would misread as a context
                // window overflow. Parameter shape errors are invalid
                // requests, not prompt-size errors, so they get their own
                // branch ahead of the heuristic.
                if body_lower.contains("unsupported parameter")
                    || body_lower.contains("invalid_request_error")
                        && body_lower.contains("parameter")
                {
                    LlmError::InvalidRequest {
                        status,
                        message: body.to_string(),
                    }
                } else if body_lower.contains("context_length")
                    || body_lower.contains("token")
                    || body_lower.contains("too long")
                    || body_lower.contains("maximum")
                {
                    LlmError::ContextLengthError(body.to_string())
                } else if body_lower.contains("content_policy")
                    || body_lower.contains("safety")
                    || body_lower.contains("harmful")
                    || body_lower.contains("inappropriate")
                {
                    LlmError::ContentPolicyError(body.to_string())
                } else if body_lower.contains("model") && body_lower.contains("not found") {
                    LlmError::ModelError(body.to_string())
                } else {
                    LlmError::InvalidRequest {
                        status,
                        message: body.to_string(),
                    }
                }
            }
            404 => {
                if body.to_lowercase().contains("model") {
                    LlmError::ModelError(body.to_string())
                } else {
                    LlmError::InvalidRequest {
                        status,
                        message: body.to_string(),
                    }
                }
            }
            // Several OpenAI-compatible gateways use nginx's non-standard
            // 499 for an upstream request that was cancelled before response
            // streaming began. At this boundary no response body stream has
            // been exposed, so it is eligible for the same bounded retry
            // policy as a 5xx gateway failure.
            499..=599 => LlmError::ServerError {
                status,
                message: body.to_string(),
            },
            _ => LlmError::Other(format!("HTTP {status}: {body}")),
        }
    }

    #[must_use]
    pub fn authentication_error(message: impl Into<String>) -> Self {
        LlmError::AuthenticationError(AuthenticationErrorDetail::new(message))
    }

    /// Constructs an `LlmError` from HTTP status code, body, and optional Retry-After header.
    pub fn from_http_response_with_retry_after(
        status: u16,
        body: &str,
        retry_after: Option<Duration>,
    ) -> Self {
        let mut error = Self::from_http_response(status, body);
        if let LlmError::RateLimited {
            retry_after: ref mut ra,
            ..
        } = error
        {
            *ra = retry_after;
        }
        error
    }

    /// Constructs an `LlmError` from a reqwest error.
    pub fn from_reqwest(err: &reqwest::Error) -> Self {
        if err.is_timeout() {
            LlmError::Timeout(Duration::from_secs(0))
        } else if err.is_connect() {
            LlmError::NetworkError(format!("Connection failed: {err}"))
        } else if err.is_request() {
            LlmError::NetworkError(format!("Request failed: {err}"))
        } else {
            LlmError::Other(err.to_string())
        }
    }
}

/// Format provider HTTP error bodies before they are surfaced in the TUI.
///
/// Providers sometimes return whole HTML error pages for gateway/WAF blocks.
/// Passing those pages through raw floods the transcript and can also make a
/// provider-side 403 look like a broken API key. Keep the useful details and
/// cap everything else.
#[must_use]
pub(crate) fn sanitize_http_error_body(
    provider_label: Option<&str>,
    status: u16,
    body: &str,
) -> String {
    if let Some(message) = extract_json_error_message(body) {
        let message = truncate_for_error(&collapse_whitespace(&message), 2_000);
        if let Some(code) = explicit_quota_code(body) {
            return format!("{message} (provider error code: {code})");
        }
        return message;
    }

    if is_probably_html(body) {
        let text = html_to_text(body);
        let lower = text.to_ascii_lowercase();
        let provider = provider_label.unwrap_or("Provider");

        // Cloudflare's "Access Denied" interstitial strips the literal word
        // "cloudflare" once tags are removed (it only survives in `<meta>`
        // attributes and the `<style>`/`<script>` blocks we discard). Arcee's
        // 403 page is exactly this shape, so also key off the WAF's stock copy
        // ("security alert", "contact support") and a Cloudflare error/ray ID.
        let error_id = extract_cloudflare_error_id(&text);
        let is_cloudflare = lower.contains("cloudflare");
        let looks_like_access_denied = lower.contains("access denied")
            && (is_cloudflare
                || lower.contains("security alert")
                || lower.contains("contact support")
                || lower.contains("contact us")
                || error_id.is_some());
        if looks_like_access_denied {
            let label = if is_cloudflare {
                "Cloudflare Access Denied"
            } else {
                "Access Denied"
            };
            let mut message = format!(
                "{provider} API returned {label} (HTTP {status}). \
                 The request was blocked before it reached the model; retry with a \
                 smaller request or fewer tools, or contact provider support"
            );
            if let Some(id) = error_id {
                message.push_str(&format!(" with ID {id}"));
            }
            message.push('.');
            return message;
        }

        let text = truncate_for_error(&collapse_whitespace(&text), 900);
        return format!("{provider} API returned an HTML error page (HTTP {status}): {text}");
    }

    truncate_for_error(&collapse_whitespace(body), 2_000)
}

fn looks_like_authentication_failure(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("api key")
        || lower.contains("invalid key")
        || lower.contains("invalid token")
        || lower.contains("bearer token")
        || lower.contains("missing token")
}

/// Quota exhaustion is a durable account state, not a generic rate-limit
/// synonym. Accept only explicit provider evidence at the HTTP/parser boundary;
/// callers holding a stringified error must never promote it to this type.
fn has_explicit_quota_evidence(body: &str) -> bool {
    explicit_quota_code(body).is_some()
        || has_explicit_quota_code_marker(body)
        || has_explicit_quota_phrase(body)
}

fn explicit_quota_code(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    [
        "/error/code",
        "/error/type",
        "/error/error_code",
        "/code",
        "/type",
        "/error_code",
    ]
    .into_iter()
    .filter_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
    .find(|code| is_explicit_quota_code(code))
    .map(ToOwned::to_owned)
}

fn is_explicit_quota_code(code: &str) -> bool {
    let normalized: String = code
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    matches!(
        normalized.as_str(),
        "insufficientquota"
            | "quotaexceeded"
            | "quotaexhausted"
            | "billinghardlimitreached"
            | "billinglimitreached"
            | "creditbalanceexhausted"
    )
}

fn has_explicit_quota_code_marker(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let Some((_, suffix)) = lower.split_once("provider error code:") else {
        return false;
    };
    let code = suffix
        .trim_start()
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')))
        .next()
        .unwrap_or_default();
    is_explicit_quota_code(code)
}

fn has_explicit_quota_phrase(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let current_quota_exhausted = lower.contains("exceeded your current quota")
        || lower.contains("current quota has been exceeded");
    let plan_and_billing_guidance = lower.contains("plan") && lower.contains("billing");
    let durable_scope_exhausted = [
        "billing quota exceeded",
        "billing quota exhausted",
        "billing quota is exhausted",
        "billing quota has been exceeded",
        "billing quota has been exhausted",
        "account quota exceeded",
        "account quota exhausted",
        "account quota is exhausted",
        "account quota has been exceeded",
        "account quota has been exhausted",
        "plan quota exceeded",
        "plan quota exhausted",
        "plan quota is exhausted",
        "plan quota has been exceeded",
        "plan quota has been exhausted",
    ]
    .into_iter()
    .any(|phrase| lower.contains(phrase));

    lower.contains("billing hard limit has been reached")
        || lower.contains("credit balance exhausted")
        || lower.contains("credit balance is exhausted")
        || durable_scope_exhausted
        || (current_quota_exhausted && plan_and_billing_guidance)
}

fn extract_json_error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    // Flat gateway bodies (`{"error":"Bad Request","message":"Invalid model
    // name: 'x'"}` — Concentrate, among others) keep the class in `error` and
    // the detail in `message`. Surfacing only the class hid the one line the
    // person needed, so carry both when both are present and differ.
    if let (Some(class), Some(detail)) = (
        value.pointer("/error").and_then(Value::as_str),
        value.pointer("/message").and_then(Value::as_str),
    ) && !class.trim().is_empty()
        && !detail.trim().is_empty()
        && !class.trim().eq_ignore_ascii_case(detail.trim())
    {
        return Some(format!("{}: {}", class.trim(), detail.trim()));
    }
    for pointer in [
        "/error/message",
        "/error",
        "/message",
        "/detail",
        "/error_description",
    ] {
        let Some(value) = value.pointer(pointer) else {
            continue;
        };
        if let Some(message) = value.as_str() {
            if !message.trim().is_empty() {
                return Some(message.to_string());
            }
        } else if value.is_object() || value.is_array() {
            return Some(value.to_string());
        }
    }
    None
}

fn is_probably_html(body: &str) -> bool {
    let prefix = body
        .chars()
        .take(512)
        .collect::<String>()
        .to_ascii_lowercase();
    prefix.contains("<!doctype html") || prefix.contains("<html") || prefix.contains("<head")
}

fn html_to_text(html: &str) -> String {
    let without_scripts = strip_html_block(html, "script");
    let without_styles = strip_html_block(&without_scripts, "style");
    let mut text = String::with_capacity(without_styles.len().min(4096));
    let mut in_tag = false;
    for ch in without_styles.chars() {
        match ch {
            '<' => {
                in_tag = true;
                text.push(' ');
            }
            '>' => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    decode_basic_html_entities(&collapse_whitespace(&text))
}

fn strip_html_block(input: &str, tag: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let lower = input.to_ascii_lowercase();
    let start_marker = format!("<{tag}");
    let end_marker = format!("</{tag}>");

    while let Some(relative_start) = lower[cursor..].find(&start_marker) {
        let start = cursor + relative_start;
        out.push_str(&input[cursor..start]);
        let after_start = start + start_marker.len();
        let Some(relative_end) = lower[after_start..].find(&end_marker) else {
            cursor = input.len();
            break;
        };
        cursor = after_start + relative_end + end_marker.len();
        out.push(' ');
    }
    out.push_str(&input[cursor..]);
    out
}

fn decode_basic_html_entities(input: &str) -> String {
    input
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_for_error(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars + 32));
    for (count, ch) in input.chars().enumerate() {
        if count >= max_chars {
            out.push_str("...");
            return out;
        }
        out.push(ch);
    }
    out
}

fn extract_cloudflare_error_id(text: &str) -> Option<String> {
    let mut last = None;
    for token in text.split(|ch: char| !ch.is_ascii_hexdigit()) {
        if (16..=64).contains(&token.len()) && token.bytes().any(|b| b.is_ascii_alphabetic()) {
            last = Some(token.to_string());
        }
    }
    last
}

impl From<reqwest::Error> for LlmError {
    fn from(err: reqwest::Error) -> Self {
        LlmError::from_reqwest(&err)
    }
}

impl From<serde_json::Error> for LlmError {
    fn from(err: serde_json::Error) -> Self {
        LlmError::ParseError(err.to_string())
    }
}

// === RetryConfig - Exponential Backoff Configuration ===

/// Configuration for retry behavior with exponential backoff.
///
/// This struct controls how retries are performed:
/// - Number of retry attempts
/// - Delay calculation (exponential backoff with optional jitter)
/// - Which HTTP status codes are retryable
/// - Timeout handling
///
/// # Default Values
///
/// - `enabled`: true
/// - `max_retries`: 3
/// - `initial_delay`: 1.0 seconds
/// - `max_delay`: 60.0 seconds
/// - `exponential_base`: 2.0
/// - `jitter`: true (adds randomness to prevent thundering herd)
/// - `jitter_factor`: 0.1 (10% variation)
#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub rate_limit: RateLimitRetryPolicy,
    /// Whether retry logic is enabled
    pub enabled: bool,

    /// Maximum number of retry attempts (0 = no retries, 3 = up to 4 total attempts)
    pub max_retries: u32,

    /// Initial delay before first retry (seconds)
    pub initial_delay: f64,

    /// Maximum delay between retries (seconds)
    pub max_delay: f64,

    /// Base for exponential backoff (delay = initial * base^attempt)
    pub exponential_base: f64,

    /// Whether to add random jitter to delays
    pub jitter: bool,

    /// Jitter factor (0.1 = +/- 10% variation)
    pub jitter_factor: f64,

    /// Whether to respect server's Retry-After header
    pub respect_retry_after: bool,

    /// Timeout for individual requests (seconds, 0 = no timeout)
    #[allow(dead_code)] // Configuration field for retry consumers
    pub request_timeout: f64,

    /// Total timeout for all retry attempts (seconds, 0 = no total timeout)
    pub total_timeout: f64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            rate_limit: RateLimitRetryPolicy::default(),
            enabled: true,
            max_retries: 3,
            initial_delay: 1.0,
            max_delay: 60.0,
            exponential_base: 2.0,
            jitter: true,
            jitter_factor: 0.1,
            respect_retry_after: true,
            request_timeout: 120.0,
            total_timeout: 0.0, // No total timeout by default
        }
    }
}

#[allow(dead_code)] // Public builder API, used in tests
impl RetryConfig {
    /// Creates a new `RetryConfig` with default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a config with retry disabled
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Default::default()
        }
    }

    /// Builder method to set max retries
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Builder method to set initial delay
    pub fn with_initial_delay(mut self, delay: f64) -> Self {
        self.initial_delay = delay;
        self
    }

    /// Builder method to set max delay
    pub fn with_max_delay(mut self, delay: f64) -> Self {
        self.max_delay = delay;
        self
    }

    /// Builder method to enable/disable jitter
    pub fn with_jitter(mut self, enabled: bool) -> Self {
        self.jitter = enabled;
        self
    }

    /// Calculates the delay for a given retry attempt.
    ///
    /// Uses exponential backoff: delay = `initial_delay` * `exponential_base^attempt`
    /// The result is capped at `max_delay` and optionally has jitter applied.
    ///
    /// # Arguments
    ///
    /// * `attempt` - Zero-based attempt number (0 = first retry)
    ///
    /// # Returns
    ///
    /// Duration to wait before the next retry attempt
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let exponent = i32::try_from(attempt).unwrap_or(i32::MAX);
        let base_delay = self.initial_delay * self.exponential_base.powi(exponent);
        let capped_delay = base_delay.min(self.max_delay);

        let final_delay = if self.jitter {
            // Add random jitter to prevent thundering herd problem
            let jitter_range = capped_delay * self.jitter_factor;
            // Use UUID v4 entropy for jitter randomness.
            let bytes = *Uuid::new_v4().as_bytes();
            let sample = u16::from_le_bytes([bytes[0], bytes[1]]);
            let random_factor = f64::from(sample) / f64::from(u16::MAX); // 0.0 to 1.0
            let jitter = jitter_range * (2.0 * random_factor - 1.0); // -range to +range

            (capped_delay + jitter).max(0.0)
        } else {
            capped_delay
        };

        Duration::from_secs_f64(final_delay)
    }
}

/// Converts from the existing `RetryPolicy` in config
impl From<RetryPolicy> for RetryConfig {
    fn from(policy: RetryPolicy) -> Self {
        Self {
            rate_limit: policy.rate_limit,
            enabled: policy.enabled,
            max_retries: policy.max_retries,
            initial_delay: policy.initial_delay,
            max_delay: policy.max_delay,
            exponential_base: policy.exponential_base,
            ..Default::default()
        }
    }
}

// === Retry Error and Result Types ===

/// Error returned when all retry attempts have been exhausted.
#[derive(Debug)]
pub struct RetryError {
    /// The last error encountered
    pub last_error: LlmError,

    /// Total number of attempts made
    pub attempts: u32,

    /// Total time spent across all attempts
    pub total_time: Duration,
}

impl std::fmt::Display for RetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Retry exhausted after {} attempts ({:?}): {}",
            self.attempts, self.total_time, self.last_error
        )
    }
}

impl std::error::Error for RetryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.last_error)
    }
}

/// Result type for retry operations
pub type RetryResult<T> = Result<T, RetryError>;

/// Callback type for retry notifications
///
/// Called before each retry with:
/// - The error that triggered the retry
/// - The attempt number (0-based)
/// - The delay before the next attempt
pub type RetryCallback = Box<dyn Fn(&LlmError, u32, Duration) + Send + Sync>;

// === with_retry - Generic Retry Wrapper ===

/// Executes an async operation with configurable retry logic.
///
/// This function wraps any async operation that returns `Result<T, LlmError>`
/// and automatically retries on transient failures using exponential backoff.
///
/// # Arguments
///
/// * `config` - Retry configuration (delays, max attempts, etc.)
/// * `operation` - Async closure to execute (will be called multiple times on retry)
/// * `callback` - Optional callback for retry notifications (logging, metrics, etc.)
///
/// # Returns
///
/// * `Ok(T)` - The successful result from the operation
/// * `Err(RetryError)` - All retries exhausted or non-retryable error encountered
///
/// # Example
///
/// ```ignore
/// let result = with_retry(
///     &config,
///     || async { client.send_request(&req).await },
///     Some(Box::new(|err, attempt, delay| {
///         eprintln!("Retry {} after {:?}: {}", attempt, delay, err);
///     })),
/// ).await;
/// ```
// Keep the structured error inline: this is a public compatibility surface and
// boxing it in a patch release would force every caller to change ownership
// handling for `last_error`.
#[allow(clippy::result_large_err)]
pub async fn with_retry<F, Fut, T>(
    config: &RetryConfig,
    mut operation: F,
    callback: Option<RetryCallback>,
) -> RetryResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, LlmError>>,
{
    // If retries are disabled, just run once
    if !config.enabled {
        let budget = rate_limit::operation();
        let _observation = rate_limit::CancellationObservation::new(budget.clone());
        let attempts = {
            let mut budget = budget
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            budget.attempts = budget.attempts.saturating_add(1);
            budget.attempts
        };
        let started = Instant::now();
        let result = operation().await;
        let remaining = budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .started
            .map_or(
                Duration::from_secs(config.rate_limit.recovery_budget_secs),
                |started| {
                    Duration::from_secs(config.rate_limit.recovery_budget_secs)
                        .saturating_sub(started.elapsed())
                },
            );
        let result = result.map_err(|error| error.for_recovery_budget(remaining));
        match &result {
            Ok(_)
                if budget
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observed_wait =>
            {
                rate_limit::observe(attempts, config.rate_limit.max_attempts, None, "recovered")
                    .await;
            }
            Err(error)
                if matches!(
                    error,
                    LlmError::RateLimited { .. } | LlmError::QuotaWindow { .. }
                ) =>
            {
                rate_limit::record_terminal_quota(error);
                rate_limit::observe(
                    attempts,
                    config.rate_limit.max_attempts,
                    error.suggested_retry_delay(),
                    "interrupted",
                )
                .await;
            }
            Err(_)
                if budget
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observed_wait =>
            {
                rate_limit::observe(attempts, config.rate_limit.max_attempts, None, "stopped")
                    .await;
            }
            _ => {}
        }
        return result.map_err(|last_error| RetryError {
            last_error,
            attempts,
            total_time: started.elapsed(),
        });
    }

    let start_time = Instant::now();
    let operation_budget = rate_limit::operation();
    let _observation = rate_limit::CancellationObservation::new(operation_budget.clone());
    let mut transport_retries = 0u32;
    let mut recovery_started = operation_budget
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .started;
    let mut last_error = None;
    loop {
        let (attempts, exhausted) = {
            let mut budget = operation_budget
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if budget.started.is_some_and(|started| {
                budget.attempts >= config.rate_limit.max_attempts
                    || started.elapsed()
                        >= Duration::from_secs(config.rate_limit.recovery_budget_secs)
            }) {
                (budget.attempts, true)
            } else {
                budget.attempts = budget.attempts.saturating_add(1);
                (budget.attempts, false)
            }
        };
        if exhausted {
            let error = last_error.take().unwrap_or_else(|| LlmError::QuotaWindow {
                message: "Logical operation recovery budget exhausted".into(),
                retry_after: None,
            });
            rate_limit::record_terminal_quota(&error);
            rate_limit::observe(
                attempts,
                config.rate_limit.max_attempts,
                None,
                "interrupted",
            )
            .await;
            return Err(RetryError {
                last_error: error,
                attempts,
                total_time: start_time.elapsed(),
            });
        }
        rate_limit::new_attempt();
        match operation().await {
            Ok(result) => {
                if attempts > 1
                    || recovery_started.is_some()
                    || operation_budget
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .observed_wait
                {
                    rate_limit::observe(
                        attempts,
                        config.rate_limit.max_attempts,
                        None,
                        "recovered",
                    )
                    .await;
                }
                return Ok(result);
            }
            Err(err) => {
                let remaining = operation_budget
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .started
                    .map_or(
                        Duration::from_secs(config.rate_limit.recovery_budget_secs),
                        |started| {
                            Duration::from_secs(config.rate_limit.recovery_budget_secs)
                                .saturating_sub(started.elapsed())
                        },
                    );
                let err = err.for_recovery_budget(remaining);
                let rate_limited = matches!(
                    err,
                    LlmError::RateLimited { .. } | LlmError::QuotaWindow { .. }
                );
                let mut stop = !err.is_retryable();
                let delay = if rate_limited {
                    let (started, retry) = {
                        let mut budget = operation_budget
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let started = *budget.started.get_or_insert_with(tokio::time::Instant::now);
                        let retry = budget.rate_retries;
                        budget.rate_retries = budget.rate_retries.saturating_add(1);
                        (started, retry)
                    };
                    recovery_started = Some(started);
                    let local = rate_limit::retry_delay(&config.rate_limit, retry);
                    let minimum = err.suggested_retry_delay().unwrap_or_default();
                    let delay = if minimum.is_zero() {
                        local
                    } else {
                        local.max(minimum).saturating_add(local.div_f64(2.0))
                    };
                    let remaining = Duration::from_secs(config.rate_limit.recovery_budget_secs)
                        .saturating_sub(started.elapsed());
                    stop |= attempts >= config.rate_limit.max_attempts || delay >= remaining;
                    delay
                } else {
                    stop |= transport_retries >= config.max_retries;
                    let delay = config.delay_for_attempt(transport_retries);
                    transport_retries = transport_retries.saturating_add(1);
                    delay.max(if config.respect_retry_after {
                        err.suggested_retry_delay().unwrap_or_default()
                    } else {
                        Duration::ZERO
                    })
                };
                stop |= recovery_started.is_some_and(|started| {
                    delay
                        >= Duration::from_secs(config.rate_limit.recovery_budget_secs)
                            .saturating_sub(started.elapsed())
                });
                stop |= recovery_started.is_some() && attempts >= config.rate_limit.max_attempts;
                stop |= config.total_timeout > 0.0
                    && start_time.elapsed().saturating_add(delay).as_secs_f64()
                        >= config.total_timeout;
                if stop {
                    if rate_limited {
                        rate_limit::record_terminal_quota(&err);
                        rate_limit::observe(
                            attempts,
                            config.rate_limit.max_attempts,
                            err.suggested_retry_delay(),
                            "interrupted",
                        )
                        .await;
                    } else if operation_budget
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .observed_wait
                    {
                        rate_limit::observe(
                            attempts,
                            config.rate_limit.max_attempts,
                            None,
                            "stopped",
                        )
                        .await;
                    }
                    return Err(RetryError {
                        last_error: err,
                        attempts,
                        total_time: start_time.elapsed(),
                    });
                }
                if rate_limited {
                    rate_limit::observe(
                        attempts,
                        config.rate_limit.max_attempts,
                        Some(delay),
                        "waiting",
                    )
                    .await;
                }
                if let Some(ref cb) = callback {
                    cb(&err, attempts - 1, delay);
                }

                last_error = Some(err);
                if rate_limited {
                    rate_limit::wait(delay).await;
                } else {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

// === Utility Functions ===

pub fn retry_delay_from_error_body(body: &str) -> Option<Duration> {
    static HINTS: std::sync::OnceLock<[regex::Regex; 2]> = std::sync::OnceLock::new();
    let [structured, prose] = HINTS.get_or_init(|| {
        [
            regex::Regex::new(r#"retryDelay\\?"\s*:\s*\\?"\s*(\d+(?:\.\d+)?)\s*s"#).unwrap(),
            regex::Regex::new(r"(?i)retry in\s+(\d+(?:\.\d+)?)\s*s").unwrap(),
        ]
    });
    [structured, prose]
        .into_iter()
        .flat_map(|pattern| pattern.captures_iter(body))
        .filter_map(|captures| captures.get(1))
        .filter_map(|value| value.as_str().parse::<f64>().ok())
        .filter_map(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .max()
}

/// Parse numeric seconds or an HTTP-date. Long server minima are preserved;
/// the independent recovery budget parks the operation instead of retrying early.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    rate_limit::server_delay(value)
}

/// Extracts Retry-After duration from response headers
pub fn extract_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after)
}

#[cfg(test)]
#[path = "tests.rs"]
mod quota_tests;

// === Tests ===

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_f64_eq(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < f64::EPSILON,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn test_retry_config_defaults() {
        let config = RetryConfig::default();
        assert!(config.enabled);
        assert_eq!(config.max_retries, 3);
        assert_f64_eq(config.initial_delay, 1.0);
        assert_f64_eq(config.max_delay, 60.0);
        assert_f64_eq(config.exponential_base, 2.0);
        assert!(config.jitter);
    }

    #[test]
    fn test_retry_config_disabled() {
        let config = RetryConfig::disabled();
        assert!(!config.enabled);
    }

    #[test]
    fn test_retry_config_builder() {
        let config = RetryConfig::new()
            .with_max_retries(5)
            .with_initial_delay(2.0)
            .with_max_delay(120.0)
            .with_jitter(false);

        assert_eq!(config.max_retries, 5);
        assert_f64_eq(config.initial_delay, 2.0);
        assert_f64_eq(config.max_delay, 120.0);
        assert!(!config.jitter);
    }

    #[test]
    fn test_delay_for_attempt_exponential() {
        let config = RetryConfig::new().with_jitter(false);

        // delay = initial * base^attempt
        // 1.0 * 2^0 = 1.0
        let d0 = config.delay_for_attempt(0);
        assert_eq!(d0, Duration::from_secs_f64(1.0));

        // 1.0 * 2^1 = 2.0
        let d1 = config.delay_for_attempt(1);
        assert_eq!(d1, Duration::from_secs_f64(2.0));

        // 1.0 * 2^2 = 4.0
        let d2 = config.delay_for_attempt(2);
        assert_eq!(d2, Duration::from_secs_f64(4.0));

        // 1.0 * 2^3 = 8.0
        let d3 = config.delay_for_attempt(3);
        assert_eq!(d3, Duration::from_secs_f64(8.0));
    }

    #[test]
    fn test_delay_for_attempt_capped() {
        let config = RetryConfig::new().with_jitter(false).with_max_delay(5.0);

        // 1.0 * 2^3 = 8.0, but capped at 5.0
        let d3 = config.delay_for_attempt(3);
        assert_eq!(d3, Duration::from_secs_f64(5.0));
    }

    #[test]
    fn test_delay_for_attempt_with_jitter() {
        let config = RetryConfig::new().with_jitter(true);

        // With jitter, delays should vary slightly
        let d1 = config.delay_for_attempt(1);
        let d2 = config.delay_for_attempt(1);

        // Both should be close to 2.0 seconds (within 10% jitter)
        let base = 2.0;
        let range = base * 0.1;
        assert!(d1.as_secs_f64() >= base - range);
        assert!(d1.as_secs_f64() <= base + range);
        assert!(d2.as_secs_f64() >= base - range);
        assert!(d2.as_secs_f64() <= base + range);
    }

    /// A flat `{"error","message"}` body keeps its detail: the class alone
    /// ("Bad Request") told the person nothing about the rejected model.
    #[test]
    fn flat_error_and_message_body_surfaces_both_halves() {
        let body = r#"{"error":"Bad Request","message":"Invalid model name: 'invalid-model-xyz'"}"#;
        assert_eq!(
            sanitize_http_error_body(Some("Concentrate"), 400, body),
            "Bad Request: Invalid model name: 'invalid-model-xyz'"
        );
        // Identical halves are not doubled, and the nested OpenAI shape is
        // untouched.
        assert_eq!(
            sanitize_http_error_body(
                Some("Concentrate"),
                401,
                r#"{"error":"Unauthorized","message":"Unauthorized"}"#
            ),
            "Unauthorized"
        );
        assert_eq!(
            sanitize_http_error_body(
                Some("fixture"),
                400,
                r#"{"error":{"message":"nested detail"}}"#
            ),
            "nested detail"
        );
    }

    #[test]
    fn cloudflare_html_error_is_summarized_without_raw_markup() {
        let body = r#"<!DOCTYPE html><html><head><title>Access Denied</title><style>
            .hidden { display: none; }
            </style></head><body>
            <h1>Access Denied</h1>
            <p>The action you just performed triggered a security alert.</p>
            <script>window.noisy = true;</script>
            <span>2600:1700:467:d410:f137:b94f:1dd0:d1e4</span>
            <span>a059a2873f3fdf82</span>
            <div>Cloudflare Error Pages</div>
            </body></html>"#;

        let message = sanitize_http_error_body(Some("Arcee AI"), 403, body);

        assert!(message.contains("Arcee AI API returned Cloudflare Access Denied"));
        assert!(message.contains("ID a059a2873f3fdf82"));
        assert!(!message.contains("<!DOCTYPE"));
        assert!(!message.contains("tailwindcss"));
        assert!(message.len() < 300);
    }

    #[test]
    fn cloudflare_access_denied_403_is_authorization_not_authentication() {
        let message = sanitize_http_error_body(
            Some("Arcee AI"),
            403,
            r#"<!doctype html><html><body><h1>Access Denied</h1><p>Cloudflare Error Pages</p></body></html>"#,
        );
        let err = LlmError::from_http_response(403, &message);

        assert!(matches!(err, LlmError::AuthorizationError(_)));
    }

    #[test]
    fn arcee_access_denied_without_literal_cloudflare_is_still_summarized() {
        // Mirrors api.arcee.ai's real 403 page: "Cloudflare" appears only in a
        // `<meta>` attribute and the `<style>` block, both stripped, so the
        // visible text never contains it. The summary must still fire from the
        // WAF's stock "security alert" / "Contact Support" copy + error ID.
        let body = r#"<!DOCTYPE html><html lang="en"><head>
            <meta name="description" content="Cloudflare Error Pages">
            <title>Access Denied</title>
            <style>:root{--accent:cloudflare}</style></head><body>
            <h1>Access Denied</h1>
            <p>The action you just performed triggered a security alert.</p>
            <p>Please contact us if this was a mistake.</p>
            <a>Contact Support</a>
            <span>2600:1700:467:d410:f137:b94f:1dd0:d1e4</span>
            <span>a059c0d4caf1f9cc</span>
            </body></html>"#;

        let message = sanitize_http_error_body(Some("Arcee AI"), 403, body);

        assert!(
            message.contains("Arcee AI API returned Access Denied"),
            "got: {message}"
        );
        assert!(message.contains("ID a059c0d4caf1f9cc"), "got: {message}");
        assert!(
            !message.to_ascii_lowercase().contains("cloudflare"),
            "stripped Arcee page has no literal Cloudflare: {message}"
        );
        assert!(!message.contains('<'), "no raw markup: {message}");
        assert!(message.len() < 300, "stays concise: {message}");

        // A WAF block is authorization, not a bad API key.
        let err = LlmError::from_http_response(403, &message);
        assert!(matches!(err, LlmError::AuthorizationError(_)));
    }

    #[test]
    fn test_llm_error_suggested_retry_delay() {
        let err = LlmError::RateLimited {
            message: "slow down".to_string(),
            retry_after: Some(Duration::from_secs(60)),
        };
        assert_eq!(err.suggested_retry_delay(), Some(Duration::from_secs(60)));

        let err = LlmError::ServerError {
            status: 500,
            message: "error".to_string(),
        };
        assert_eq!(err.suggested_retry_delay(), None);
    }

    #[test]
    fn test_parse_retry_after() {
        // Integer seconds
        assert_eq!(parse_retry_after("120"), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after("0"), Some(Duration::from_secs(0)));

        // Float seconds keep sub-second precision
        assert_eq!(parse_retry_after("1.5"), Some(Duration::from_secs_f64(1.5)));

        // Invalid
        assert_eq!(parse_retry_after("invalid"), None);
        assert_eq!(parse_retry_after(""), None);
    }

    /// A `Retry-After` value is server-controlled. Malformed floats used to
    /// reach `Duration::from_secs_f64`, which panics on a negative — a
    /// remote-triggerable crash in the request path (2026-08-04 review).
    #[test]
    fn parse_retry_after_never_panics_and_is_bounded_on_hostile_input() {
        // None of these may panic.
        assert_eq!(parse_retry_after("-5"), None, "negative is not a delay");
        assert_eq!(parse_retry_after("nan"), None);
        assert_eq!(parse_retry_after("inf"), None);
        assert_eq!(parse_retry_after("-inf"), None);
        // Invalid/unrepresentable floats are rejected. Valid integer minima
        // are preserved; the recovery budget stops automatic retry rather
        // than shortening the provider's reset window.
        assert_eq!(parse_retry_after("1e300"), None);
        assert_eq!(parse_retry_after("86400"), Some(Duration::from_secs(86400)));
        assert_eq!(
            parse_retry_after("999999999999"),
            Some(Duration::from_secs(999999999999)),
            "valid long minima are preserved"
        );
        assert_eq!(
            parse_retry_after(&u64::MAX.to_string()),
            Some(Duration::from_secs(u64::MAX))
        );
        // A normal value still passes through untouched.
        assert_eq!(parse_retry_after("30"), Some(Duration::from_secs(30)));
    }

    #[test]
    fn test_retry_policy_conversion() {
        let policy = RetryPolicy {
            rate_limit: RateLimitRetryPolicy::default(),
            enabled: true,
            max_retries: 5,
            initial_delay: 2.0,
            max_delay: 30.0,
            exponential_base: 3.0,
        };

        let config: RetryConfig = policy.clone().into();
        assert_eq!(config.enabled, policy.enabled);
        assert_eq!(config.max_retries, policy.max_retries);
        assert_f64_eq(config.initial_delay, policy.initial_delay);
        assert_f64_eq(config.max_delay, policy.max_delay);
        assert_f64_eq(config.exponential_base, policy.exponential_base);
    }

    #[tokio::test]
    async fn test_with_retry_success_first_attempt() {
        let config = RetryConfig::default();
        let mut call_count = 0;

        let result = with_retry(
            &config,
            || {
                call_count += 1;
                async { Ok::<_, LlmError>(42) }
            },
            None,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count, 1);
    }

    #[tokio::test]
    async fn test_with_retry_disabled() {
        let config = RetryConfig::disabled();
        let mut call_count = 0;

        let result: RetryResult<i32> = with_retry(
            &config,
            || {
                call_count += 1;
                async {
                    Err(LlmError::ServerError {
                        status: 500,
                        message: "error".to_string(),
                    })
                }
            },
            None,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(call_count, 1); // No retries when disabled
    }

    #[tokio::test]
    async fn test_with_retry_eventual_success() {
        let config = RetryConfig::new()
            .with_max_retries(3)
            .with_initial_delay(0.01); // Fast for testing

        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let cc = call_count.clone();

        let result = with_retry(
            &config,
            || {
                let count = cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if count < 2 {
                        Err(LlmError::ServerError {
                            status: 500,
                            message: "temporary error".to_string(),
                        })
                    } else {
                        Ok::<_, LlmError>(42)
                    }
                }
            },
            None,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count.load(std::sync::atomic::Ordering::SeqCst), 3); // 2 failures + 1 success
    }

    #[tokio::test]
    async fn test_with_retry_exhausted() {
        let config = RetryConfig::new()
            .with_max_retries(2)
            .with_initial_delay(0.01);

        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let cc = call_count.clone();

        let result: RetryResult<i32> = with_retry(
            &config,
            || {
                cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    Err(LlmError::ServerError {
                        status: 500,
                        message: "persistent error".to_string(),
                    })
                }
            },
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.attempts, 3); // 1 initial + 2 retries
        assert_eq!(call_count.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_with_retry_callback() {
        let config = RetryConfig::new()
            .with_max_retries(2)
            .with_initial_delay(0.01);

        let callback_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let cc = callback_count.clone();

        let _: RetryResult<i32> = with_retry(
            &config,
            || async {
                Err(LlmError::ServerError {
                    status: 500,
                    message: "error".to_string(),
                })
            },
            Some(Box::new(move |_err, _attempt, _delay| {
                cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })),
        )
        .await;

        // Callback called once per retry (not for the final failure)
        assert_eq!(callback_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn test_retry_error_display() {
        let err = RetryError {
            last_error: LlmError::ServerError {
                status: 500,
                message: "internal error".to_string(),
            },
            attempts: 4,
            total_time: Duration::from_secs(10),
        };

        let display = format!("{err}");
        assert!(display.contains("4 attempts"));
        assert!(display.contains("10"));
        assert!(display.contains("Server error"));
    }
}
