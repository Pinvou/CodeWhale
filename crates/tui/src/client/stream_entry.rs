//! Shared stream entry seam for Chat Completions / Anthropic Messages / Responses.
//!
//! Scoped consolidation for v0.9.1: wire-protocol adapters stay at the edge
//! (`chat.rs`, `anthropic.rs`, `responses.rs`); this module owns the common
//! open path, HTTP/1.1 fallback policy, and idle-timeout envelope so providers
//! do not re-implement transport differently.
//!
//! Full piagent-style provider collapse is deferred — see
//! `docs/notes/post-0.9.1-thin-tui-and-stream.md`.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use reqwest::Client;

use crate::llm_client::{
    LlmError,
    rate_limit::{STREAM_OPEN_OUTCOME, StreamOpenOutcome},
};

/// Default bounded wait for SSE response headers. Intentionally shorter than
/// the per-chunk idle timeout: it covers connection setup and upstream header
/// return only, never model thinking time after streaming has started.
pub(crate) const DEFAULT_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(45);

/// Env override (`CODEWHALE_STREAM_OPEN_TIMEOUT_SECS`, legacy
/// `DEEPSEEK_STREAM_OPEN_TIMEOUT_SECS`) for the response-header wait,
/// shared by every streaming adapter.
pub(crate) fn stream_open_timeout() -> Duration {
    stream_open_timeout_from_env(
        std::env::var("CODEWHALE_STREAM_OPEN_TIMEOUT_SECS")
            .or_else(|_| std::env::var("DEEPSEEK_STREAM_OPEN_TIMEOUT_SECS"))
            .ok()
            .as_deref(),
    )
}

pub(crate) fn stream_open_timeout_from_env(value: Option<&str>) -> Duration {
    let secs = value
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_STREAM_OPEN_TIMEOUT.as_secs())
        .clamp(5, 300);
    Duration::from_secs(secs)
}

/// Open-timeout budget for local model endpoints. A model running on this
/// machine (or the LAN) can legitimately spend minutes between TCP accept and
/// response headers when it prefills a very long prompt before emitting the
/// first byte — the 45s cloud budget exists to fail fast on dead cloud hosts,
/// not to cut a local engine mid-prefill.
///
/// pinvou3 field data (2026-10-29, TensorFold dual-GPU card): a ~25K-token
/// agent system prompt sits silent for ~30s on cold prefill (~854 tok/s
/// first-pass), ~3.3s warm; the dspark family is the same order. 180s covers
/// a full cold context on that class of hardware with headroom.
pub(crate) const LOCAL_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(180);

/// Resolve the SSE open timeout for a concrete endpoint: loopback/private
/// hosts get [`LOCAL_STREAM_OPEN_TIMEOUT`], everything else keeps the cloud
/// default. An explicit env override (`CODEWHALE_STREAM_OPEN_TIMEOUT_SECS`,
/// legacy alias) still wins for **both** classes — it is the escape hatch for
/// either side and must stay observable.
pub(crate) fn stream_open_timeout_for(base_url: &str) -> Duration {
    let env_set = std::env::var("CODEWHALE_STREAM_OPEN_TIMEOUT_SECS")
        .or_else(|_| std::env::var("DEEPSEEK_STREAM_OPEN_TIMEOUT_SECS"))
        .is_ok();
    if !env_set && endpoint_is_local(base_url) {
        LOCAL_STREAM_OPEN_TIMEOUT
    } else {
        stream_open_timeout()
    }
}

/// True when the base URL terminates on this machine or its local network:
/// loopback (v4+v6), `.localhost` names, RFC1918 private, link-local (v4+v6),
/// unique-local v6, IPv4-mapped v6 (re-checked as v4), and CGNAT
/// 100.64.0.0/10 — the range Tailscale-style overlays use, a very common way
/// to reach a home/office GPU box (`validate_base_url_security` already
/// invites llama.cpp-on-private-IP over HTTP, so those endpoints are in
/// scope). Hostnames that are not `localhost` are conservatively treated as
/// remote — no DNS resolution on this hot path, and a cloud host behind a
/// resolvable name would be misclassified far more expensively in the other
/// direction. `0.0.0.0` as a *destination* stays remote: nothing should
/// dial it, and widening for it would only mask caller bugs.
fn endpoint_is_local(base_url: &str) -> bool {
    let Some(parsed) = url::Url::parse(base_url).ok() else {
        return false;
    };
    match parsed.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost")
                || host.to_ascii_lowercase().ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ipv4_is_local(ip),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                // `[::ffff:127.0.0.1]`-style mapped addresses classify by
                // their v4 payload, not by the v6 wrapper.
                || ip.to_ipv4_mapped().is_some_and(ipv4_is_local)
        }
        None => false,
    }
}

fn ipv4_is_local(ip: std::net::Ipv4Addr) -> bool {
    // 100.64.0.0/10（CGNAT，Tailscale 类 overlay）：is_shared() 在本工具链
    // 还是 unstable（feature ip），手写第二字节 64..=127 判定。
    let o = ip.octets();
    let cgnat = o[0] == 100 && (64..=127).contains(&o[1]);
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || cgnat
}

/// How the shared stream open path should pin HTTP version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamHttpPolicy {
    /// Prefer the dual client (H2 primary, H1 twin for fallback).
    DualWithH1Fallback,
    /// Force HTTP/1.1 only (env pin or prior H2 stall).
    Http1Only,
}

/// Inputs shared by every streaming provider adapter at open time.
#[derive(Debug, Clone)]
pub struct StreamOpenRequest {
    pub policy: StreamHttpPolicy,
    pub open_timeout: Duration,
    pub idle_timeout: Duration,
}

impl StreamOpenRequest {
    #[must_use]
    pub fn new(open_timeout: Duration, idle_timeout: Duration) -> Self {
        Self {
            policy: if super::force_http1_from_env() {
                StreamHttpPolicy::Http1Only
            } else {
                StreamHttpPolicy::DualWithH1Fallback
            },
            open_timeout,
            idle_timeout,
        }
    }

    /// After an H2 stall, retry on the HTTP/1.1 twin.
    #[must_use]
    pub fn with_h1_only(mut self) -> Self {
        self.policy = StreamHttpPolicy::Http1Only;
        self
    }
}

/// Select the HTTP client for a stream open attempt.
#[must_use]
pub fn client_for_policy<'a>(
    primary: &'a Client,
    http1_fallback: &'a Client,
    policy: StreamHttpPolicy,
) -> &'a Client {
    match policy {
        StreamHttpPolicy::DualWithH1Fallback => primary,
        StreamHttpPolicy::Http1Only => http1_fallback,
    }
}

/// Whether a transport error should trigger H1 fallback retry.
#[must_use]
pub fn should_retry_with_h1(policy: StreamHttpPolicy, err_text: &str) -> bool {
    if policy != StreamHttpPolicy::DualWithH1Fallback {
        return false;
    }
    let lower = err_text.to_ascii_lowercase();
    lower.contains("http2")
        || lower.contains("h2 ")
        || lower.contains("stream closed")
        || lower.contains("connection reset")
        || lower.contains("protocol error")
        || lower.contains("frame size")
}

/// Whether an error raised before response headers should retry through the
/// HTTP/1.1 twin. Prefer typed transport errors, then retain the narrow text
/// classifier for lower-level H2 errors that reqwest exposes only as prose.
#[must_use]
fn should_retry_error_with_h1(policy: StreamHttpPolicy, err: &anyhow::Error) -> bool {
    if policy != StreamHttpPolicy::DualWithH1Fallback {
        return false;
    }

    if let Some(llm_error) = err.downcast_ref::<LlmError>() {
        return matches!(llm_error, LlmError::NetworkError(_) | LlmError::Timeout(_));
    }

    if let Some(reqwest_error) = err.downcast_ref::<reqwest::Error>() {
        return reqwest_error.is_connect()
            || reqwest_error.is_timeout()
            || reqwest_error.is_request();
    }

    should_retry_with_h1(policy, &format!("{err:#}"))
}

/// Preserve provider-semantic failures returned by the H1 attempt. Only a
/// transport failure should be normalized into the shared retryable network
/// error; otherwise an auth or invalid-request failure could be retried as if
/// switching protocols had failed.
fn h1_fallback_error(err: anyhow::Error) -> anyhow::Error {
    if let Some(llm_error) = err.downcast_ref::<LlmError>()
        && !matches!(llm_error, LlmError::NetworkError(_) | LlmError::Timeout(_))
    {
        return err;
    }

    anyhow::Error::new(LlmError::NetworkError(format!(
        "SSE stream request failed after HTTP/1.1 fallback: {err}. \
         `codewhale doctor` can still pass when non-streaming requests work; \
         on Windows or proxy networks, try `CODEWHALE_FORCE_HTTP1=1` and rerun `codewhale`."
    )))
}

#[derive(Debug)]
pub(super) struct HeaderDeadline;

impl std::fmt::Display for HeaderDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stream response header deadline elapsed")
    }
}

impl std::error::Error for HeaderDeadline {}

fn settled_open_deadline(response: StreamOpenOutcome) -> anyhow::Error {
    anyhow::Error::new(match response {
        StreamOpenOutcome::RecoverableQuota(retry_after) => LlmError::QuotaWindow {
            message: "Stream open could not deliver the model quota result before its deadline"
                .into(),
            retry_after,
        },
        _ => LlmError::ParseError(
            "Stream open did not finish processing the response headers".into(),
        ),
    })
}

/// Open an SSE response through the shared transport policy.
///
/// `attempt` builds and sends one wire-specific request on the client
/// selected for the given policy (via [`client_for_policy`]); everything
/// transport-shared lives here:
///
/// - the response-header wait is bounded by `open_req.open_timeout`;
/// - a classified transport failure or header stall on the dual client
///   retries exactly once on the HTTP/1.1 twin;
/// - a failure on an already H1-pinned request never retries;
/// - once response headers have been received the seam never retries —
///   body/stream errors belong to the adapter's decode loop.
pub(crate) async fn open_sse_response<F, Fut>(
    open_req: &StreamOpenRequest,
    attempt: F,
) -> Result<reqwest::Response>
where
    F: Fn(StreamHttpPolicy) -> Fut,
    Fut: Future<Output = Result<reqwest::Response>>,
{
    let response = Arc::new(Mutex::new(StreamOpenOutcome::Pending));
    let wire_response = || {
        *response
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let outcome_known = || !matches!(wire_response(), StreamOpenOutcome::Pending);
    let run = |policy| {
        *response
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = StreamOpenOutcome::Pending;
        crate::llm_client::rate_limit::active_timeout(
            open_req.open_timeout,
            STREAM_OPEN_OUTCOME.scope(response.clone(), attempt(policy)),
        )
    };
    let fallback_reason = match run(open_req.policy).await {
        Ok(Ok(response)) => return Ok(response),
        Ok(Err(err)) => {
            if outcome_known() || !should_retry_error_with_h1(open_req.policy, &err) {
                return Err(err);
            }
            "transport error before response headers"
        }
        Err(_elapsed) => {
            if outcome_known() {
                return Err(settled_open_deadline(wire_response()));
            }
            if open_req.policy == StreamHttpPolicy::Http1Only {
                return Err(anyhow::Error::new(HeaderDeadline).context(LlmError::NetworkError(format!(
                    "SSE stream request did not receive response headers after {}s. \
                         `codewhale doctor` can still pass when non-streaming requests work; \
                         on Windows or proxy networks, try `CODEWHALE_FORCE_HTTP1=1` and rerun `codewhale`.",
                    open_req.open_timeout.as_secs()
                ))));
            }
            "response-header timeout"
        }
    };

    // No response body exists yet, so switching protocols and replaying the
    // request is safe. The policy guard above keeps this to exactly one retry.
    let h1_req = open_req.clone().with_h1_only();
    crate::logging::warn(format!(
        "SSE stream {fallback_reason}; retrying once with HTTP/1.1"
    ));
    match run(h1_req.policy).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(err)) if outcome_known() => Err(err),
        Ok(Err(err)) => Err(h1_fallback_error(err)),
        Err(_elapsed) if outcome_known() => Err(settled_open_deadline(wire_response())),
        // Typed, not a bare string: a header stall is a transport
        // failure, and `LlmError::NetworkError` is what the shared
        // retry layer recognizes as retryable. As an untyped anyhow
        // error this killed the whole turn outright.
        Err(_elapsed) => Err(
            anyhow::Error::new(HeaderDeadline).context(LlmError::NetworkError(format!(
                "SSE stream request did not receive response headers after {}s \
             (HTTP/2 and HTTP/1.1). `codewhale doctor` can still pass when \
             non-streaming requests work; try `CODEWHALE_FORCE_HTTP1=1` and \
             rerun `codewhale`.",
                open_req.open_timeout.as_secs()
            ))),
        ),
    }
}

/// Format a stable idle-timeout message shared across adapters.
#[must_use]
pub fn idle_timeout_message(
    idle: Duration,
    bytes_received: usize,
    stream_age: Duration,
    since_last_chunk: Duration,
) -> String {
    format!(
        "SSE stream idle timeout after {}s — no data received \
         (bytes_received={}, stream_age_ms={}, ms_since_last_chunk={})",
        idle.as_secs(),
        bytes_received,
        stream_age.as_millis(),
        since_last_chunk.as_millis(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn open_req(policy: StreamHttpPolicy, open_timeout: Duration) -> StreamOpenRequest {
        StreamOpenRequest {
            policy,
            open_timeout,
            idle_timeout: Duration::from_secs(30),
        }
    }

    /// pinvou3 实测（2026-10-29 TensorFold 双机卡）：25K-token 系统提示词冷
    /// prefill 静默 ~30s 才出首字节——本地端点的头等待必须显著宽于云预算。
    /// env 是进程级状态，两个涉及 env 的测试用同一把锁串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn local_endpoints_get_the_wider_open_budget() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 评审 MINOR：宿主机可能 export 了超时变量——不清掉的话
        // `== LOCAL_STREAM_OPEN_TIMEOUT` 断言在那种机器上必红。持锁清理后
        // 本测试对环境完全密封。
        unsafe { std::env::remove_var("CODEWHALE_STREAM_OPEN_TIMEOUT_SECS") };
        unsafe { std::env::remove_var("DEEPSEEK_STREAM_OPEN_TIMEOUT_SECS") };
        // 本地各形态：回环/私网/链路本地/localhost 名（含大小写）、v6 链路本地、
        // IPv4-mapped v6、CGNAT（Tailscale 类）——后三类是评审 MINOR 补的口。
        for url in [
            "http://127.0.0.1:8889/v1",
            "http://localhost:8080/v1",
            "http://LOCALHOST:8080",
            "http://127.0.0.1/v1",
            "http://192.168.10.10:8888/v1",
            "http://10.0.0.5:11434/v1",
            "http://172.16.3.4/v1",
            "http://169.254.7.7/v1",
            "http://[::1]:9000/v1",
            "http://[fd00::1]:9000/v1",
            "http://[fe80::1]:9000/v1",
            "http://[::ffff:127.0.0.1]:9000/v1",
            "http://100.101.102.103:8000/v1",
        ] {
            assert!(endpoint_is_local(url), "应识别为本地端点：{url}");
            assert_eq!(
                stream_open_timeout_for(url),
                LOCAL_STREAM_OPEN_TIMEOUT,
                "本地端点应拿宽预算：{url}"
            );
        }
        // 云端与不可解析输入维持默认/保守。0.0.0.0 作为目的地属调用方
        // bug，刻意不放宽（见 endpoint_is_local 注释）。
        for url in [
            "https://api.deepseek.com/v1",
            "https://gateway.example.com/v1",
            "https://my-model.internal.example.com", // 可解析域名保守按远端
            "http://0.0.0.0:8888/v1",
            "",
            "not a url",
        ] {
            assert!(!endpoint_is_local(url), "不该判本地：{url:?}");
            assert_eq!(
                stream_open_timeout_for(url),
                DEFAULT_STREAM_OPEN_TIMEOUT,
                "远端应维持 45s：{url:?}"
            );
        }
    }

    #[test]
    fn env_override_wins_over_the_local_budget() {
        // 环境变量是两侧共用的逃生口：显式设置后本地/远端都听它的。
        // set/remove_var 在 edition 2024 是 unsafe：进程内其他线程可能并发
        // 读 env——本测试与上面那个都持有 ENV_LOCK，且两个调用之间没有
        // await 点，实际单线程访问。
        // 评审 MINOR：断言 panic 时变量会泄进进程毒化其他测试——用 Drop
        // 守卫保证无论怎么退出都清理。
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                unsafe { std::env::remove_var("CODEWHALE_STREAM_OPEN_TIMEOUT_SECS") };
            }
        }
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = EnvReset;
        unsafe { std::env::set_var("CODEWHALE_STREAM_OPEN_TIMEOUT_SECS", "66") };
        let r = stream_open_timeout_for("http://127.0.0.1:8889/v1");
        assert_eq!(r, Duration::from_secs(66));
    }

    async fn ok_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn open_returns_first_attempt_response_on_dual_policy() {
        let server = ok_server().await;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = reqwest::Client::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let response = open_sse_response(
            &open_req(StreamHttpPolicy::DualWithH1Fallback, Duration::from_secs(5)),
            |policy| {
                assert_eq!(policy, StreamHttpPolicy::DualWithH1Fallback);
                let attempts = Arc::clone(&attempts);
                let client = client.clone();
                let url = server.uri();
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Ok(client.post(url).send().await?)
                }
            },
        )
        .await
        .expect("first attempt succeeds");
        assert_eq!(response.status(), 200);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn header_stall_on_dual_policy_retries_exactly_once_on_h1() {
        let server = ok_server().await;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = reqwest::Client::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let response = open_sse_response(
            &open_req(
                StreamHttpPolicy::DualWithH1Fallback,
                Duration::from_millis(150),
            ),
            |policy| {
                let attempts = Arc::clone(&attempts);
                let client = client.clone();
                let url = server.uri();
                async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        // First attempt stalls before response headers.
                        assert_eq!(policy, StreamHttpPolicy::DualWithH1Fallback);
                        std::future::pending::<()>().await;
                    }
                    assert_eq!(policy, StreamHttpPolicy::Http1Only);
                    Ok(client.post(url).send().await?)
                }
            },
        )
        .await
        .expect("H1 fallback retry succeeds");
        assert_eq!(response.status(), 200);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "exactly one fallback retry"
        );
    }

    #[tokio::test]
    async fn transport_error_before_headers_retries_exactly_once_on_h1() {
        let server = ok_server().await;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = reqwest::Client::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let response = open_sse_response(
            &open_req(StreamHttpPolicy::DualWithH1Fallback, Duration::from_secs(5)),
            |policy| {
                let attempts = Arc::clone(&attempts);
                let client = client.clone();
                let url = server.uri();
                async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        assert_eq!(policy, StreamHttpPolicy::DualWithH1Fallback);
                        return Err(anyhow::Error::new(LlmError::NetworkError(
                            "connection reset before response headers".to_string(),
                        ))
                        .context("Chat API request failed"));
                    }
                    assert_eq!(policy, StreamHttpPolicy::Http1Only);
                    Ok(client.post(url).send().await?)
                }
            },
        )
        .await
        .expect("H1 fallback retry succeeds after a transport error");
        assert_eq!(response.status(), 200);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "exactly one fallback retry"
        );
    }

    #[tokio::test]
    async fn header_stall_when_h1_pinned_never_retries_and_reports_timeout_text() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let err = open_sse_response(
            &open_req(StreamHttpPolicy::Http1Only, Duration::from_millis(100)),
            |_| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    unreachable!("stalled attempt never resolves")
                }
            },
        )
        .await
        .expect_err("H1-pinned stall fails without retry");
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "no retry when pinned");
        let text = err.to_string();
        assert!(text.contains("did not receive response headers"), "{text}");
        assert!(err.is::<HeaderDeadline>());
        // The whole point of the typed error: a header stall must reach the
        // shared retry layer as retryable. As an untyped anyhow error it
        // killed the turn outright, so a long root run lost all its work while
        // a sub-agent — which text-matches the same message in its own
        // classifier — would have retried and continued.
        let classified = err
            .downcast_ref::<crate::llm_client::LlmError>()
            .expect("header stall must be a typed LlmError");
        assert!(
            classified.is_retryable(),
            "header stall must be retryable: {classified:?}"
        );
        assert!(text.contains("CODEWHALE_FORCE_HTTP1=1"), "{text}");
        assert!(
            !text.contains("HTTP/2 and HTTP/1.1"),
            "single-protocol stall must not claim a dual-protocol attempt: {text}"
        );
    }

    #[tokio::test]
    async fn transport_error_when_h1_pinned_never_retries() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let err = open_sse_response(
            &open_req(StreamHttpPolicy::Http1Only, Duration::from_secs(5)),
            |_| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow::Error::new(LlmError::NetworkError(
                        "connection reset before response headers".to_string(),
                    )))
                }
            },
        )
        .await
        .expect_err("an H1-pinned transport error must not retry");
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "no retry when pinned");
        assert!(err.to_string().contains("connection reset"), "{err}");
    }

    #[tokio::test]
    async fn provider_error_from_h1_fallback_keeps_its_semantic_type() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let err = open_sse_response(
            &open_req(StreamHttpPolicy::DualWithH1Fallback, Duration::from_secs(5)),
            |policy| {
                let attempts = Arc::clone(&attempts);
                async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        assert_eq!(policy, StreamHttpPolicy::DualWithH1Fallback);
                        return Err(anyhow::Error::new(LlmError::NetworkError(
                            "connection reset before response headers".to_string(),
                        )));
                    }
                    assert_eq!(policy, StreamHttpPolicy::Http1Only);
                    Err(anyhow::Error::new(LlmError::InvalidRequest {
                        status: 400,
                        message: "invalid request".to_string(),
                    }))
                }
            },
        )
        .await
        .expect_err("the H1 provider error must be returned");
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "one fallback attempt");
        assert!(
            matches!(
                err.downcast_ref::<LlmError>(),
                Some(LlmError::InvalidRequest { status: 400, .. })
            ),
            "provider error was reclassified: {err:#}"
        );
    }

    #[tokio::test]
    async fn attempt_error_before_headers_is_not_h1_retried() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let err = open_sse_response(
            &open_req(StreamHttpPolicy::DualWithH1Fallback, Duration::from_secs(5)),
            |_| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow::anyhow!("HTTP 401: invalid api key"))
                }
            },
        )
        .await
        .expect_err("provider error propagates");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "non-stall errors are never H1-retried"
        );
        assert!(err.to_string().contains("HTTP 401"), "{err}");
    }

    #[tokio::test]
    async fn double_stall_reports_both_protocols_in_timeout_text() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let err = open_sse_response(
            &open_req(
                StreamHttpPolicy::DualWithH1Fallback,
                Duration::from_millis(100),
            ),
            |_| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    unreachable!("stalled attempt never resolves")
                }
            },
        )
        .await
        .expect_err("double stall fails");
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "one fallback, no more");
        let text = err.to_string();
        assert!(text.contains("HTTP/2 and HTTP/1.1"), "{text}");
    }

    #[test]
    fn h1_retry_only_on_dual_policy() {
        assert!(should_retry_with_h1(
            StreamHttpPolicy::DualWithH1Fallback,
            "http2 protocol error"
        ));
        assert!(!should_retry_with_h1(
            StreamHttpPolicy::Http1Only,
            "http2 protocol error"
        ));
    }

    #[test]
    fn stream_open_timeout_defaults_and_clamps_env_values() {
        assert_eq!(stream_open_timeout_from_env(None), Duration::from_secs(45));
        assert_eq!(
            stream_open_timeout_from_env(Some("not-a-number")),
            Duration::from_secs(45)
        );
        assert_eq!(
            stream_open_timeout_from_env(Some("1")),
            Duration::from_secs(5)
        );
        assert_eq!(
            stream_open_timeout_from_env(Some("120")),
            Duration::from_secs(120)
        );
        assert_eq!(
            stream_open_timeout_from_env(Some("999")),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn idle_message_is_stable() {
        let msg = idle_timeout_message(
            Duration::from_secs(30),
            0,
            Duration::from_secs(30),
            Duration::from_secs(30),
        );
        assert!(msg.contains("idle timeout"));
        assert!(msg.contains("bytes_received=0"));
    }
}
