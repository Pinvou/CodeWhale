use super::*;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use codewhale_config::provider::WireFormat;
use futures_util::StreamExt;

use crate::config::{Config, ProviderConfig, ProvidersConfig, RetryConfig};
use crate::models::Message;
use crate::models::Role;
use crate::models::SystemPrompt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn legacy_completed_item_fingerprint(item: &Value, is_codex: bool) -> String {
    let mut canonical = item.clone();
    let is_reasoning = item["type"] == "reasoning";
    let is_assistant = item["type"] == "message" && item["role"] == "assistant";
    // Remove only optional representations with identical meaning. The
    // replay proof still seals the original terminal output.
    if let Some(fields) = canonical.as_object_mut() {
        if (is_reasoning || is_assistant || item["type"] == "function_call")
            && fields
                .get("status")
                .is_some_and(|status| status == "completed")
        {
            fields.remove("status");
        }
        if is_assistant && fields.get("phase").is_some_and(Value::is_null) {
            fields.remove("phase");
        }
        if is_reasoning {
            if fields
                .get("summary")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                fields.remove("summary");
            }
            if fields.get("content").is_some_and(|content| {
                content.is_null() || content.as_array().is_some_and(Vec::is_empty)
            }) {
                fields.remove("content");
            }
        }
    }
    if is_assistant {
        if is_codex && let Some(message) = canonical.as_object_mut() {
            message.retain(|field, value| !is_null_codex_assistant_metadata(field, value));
        }
        if let Some(parts) = canonical.get_mut("content").and_then(Value::as_array_mut) {
            for part in parts
                .iter_mut()
                .filter(|part| part["type"] == "output_text")
                .filter_map(Value::as_object_mut)
            {
                for field in ["annotations", "logprobs"] {
                    if part
                        .get(field)
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                    {
                        part.remove(field);
                    }
                }
            }
        }
    }
    canonical.sort_all_objects();
    crate::hashing::sha256_hex(canonical.to_string())
}

#[test]
fn streaming_fingerprint_preserves_canonical_completed_item_bytes() {
    let items = [
        json!({"type": "reasoning", "summary": [], "content": null, "status": "completed", "id": "r1",
            "encrypted_content": "\"é中\\z".repeat(4096), "unknown": {"z": true, "a": [null, 42, {"b": false, "a": 1}]}}),
        json!({"role": "assistant", "type": "message", "status": "completed", "phase": null,
            "encrypted_content": null, "internal_chat_message_metadata_passthrough": null,
            "content": [{"type": "output_text", "text": "hello", "logprobs": [], "annotations": []},
                {"type": "unknown", "annotations": [], "logprobs": []}]}),
        json!({"type": "function_call", "status": "completed", "arguments": "{\"k\":true}", "id": "f1"}),
        json!({"type": "unknown", "status": "completed", "content": null}),
        json!([{"status": "completed", "type": "reasoning"}, 2, "é"]),
    ];
    for item in items {
        for is_codex in [false, true] {
            assert_eq!(
                completed_item_fingerprint(&item, is_codex),
                legacy_completed_item_fingerprint(&item, is_codex)
            );
        }
    }
    assert_ne!(
        completed_item_fingerprint(
            &json!({"type": "reasoning", "encrypted_content": "one"}),
            false
        ),
        completed_item_fingerprint(
            &json!({"type": "reasoning", "encrypted_content": "two"}),
            false
        )
    );
}

#[derive(Clone)]
struct RetryThenSuccess {
    attempts: Arc<AtomicUsize>,
    retry_status: u16,
    retry_body: &'static str,
}

impl Respond for RetryThenSuccess {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut response =
                ResponseTemplate::new(self.retry_status).set_body_string(self.retry_body);
            if self.retry_status == 429 {
                response = response.insert_header("Retry-After", "0");
            }
            return response;
        }

        ResponseTemplate::new(200)
            .insert_header("Content-Type", "text/event-stream")
            .set_body_string("data: [DONE]\n\n")
    }
}

#[derive(Clone)]
struct AlwaysError {
    attempts: Arc<AtomicUsize>,
    status: u16,
    body: &'static str,
}

impl Respond for AlwaysError {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(self.status).set_body_string(self.body)
    }
}

/// A thinking block carrying encrypted reasoning that is replayable on the
/// Codex route for `model`. Required ahead of any `ToolUse` block in a test
/// history: a reasoning-capable model's bare function_call is chain-dropped
/// by the pairing guard.
fn codex_reasoning_block(model: &str) -> ContentBlock {
    ContentBlock::Thinking {
        thinking: String::new(),
        signature: None,
        state: Some(OpaqueReasoningState {
            provider: ApiProvider::OpenaiCodex.as_str().to_string(),
            api: "openai-responses".to_string(),
            model: model.to_string(),
            id: None,
            encrypted_content: "enc_test_payload".to_string(),
            endpoint: Some("fp-codex-endpoint".to_string()),
        }),
        redacted_data: None,
        reasoning_details: None,
    }
}

fn minimal_responses_request() -> MessageRequest {
    MessageRequest {
        model: "gpt-5.5".to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "hello".to_string(),
                cache_control: None,
            }],
        }],
        max_tokens: 128,
        system: None,
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    }
}

fn test_codex_config(server: &MockServer) -> Config {
    Config {
        provider: Some("openai-codex".to_string()),
        retry: Some(RetryConfig {
            rate_limit: crate::config::RateLimitRetryPolicy::default(),
            enabled: Some(true),
            max_retries: Some(1),
            initial_delay: Some(0.0),
            max_delay: Some(0.0),
            exponential_base: Some(1.0),
        }),
        providers: Some(ProvidersConfig {
            openai_codex: ProviderConfig {
                base_url: Some(server.uri()),
                ..ProviderConfig::default()
            },
            ..ProvidersConfig::default()
        }),
        ..Config::default()
    }
}

#[tokio::test]
async fn responses_stream_retries_rate_limited_request() {
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(RetryThenSuccess {
            attempts: Arc::clone(&attempts),
            retry_status: 429,
            retry_body: "rate limited",
        })
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut request = minimal_responses_request();
    request.max_tokens = 384_000;
    let prepared = client
        .prepare_outbound_request(request, true)
        .expect("responses request prepares");
    // The Codex OAuth Responses endpoint rejects `max_output_tokens`
    // ("Unsupported parameter"), so the prepared body must omit it even
    // though the resolved request envelope carries a cap.
    assert!(prepared.body.get("max_output_tokens").is_none());
    let mut stream = client.handle_responses_stream(&prepared).await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    })
    .await
    .expect("Responses retry stream should finish after [DONE]");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let requests = server
        .received_requests()
        .await
        .expect("recorded retry requests");
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = serde_json::from_slice(&request.body).expect("Responses JSON");
        assert!(
            body.get("max_output_tokens").is_none(),
            "Codex Responses body must not name the unsupported output cap: {body}"
        );
    }
}

#[tokio::test]
async fn responses_stream_retries_transient_server_error() {
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(RetryThenSuccess {
            attempts: Arc::clone(&attempts),
            retry_status: 503,
            retry_body: "temporarily unavailable",
        })
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    })
    .await
    .expect("Responses retry stream should finish after [DONE]");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn responses_stream_retries_upstream_499_before_streaming() {
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(RetryThenSuccess {
            attempts: Arc::clone(&attempts),
            retry_status: 499,
            retry_body: "upstream request cancelled",
        })
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    })
    .await
    .expect("Responses retry stream should finish after [DONE]");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn responses_stream_finishes_on_semantic_terminal_event_without_done_marker() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .expect("semantic Responses stream opens");

    let mut saw_stop = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if matches!(event.unwrap(), StreamEvent::MessageStop) {
                saw_stop = true;
            }
        }
    })
    .await
    .expect("terminal event ends the stream without [DONE]");
    assert!(saw_stop);
}

#[tokio::test]
async fn responses_stream_surfaces_notice_for_web_search_call_items() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"call_id\":\"call_1\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .expect("semantic Responses stream opens");

    let mut saw_notice = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if let Ok(StreamEvent::ContentBlockStart {
                content_block: ContentBlockStart::Text { text },
                ..
            }) = event
                && text.contains("not replayed")
            {
                saw_notice = true;
            }
        }
    })
    .await
    .expect("stream terminates");
    assert!(saw_notice, "web_search_call must surface a visible notice");
}

#[tokio::test]
async fn responses_stream_fails_fast_on_non_retryable_provider_error() {
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(AlwaysError {
            attempts: Arc::clone(&attempts),
            status: 403,
            body: "<html><title>Access Denied</title><body>Security alert. Contact support. Ray ID 1234abcd.</body></html>",
        })
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };

    let err = match client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
    {
        Ok(_) => panic!("non-retryable Responses errors should fail fast"),
        Err(err) => err,
    };

    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let message = format!("{err:#}");
    assert!(
        message.contains("Responses API request failed"),
        "{message}"
    );
    assert!(message.contains("OpenAI Codex"), "{message}");
    assert!(message.contains("Access Denied"), "{message}");
    assert!(
        message.contains("blocked before it reached the model"),
        "{message}"
    );
    // #3884: the structured LlmError must stay downcastable through the
    // context layers so sub-agent failure records can classify it.
    assert!(
        err.downcast_ref::<crate::llm_client::LlmError>().is_some(),
        "LlmError should survive the anyhow chain"
    );
}

#[test]
fn responses_body_serializes_the_child_catalog_without_duplication() {
    // Mirror of the Anthropic contract: the real child catalog fixture
    // maps 1:1 into Responses function tools with one canonical `read` entry.
    // Skills are discoverable through tool_search, so the child wire catalog
    // carries no load_skill at all.
    let tools = crate::tools::subagent::kimi_general_child_request_tools_fixture();
    let mut request = minimal_responses_request();
    request.tools = Some(tools);
    let body = build_responses_body(&request);
    let serialized = body["tools"]
        .as_array()
        .expect("tools serialize as an array");
    let reads: Vec<_> = serialized
        .iter()
        .filter(|tool| tool["name"] == "read")
        .collect();
    assert_eq!(
        reads.len(),
        1,
        "exactly one canonical read definition reaches the Responses wire"
    );
    assert!(
        reads[0]["parameters"]["properties"].is_object(),
        "read keeps a valid parameters schema: {}",
        reads[0]
    );
    assert!(
        serialized.iter().all(|tool| tool["name"] != "load_skill"),
        "load_skill must not appear on the child Responses wire"
    );
}

#[test]
fn responses_always_disables_strict_and_normalizes_explicit_non_strict_tools() {
    let tools = crate::tools::subagent::kimi_general_child_request_tools_fixture();
    let mut request = minimal_responses_request();
    request.tools = Some(tools.clone());
    let body = build_responses_body(&request);
    assert!(
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["strict"] == json!(false))
    );

    let mut apply_patch = tools[0].clone();
    apply_patch.name = "apply_patch".to_string();
    apply_patch.strict = Some(false);
    apply_patch.input_schema = json!({
        "type": "object",
        "required": ["replace", "patch", "mode"],
        "properties": {
            "patch": {"type": "string"},
            "replace": {"type": "array"},
            "mode": {"type": "string"}
        },
        "oneOf": [
            {"required": ["patch"]},
            {"required": ["replace"]}
        ]
    });
    let mut non_strict_request = minimal_responses_request();
    non_strict_request.tools = Some(vec![apply_patch.clone()]);
    let non_strict_body = build_responses_body(&non_strict_request);
    let mut expected = apply_patch.input_schema.clone();
    crate::tools::schema_sanitize::sanitize(&mut expected);
    crate::tools::schema_canonicalize::canonicalize_schema(&mut expected);
    crate::tools::schema_sanitize::sanitize_for_responses(&mut expected);
    assert_eq!(non_strict_body["tools"][0]["parameters"], expected);
    assert_ne!(
        non_strict_body["tools"][0]["parameters"],
        apply_patch.input_schema
    );
    // Teeth against a mirror-pin regression (round-13 review): the fixture's
    // multi-element `required` is unsorted, and ONLY the explicit
    // normalization sorts it — `sanitize_for_responses` alone on the raw
    // schema would ship the declared order. If the production path ever
    // stops normalizing explicit relaxed tools on this lane, the shipped
    // order diverges from `expected` and this assertion fails even though
    // the mirrored computation above stays identical.
    assert_eq!(
        non_strict_body["tools"][0]["parameters"]["required"],
        json!(["mode", "patch", "replace"]),
        "the wire must carry the canonicalized required order, proving the explicit normalization ran on this lane"
    );

    let mut strict_tool = tools[0].clone();
    strict_tool.strict = Some(true);
    let mut strict_request = minimal_responses_request();
    strict_request.tools = Some(vec![strict_tool]);
    let strict_body = build_responses_body(&strict_request);
    assert_eq!(strict_body["tools"][0]["strict"], json!(false));
}

#[tokio::test]
async fn responses_stream_open_preserves_wire_headers_through_shared_seam() {
    use wiremock::matchers::header;

    let server = MockServer::start().await;
    // Every wire-specific header (SSE accept, Responses beta opt-in,
    // originator, bearer auth from the default headers) must survive the
    // shared stream-entry open path; the mock only answers when all are
    // present.
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .and(header("Accept", "text/event-stream"))
        .and(header("OpenAI-Beta", "responses=experimental"))
        .and(header("originator", "codex_cli_rs"))
        .and(header("Authorization", "Bearer test-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .expect("stream opens with preserved headers");

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    })
    .await
    .expect("stream should finish after [DONE]");
}

#[tokio::test]
async fn responses_stream_inserts_boundary_between_reasoning_summary_parts() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"item_id\":\"rs_1\",\"summary_index\":0,\"part\":{\"type\":\"summary_text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"partA\"}\n\n",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"item_id\":\"rs_1\",\"summary_index\":1,\"part\":{\"type\":\"summary_text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"partB\"}\n\n",
        "data: {\"type\":\"response.output_item.done\"}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();

    let mut thinking = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if let StreamEvent::ContentBlockDelta {
                delta: Delta::ThinkingDelta { thinking: chunk },
                ..
            } = event.unwrap()
            {
                thinking.push_str(&chunk);
            }
        }
    })
    .await
    .expect("Responses reasoning stream should finish after [DONE]");

    // The second summary part must be separated from the first by a
    // paragraph break, and no separator may precede the first part.
    assert_eq!(thinking, "partA\n\npartB");
}

#[test]
fn codex_reasoning_effort_uses_responses_labels() {
    assert_eq!(codex_responses_reasoning_effort("max"), Some("xhigh"));
    assert_eq!(codex_responses_reasoning_effort("maximum"), Some("xhigh"));
    assert_eq!(codex_responses_reasoning_effort("xhigh"), Some("xhigh"));
    assert_eq!(codex_responses_reasoning_effort("ultra"), Some("xhigh"));
    assert_eq!(codex_responses_reasoning_effort("ultracode"), Some("xhigh"));
    assert_eq!(codex_responses_reasoning_effort("high"), Some("high"));
    assert_eq!(codex_responses_reasoning_effort("medium"), Some("medium"));
    assert_eq!(codex_responses_reasoning_effort("minimal"), Some("low"));
    assert_eq!(codex_responses_reasoning_effort("auto"), Some("medium"));
    assert_eq!(codex_responses_reasoning_effort("off"), Some("low"));
}

/// Concentrate's parameter reference documents `model`, `input`, `stream`,
/// `max_output_tokens`, `tools`/`tool_choice`/`parallel_tool_calls`, and
/// `reasoning.effort`; `store`, `include`, `instructions`, and
/// `reasoning.summary` are absent. The body sends only documented fields and
/// carries the system prompt as a leading `system` input item.
/// https://concentrate.ai/docs/api-reference/endpoint/request-parameters
#[test]
fn concentrate_responses_body_sends_only_documented_fields() {
    let mut request = minimal_responses_request();
    request.model = "openai/gpt-5.6-sol".to_string();
    request.system = Some(SystemPrompt::Text(
        "You are the Codewhale test system prompt.".to_string(),
    ));
    request.reasoning_effort = Some("high".to_string());
    request.tools = Some(vec![Tool {
        tool_type: None,
        name: "read".to_string(),
        description: "Read a file".to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
        allowed_callers: None,
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    }]);

    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::Concentrate,
        ApiProvider::Concentrate.as_str(),
        "fp-concentrate-endpoint",
    );
    let documented = [
        "model",
        "input",
        "max_output_tokens",
        "temperature",
        "top_p",
        "stream",
        "text",
        "reasoning",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "routing",
        "cache_control",
        "prompt_cache_options",
    ];
    for key in body.as_object().expect("object body").keys() {
        assert!(
            documented.contains(&key.as_str()),
            "undocumented top-level field `{key}` reached the Concentrate wire: {body}"
        );
    }
    assert_eq!(
        body["model"], "openai/gpt-5.6-sol",
        "provider/model ids pass through verbatim"
    );
    assert_eq!(body["stream"], true);
    assert!(body.get("store").is_none(), "{body}");
    assert!(body.get("include").is_none(), "{body}");
    assert!(body.get("instructions").is_none(), "{body}");
    let input = body["input"].as_array().expect("input array");
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[0]["role"], "system");
    assert_eq!(input[0]["content"][0]["type"], "input_text");
    assert_eq!(
        input[0]["content"][0]["text"],
        "You are the Codewhale test system prompt."
    );
    assert_eq!(input[1]["role"], "user");
    assert_eq!(body["reasoning"], serde_json::json!({ "effort": "high" }));
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["name"], "read");
    assert_eq!(body["tools"][0]["strict"], false);
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], true);

    // The same request on the generic Responses path still carries the
    // OpenAI-only fields, so the Concentrate branch is a deliberate subset.
    let generic = build_responses_body_for_provider(
        &request,
        ApiProvider::Openai,
        ApiProvider::Openai.as_str(),
        "fp-generic-endpoint",
    );
    assert!(
        generic.get("store").is_some()
            && generic.get("include").is_some()
            && generic.get("instructions").is_some()
    );
}

#[test]
fn deepseek_flash_responses_body_uses_stateless_0731_contract() {
    let mut request = minimal_responses_request();
    request.model = "deepseek-v4-flash".to_string();
    request.reasoning_effort = Some("xhigh".to_string());
    request.temperature = Some(1.0);
    request.top_p = Some(0.95);
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "preserve this tool-loop reasoning".to_string(),
                signature: None,
                state: None,
                redacted_data: None,
                reasoning_details: None,
            }],
        },
    );

    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::Deepseek,
        ApiProvider::Deepseek.as_str(),
        "fp-deepseek-endpoint",
    );

    assert_eq!(body["model"], "deepseek-v4-flash");
    assert_eq!(body["max_output_tokens"], 128);
    assert_eq!(body["temperature"], 1.0);
    assert!(
        (body["top_p"].as_f64().expect("top_p number") - 0.95).abs() < 1e-6,
        "{}",
        body["top_p"]
    );
    assert_eq!(body.pointer("/reasoning/effort"), Some(&json!("max")));
    assert!(body.pointer("/reasoning/summary").is_none());
    assert!(body.get("include").is_none());
    assert!(body.get("store").is_none());
    assert_eq!(
        body.pointer("/input/0/content/0/type"),
        Some(&json!("reasoning_text"))
    );
    assert_eq!(
        body.pointer("/input/0/content/0/text"),
        Some(&json!("preserve this tool-loop reasoning"))
    );
}

#[test]
fn codex_responses_body_omits_the_output_cap_the_backend_rejects() {
    // The Codex OAuth Responses endpoint answers `max_output_tokens` with
    // "Unsupported parameter: max_output_tokens", which killed every
    // gpt-5.6-sol sub-agent turn. The omission must be route-specific:
    // other Responses providers keep the central cap on the wire.
    let mut request = minimal_responses_request();
    request.max_tokens = 4_096;

    let codex = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );
    assert!(
        codex.get("max_output_tokens").is_none(),
        "Codex Responses body names a parameter its backend rejects: {codex}"
    );
    assert!(
        codex.get("max_tokens").is_none() && codex.get("max_completion_tokens").is_none(),
        "no alternate output-cap spelling may sneak onto the Codex wire: {codex}"
    );

    let deepseek = build_responses_body_for_provider(
        &request,
        ApiProvider::Deepseek,
        ApiProvider::Deepseek.as_str(),
        "fp-deepseek-endpoint",
    );
    assert_eq!(deepseek["max_output_tokens"], json!(4_096));
}

#[test]
fn codex_replays_only_exact_model_opaque_reasoning_state() {
    const SENTINEL: &str = "readable private reasoning must not be replayed";
    const ENDPOINT_FP: &str = "fp-codex-endpoint";
    let state = OpaqueReasoningState {
        provider: ApiProvider::OpenaiCodex.as_str().to_string(),
        api: "openai-responses".to_string(),
        model: "gpt-5.5".to_string(),
        id: Some("rs_opaque".to_string()),
        encrypted_content: "enc_opaque_payload".to_string(),
        endpoint: Some(ENDPOINT_FP.to_string()),
    };
    let mut request = minimal_responses_request();
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: SENTINEL.to_string(),
                    signature: None,
                    state: Some(state),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message so
                // the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "done".to_string(),
                    cache_control: None,
                },
            ],
        },
    );

    let exact = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        ENDPOINT_FP,
    );
    let exact_wire = exact.to_string();
    assert!(!exact_wire.contains(SENTINEL), "{exact}");
    assert_eq!(exact.pointer("/input/0/type"), Some(&json!("reasoning")));
    assert_eq!(exact.pointer("/input/0/id"), Some(&json!("rs_opaque")));
    assert_eq!(exact.pointer("/input/0/summary"), Some(&json!([])));
    assert_eq!(
        exact.pointer("/input/0/encrypted_content"),
        Some(&json!("enc_opaque_payload"))
    );
    assert_eq!(exact.pointer("/input/1/type"), Some(&json!("message")));
    assert_eq!(exact.pointer("/input/1/role"), Some(&json!("assistant")));

    // A mid-session model switch invalidates the encrypted state. The
    // reasoning item is dropped — and a tool call that was to follow it
    // would be chain-dropped with it, because shipping the bare
    // function_call is an automatic 400 ("was provided without its required
    // 'reasoning' item").
    request.model = "gpt-5.6".to_string();
    let switched_model = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        ENDPOINT_FP,
    );
    assert!(!switched_model.to_string().contains(SENTINEL));
    assert!(
        switched_model
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{switched_model}"
    );

    let switched_provider = build_responses_body_for_provider(
        &request,
        ApiProvider::Deepseek,
        ApiProvider::Deepseek.as_str(),
        ENDPOINT_FP,
    );
    let switched_wire = switched_provider.to_string();
    assert!(!switched_wire.contains(SENTINEL), "{switched_provider}");
    assert!(
        !switched_wire.contains("enc_opaque_payload"),
        "{switched_provider}"
    );
}

/// A tool chain whose reasoning was captured on another model must lose the
/// reasoning item, the function calls, AND their outputs together — replaying
/// the calls alone is the "function_call provided without its required
/// 'reasoning' item" 400 that previously bricked cross-model resumes.
#[test]
fn codex_chain_drops_tool_calls_whose_reasoning_is_not_replayable() {
    let mut request = minimal_responses_request();
    request.messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                // Captured on gpt-5.5 but replayed on gpt-5.6: unusable.
                codex_reasoning_block("gpt-5.5"),
                ContentBlock::ToolUse {
                    id: "call_orphan|fc_old".to_string(),
                    name: "read".to_string(),
                    input: json!({"path": "x"}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_orphan|fc_old".to_string(),
                content: "stale output".to_string(),
                is_error: None,
                content_blocks: None,
            }],
        },
        // The same orphaned call can also surface as a `tool`-role history
        // message (imported/legacy transcript shape); its output must be
        // filtered too.
        Message {
            role: Role::Unrecognized("tool".to_string()),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_orphan|fc_old".to_string(),
                content: "stale output via tool role".to_string(),
                is_error: None,
                content_blocks: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "continue".to_string(),
                cache_control: None,
            }],
        },
    ];
    request.model = "gpt-5.6".to_string();

    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );
    let input = body["input"].as_array().expect("input items");
    assert!(
        input.iter().all(|item| {
            !matches!(
                item["type"].as_str(),
                Some("reasoning") | Some("function_call") | Some("function_call_output")
            )
        }),
        "orphaned chain must be dropped whole: {body}"
    );
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "message" && item["role"] == "user"),
        "the plain user turn must survive: {body}"
    );

    // The next valid assistant chain can reuse a bare call ID allocated by a
    // previous response, while preserving its own Responses item identity.
    request.messages.extend([
        Message {
            role: Role::Assistant,
            content: vec![
                codex_reasoning_block("gpt-5.6"),
                ContentBlock::Text {
                    text: "older visible assistant text".to_owned(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_mixed|fc_mixed".to_owned(),
                    name: "read".to_owned(),
                    input: json!({"path": "old"}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: serde_json::from_value(json!([
                {"type":"tool_result", "tool_use_id":"call_mixed|fc_mixed", "content":"stale output from mixed assistant"},
                {"type":"text", "text":"<image path=\"tool-image.png\">"},
                {"type":"image_url", "image_url":{"url":"data:image/png;base64,T09P"}},
                {"type":"text", "text":"</image>"},
                {"type":"text", "text":"<image path=\"blind-tool-image.png\">"},
                {"type":"text", "text":"[image content omitted: the active model (blind) does not accept image input.]"},
                {"type":"text", "text":"</image>"},
                {"type":"text", "text":"<image path=\"legacy-note\">"},
                {"type":"text", "text":"Independent imported user text"},
                {"type":"text", "text":"</image>"},
            ])).unwrap(),
        },
        Message {
            role: Role::User,
            content: serde_json::from_value(json!([
                {"type":"text", "text":"<image path=\"user-image.png\">"},
                {"type":"image_url", "image_url":{"url":"data:image/png;base64,VVNFUg=="}},
                {"type":"text", "text":"</image>"},
            ])).unwrap(),
        },
        Message {
            role: Role::Assistant,
            content: vec![
                codex_reasoning_block("gpt-5.6"),
                ContentBlock::ToolUse {
                    id: "call_orphan|fc_new".to_owned(),
                    name: "read".to_owned(),
                    input: json!({"path": "new"}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_orphan|fc_new".to_owned(),
                content: "fresh result".to_owned(),
                is_error: None,
                content_blocks: None,
            }],
        },
    ]);
    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );
    let input = body["input"].as_array().expect("input items");
    assert!(
        input.windows(2).any(|pair| {
            pair[0]["type"] == "function_call"
                && pair[0]["id"] == "fc_new"
                && pair[0]["call_id"] == "call_orphan"
                && pair[1]
                    == json!({
                        "type": "function_call_output",
                        "call_id": "call_orphan",
                        "output": "fresh result",
                    })
        }),
        "the fresh result must survive with its own call: {body}"
    );
    assert!(!body.to_string().contains("stale output"));
    assert!(!body.to_string().contains("fc_mixed"));
    assert!(body.to_string().contains("older visible assistant text"));
    assert!(!body.to_string().contains("tool-image.png"));
    assert!(!body.to_string().contains("image content omitted:"));
    assert!(!body.to_string().contains("data:image/png;base64,T09P"));
    assert!(body.to_string().contains("Independent imported user text"));
    assert!(body.to_string().contains("data:image/png;base64,VVNFUg=="));
}

/// Reasoning items with no following output (an interrupted reasoning-only
/// turn, or reasoning chased away from its produced item) are rejected with
/// "was provided without its required following item" and must be dropped.
#[test]
fn responses_will_not_replay_a_call_before_its_verified_reasoning() {
    let mut request = minimal_responses_request();
    request.model = "gpt-5.6".to_owned();
    request.messages = serde_json::from_value(json!([
        {"role":"assistant", "content":[{"type":"tool_use", "id":"call_pre|fc_pre", "name":"read", "input":{}}]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"call_pre|fc_pre", "content":"result"}]}
    ])).unwrap();
    request.messages[0]
        .content
        .push(codex_reasoning_block("gpt-5.6"));
    let provider = ApiProvider::OpenaiCodex;
    let body = build_responses_body_for_provider(
        &request,
        provider,
        provider.as_str(),
        "fp-codex-endpoint",
    );
    assert_eq!(body["input"], json!([]));

    let reasoning = request.messages[0].content.pop().unwrap();
    request.messages[0].content.insert(0, reasoning);
    let body = build_responses_body_for_provider(
        &request,
        provider,
        provider.as_str(),
        "fp-codex-endpoint",
    );
    assert_eq!(body["input"][0]["type"], "reasoning");
    assert_eq!(body["input"][1]["type"], "function_call");
    assert_eq!(body["input"][2]["type"], "function_call_output");

    request.model = "gpt-4.1".to_owned();
    request.messages[0].content[0] = serde_json::from_value(json!({
        "type":"thinking", "thinking":"summary only"
    }))
    .unwrap();
    let body = build_responses_body_for_provider(
        &request,
        provider,
        provider.as_str(),
        "fp-codex-endpoint",
    );
    assert_eq!(body["input"][0]["type"], "function_call");
    assert_eq!(body["input"][1]["type"], "function_call_output");
}

#[test]
fn codex_drops_orphaned_reasoning_items_without_a_following_output() {
    let mut request = minimal_responses_request();
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            // Reasoning-only turn: interrupted before any output.
            content: vec![codex_reasoning_block("gpt-5.5")],
        },
    );

    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );
    let input = body["input"].as_array().expect("input items");
    assert!(
        input.iter().all(|item| item["type"] != "reasoning"),
        "trailing bare reasoning must be dropped: {body}"
    );
}

#[test]
fn responses_replay_omissions_reach_the_default_tui_log() {
    const PROBE: &str = "CODEWHALE_TEST_RESPONSES_REPLAY_TUI_LOG";
    const NAME: &str =
        "client::responses::tests::responses_replay_omissions_reach_the_default_tui_log";

    const PROBE_ARGS: [&str; 3] = ["--exact", NAME, "--test-threads=1"];

    // The runtime logger installs a process-wide subscriber and redirects stderr.
    let probe_root = std::env::var_os(PROBE).filter(|_| std::env::args_os().skip(1).eq(PROBE_ARGS));
    let Some(probe_root) = probe_root else {
        // The parent cleans up after the child closes the subscriber's log file.
        let probe_root = tempfile::tempdir().expect("probe root");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(PROBE_ARGS)
            .env(PROBE, probe_root.path())
            .output()
            .expect("run replay log probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "replay log probe failed\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let _env_lock = crate::test_support::lock_test_env();
    let runtime_home = tempfile::tempdir_in(probe_root).expect("fixture runtime home");
    let _runtime = crate::test_support::EnvVarGuard::set("CODEWHALE_HOME", runtime_home.path());
    let _filter = crate::test_support::EnvVarGuard::remove("RUST_LOG");
    assert!(!crate::logging::is_verbose());
    assert_eq!(
        crate::runtime_log::log_directory(),
        Some(runtime_home.path().join("logs")),
        "the production logger must resolve the fixture directory"
    );
    let log = crate::runtime_log::init().expect("initialize TUI runtime log");

    codex_chain_drops_tool_calls_whose_reasoning_is_not_replayable();
    codex_drops_orphaned_reasoning_items_without_a_following_output();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let config = crate::test_support::custom_named_table_config(
                "incomplete_replay_fixture",
                Some("responses"),
                "http://127.0.0.1:1/v1",
                "fixture-key",
                "gpt-5.5",
            );
            let route = crate::route_runtime::resolve_runtime_route(
                &config,
                ApiProvider::Custom,
                Some("gpt-5.5"),
            )
            .unwrap();
            let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
            for reason in ["content_filter", "fixture-private-reason"] {
                let incomplete = json!({
                    "type": "response.incomplete",
                    "response": {
                        "status": "incomplete",
                        "incomplete_details": { "reason": reason }
                    }
                });
                let sse = format!(
                    "data: {}\n\ndata: {incomplete}\n\n",
                    json!({
                        "type": "response.output_item.added",
                        "item": {
                            "type": "function_call", "id": "fc_fixture",
                            "call_id": "call_fixture", "name": "fixture_tool"
                        }
                    })
                );
                let response = reqwest::Response::from(
                    http::Response::builder()
                        .body(reqwest::Body::from(sse))
                        .unwrap(),
                );
                let events = client
                    .read_responses_stream(
                        response,
                        ResponsesStreamContext {
                            wire_model: "gpt-5.5".to_owned(),
                            reasoning_origin: None,
                            requested_reasoning: true,
                            is_codex: false,
                            verify_tool_batches: true,
                            responses_tool_seen: None,
                            redirected_without_replay: false,
                            allow_stream_output: false,
                        },
                    )
                    .collect::<Vec<_>>()
                    .await;
                assert!(events.iter().all(|event| !matches!(
                    event,
                    Ok(StreamEvent::ContentBlockStart {
                        content_block: ContentBlockStart::ToolUse { .. },
                        ..
                    })
                )));
                assert!(events.last().is_some_and(Result::is_err));
            }
        });

    let contents = std::fs::read_to_string(log.log_path()).expect("read TUI runtime log");
    let chain_counts: Vec<_> = contents
        .split_whitespace()
        .filter(|word| word.starts_with("dropped_chains="))
        .collect();
    let orphan_counts: Vec<_> = contents
        .split_whitespace()
        .filter(|word| word.starts_with("dropped_orphans="))
        .collect();
    assert_eq!(chain_counts, ["dropped_chains=1", "dropped_chains=2"]);
    assert_eq!(orphan_counts, ["dropped_orphans=1"]);
    let incomplete_reasons: Vec<_> = contents
        .lines()
        .filter(|line| line.contains("Responses provider ended an incomplete native tool batch"))
        .flat_map(str::split_whitespace)
        .filter(|word| word.starts_with("reason="))
        .collect();
    assert_eq!(
        incomplete_reasons,
        ["reason=\"content_filter\"", "reason=\"unknown\""]
    );
    for fixture_value in [
        "enc_test_payload",
        "fc_mixed",
        "stale output",
        "fixture-private-reason",
    ] {
        assert!(
            !contents.contains(fixture_value),
            "log included replay payload"
        );
    }
}

#[tokio::test]
async fn codex_stream_captures_encrypted_reasoning_as_opaque_state() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"visible summary\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[],\"encrypted_content\":\"enc_state\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();
    let mut captured = None;
    while let Some(event) = stream.next().await {
        if let StreamEvent::ContentBlockDelta {
            delta: Delta::ReasoningStateDelta { state },
            ..
        } = event.unwrap()
        {
            captured = Some(state);
        }
    }

    let state = captured.expect("encrypted reasoning state delta");
    assert_eq!(state.provider, ApiProvider::OpenaiCodex.as_str());
    assert_eq!(state.api, "openai-responses");
    assert_eq!(state.model, "gpt-5.5");
    assert_eq!(state.id.as_deref(), Some("rs_1"));
    assert_eq!(state.encrypted_content, "enc_state");
    assert!(
        client
            .reasoning_scope
            .as_ref()
            .unwrap()
            .verifies_item(&state),
        "the captured state is bound to the capturing endpoint"
    );
}

/// Every Responses route requests `include: ["reasoning.encrypted_content"]`,
/// so every one of them must capture the encrypted item — not just Codex.
/// A non-Codex route that dropped the item shipped bare function calls that
/// OpenAI rejects with "provided without its required 'reasoning' item".
#[tokio::test]
async fn non_codex_responses_route_captures_encrypted_reasoning() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_9\"}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"visible summary\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_9\",\"summary\":[],\"encrypted_content\":\"enc_custom\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let config = Config {
        provider: Some("custom-a".to_string()),
        providers: Some(ProvidersConfig {
            custom: HashMap::from([(
                "custom-a".to_string(),
                ProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    base_url: Some(format!("{}/v1", server.uri())),
                    model: Some("gpt-5.5".to_string()),
                    api_key: Some("custom-test-key".to_string()),
                    wire: Some("responses".to_string()),
                    ..ProviderConfig::default()
                },
            )]),
            ..ProvidersConfig::default()
        }),
        ..Config::default()
    };
    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        DeepSeekClient::new(&config).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();
    let mut captured = None;
    while let Some(event) = stream.next().await {
        if let StreamEvent::ContentBlockDelta {
            delta: Delta::ReasoningStateDelta { state },
            ..
        } = event.unwrap()
        {
            captured = Some(state);
        }
    }

    let state = captured
        .expect("non-Codex Responses routes must capture encrypted reasoning for replay pairing");
    // The endpoint-scoped Custom tag (not the generic kind) pairs the
    // captured payload with the gateway that minted it.
    assert_eq!(state.provider, "custom/custom-a");
    assert_ne!(state.provider, client.api_provider.as_str());
    assert_eq!(state.model, "gpt-5.5");
    assert_eq!(state.encrypted_content, "enc_custom");
}

#[test]
fn deepseek_responses_reasoning_effort_uses_documented_labels() {
    assert_eq!(responses_reasoning_effort("low", true), Some("low"));
    assert_eq!(responses_reasoning_effort("medium", true), Some("high"));
    assert_eq!(responses_reasoning_effort("high", true), Some("high"));
    assert_eq!(responses_reasoning_effort("xhigh", true), Some("max"));
    assert_eq!(responses_reasoning_effort("max", true), Some("max"));
    // The off tier must disable thinking on the wire, not collapse into
    // low: DeepSeek documents `reasoning.effort: "none"` as the off value.
    assert_eq!(responses_reasoning_effort("off", true), Some("none"));
    assert_eq!(responses_reasoning_effort("disabled", true), Some("none"));
    assert_eq!(responses_reasoning_effort("none", true), Some("none"));
    assert_eq!(responses_reasoning_effort("false", true), Some("none"));
    // minimal stays a low tier for DeepSeek (undocumented label preserved
    // for Codex compatibility).
    assert_eq!(responses_reasoning_effort("minimal", true), Some("low"));
}

#[test]
fn codex_responses_body_uses_responses_reasoning_not_deepseek_thinking() {
    let request = MessageRequest {
        model: "gpt-5.5".to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "hello".to_string(),
                cache_control: None,
            }],
        }],
        max_tokens: 128,
        system: None,
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: Some("max".to_string()),
        stream: None,
        temperature: None,
        top_p: None,
    };

    let body = build_responses_body(&request);

    assert_eq!(
        body.pointer("/reasoning/effort").and_then(Value::as_str),
        Some("xhigh")
    );
    assert_eq!(
        body.pointer("/reasoning/summary").and_then(Value::as_str),
        Some("auto")
    );
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
}

#[test]
fn responses_failed_event_reports_nested_error() {
    let event = json!({
        "type": "response.failed",
        "response": {
            "id": "resp_123",
            "error": {
                "code": "rate_limit_exceeded",
                "message": "Please retry later"
            }
        }
    });

    let (code, message) = responses_event_error_details(&event);

    assert_eq!(code, "rate_limit_exceeded");
    assert_eq!(message, "Please retry later");
}

#[test]
fn responses_incomplete_event_reports_reason() {
    let event = json!({
        "type": "response.incomplete",
        "response": {
            "id": "resp_123",
            "status": "incomplete",
            "error": null,
            "incomplete_details": {
                "reason": "content_filter"
            }
        }
    });

    let (code, message) = responses_event_error_details(&event);

    assert_eq!(code, "content_filter");
    assert_eq!(message, "response incomplete: content_filter");
}

#[test]
fn responses_incomplete_stop_reason_preserves_provider_reason() {
    assert_eq!(
        responses_stop_reason(
            &json!({
                "status": "incomplete",
                "incomplete_details": { "reason": "max_output_tokens" }
            }),
            false,
        ),
        "incomplete:max_output_tokens"
    );
    assert_eq!(
        responses_stop_reason(&json!({"status": "incomplete"}), false),
        "incomplete:max_tokens"
    );
}

#[test]
fn parse_responses_usage_derives_cache_miss_and_reasoning() {
    let usage = json!({
        "input_tokens": 1000,
        "output_tokens": 200,
        "input_tokens_details": { "cached_tokens": 600 },
        "output_tokens_details": { "reasoning_tokens": 120 }
    });

    let parsed = parse_responses_usage(&usage);

    assert_eq!(parsed.input_tokens, 1000);
    assert_eq!(parsed.output_tokens, 200);
    assert_eq!(parsed.prompt_cache_hit_tokens, Some(600));
    // Cache-miss is derived as input minus the cached hit when cached > 0.
    assert_eq!(parsed.prompt_cache_miss_tokens, Some(400));
    // Reasoning surfaces from output_tokens_details (Responses dialect).
    assert_eq!(parsed.reasoning_tokens, Some(120));

    // Without cached/reasoning details, the derived fields stay None.
    let bare = json!({ "input_tokens": 1000, "output_tokens": 200 });
    let parsed_bare = parse_responses_usage(&bare);
    assert_eq!(parsed_bare.prompt_cache_hit_tokens, None);
    assert_eq!(parsed_bare.prompt_cache_miss_tokens, None);
    assert_eq!(parsed_bare.reasoning_tokens, None);
}

#[test]
fn parse_responses_usage_saturates_u64_fields() {
    let parsed = parse_responses_usage(&json!({
        "input_tokens": u64::MAX,
        "output_tokens": u64::MAX,
        "input_tokens_details": { "cached_tokens": u64::MAX },
        "output_tokens_details": { "reasoning_tokens": u64::MAX }
    }));
    assert_eq!(parsed.input_tokens, u32::MAX);
    assert_eq!(parsed.output_tokens, u32::MAX);
    assert_eq!(parsed.prompt_cache_hit_tokens, Some(u32::MAX));
    assert_eq!(parsed.prompt_cache_miss_tokens, Some(0));
    assert_eq!(parsed.reasoning_tokens, Some(u32::MAX));
}

#[test]
fn parse_responses_usage_reads_deepseek_top_level_cache_fields() {
    // DeepSeek's Responses dialect reports cache telemetry as top-level
    // `prompt_cache_hit_tokens` / `prompt_cache_miss_tokens` with
    // `cache_write_tokens` nested under `input_tokens_details` -- none of
    // which the old parser read (it only looked at
    // `input_tokens_details.cached_tokens`, which DeepSeek leaves unset,
    // so every V4 Flash turn recorded cache_hit = None).
    let usage = json!({
        "input_tokens": 1_000,
        "output_tokens": 200,
        "prompt_cache_hit_tokens": 600,
        "prompt_cache_miss_tokens": 200,
        "input_tokens_details": { "cached_tokens": 999, "cache_write_tokens": 100 },
        "output_tokens_details": { "reasoning_tokens": 120 }
    });

    let parsed = parse_responses_usage(&usage);

    // Top-level DeepSeek fields win over the nested OpenAI-style shape,
    // and the explicit miss is trusted over the derived fallback.
    assert_eq!(parsed.prompt_cache_hit_tokens, Some(600));
    assert_eq!(parsed.prompt_cache_miss_tokens, Some(200));
    assert_eq!(parsed.prompt_cache_write_tokens, Some(100));
    // `input_tokens` remains the provider-reported total; the pricing
    // layer partitions it into hit / miss / write classes.
    assert_eq!(parsed.input_tokens, 1_000);
    assert_eq!(parsed.output_tokens, 200);
    assert_eq!(parsed.reasoning_tokens, Some(120));

    // The parsed fields must reach the pricing classes unchanged: 600 hit
    // at the cache-read rate, 100 write at the creation rate, and the
    // remaining 300 (200 reported miss + 100 uncategorized) at the miss
    // rate -- instead of the pre-fix all-raw-input miss billing.
    let classes = crate::pricing::token_usage_for_pricing(&parsed);
    assert_eq!(classes.input, 300);
    assert_eq!(classes.cache_read, 600);
    assert_eq!(classes.cache_write, 100);
}

#[test]
fn parse_responses_usage_keeps_old_shape_with_cache_write_fallback() {
    // OpenAI-style payloads still parse from `input_tokens_details` alone:
    // hit from `cached_tokens` (fallback), miss derived as input minus
    // hit, and the write class from `cache_write_tokens` when present.
    let usage = json!({
        "input_tokens": 1_000,
        "output_tokens": 200,
        "input_tokens_details": { "cached_tokens": 600, "cache_write_tokens": 100 }
    });

    let parsed = parse_responses_usage(&usage);

    assert_eq!(parsed.input_tokens, 1_000);
    assert_eq!(parsed.prompt_cache_hit_tokens, Some(600));
    assert_eq!(parsed.prompt_cache_miss_tokens, Some(400));
    assert_eq!(parsed.prompt_cache_write_tokens, Some(100));
    assert_eq!(parsed.reasoning_tokens, None);
}

/// Regression fixture for the reasoning double-billing bug: a real
/// Responses usage payload has to survive the whole way into the pricing
/// conversion without reasoning tokens being charged twice. OpenAI's
/// `output_tokens` is already the *total* billable completion count, with
/// `output_tokens_details.reasoning_tokens` a subset of it.
#[test]
fn responses_usage_reaches_pricing_conversion_without_double_billing_reasoning() {
    use crate::config::ApiProvider;
    use crate::pricing::{calculate_turn_cost_estimate_for_provider, token_usage_for_pricing};

    let usage = parse_responses_usage(&json!({
        "input_tokens": 10_000,
        "output_tokens": 4_000,
        "total_tokens": 14_000,
        "input_tokens_details": { "cached_tokens": 6_000 },
        "output_tokens_details": { "reasoning_tokens": 3_500 }
    }));

    let classes = token_usage_for_pricing(&usage);
    assert_eq!(classes.output, 4_000, "reasoning must not inflate output");
    assert_eq!(classes.input, 4_000);
    assert_eq!(classes.cache_read, 6_000);
    assert_eq!(classes.cache_write, 0);

    // gpt-5.5: 0.50 cache-read / 5.00 input / 30.00 output per million.
    let cost = calculate_turn_cost_estimate_for_provider(ApiProvider::Openai, "gpt-5.5", &usage)
        .expect("direct OpenAI route is priced");
    let expected = 0.006 * 0.50 + 0.004 * 5.00 + 0.004 * 30.00;
    assert!(
        (cost.usd - expected).abs() < 1e-12,
        "expected {expected}, got {}",
        cost.usd
    );

    // The bug charged the 3_500 reasoning tokens a second time at the
    // output rate; assert the difference explicitly so a reintroduction is
    // unambiguous rather than a silent number change.
    let double_billed = expected + 0.0035 * 30.00;
    assert!((cost.usd - double_billed).abs() > 1e-6);
}

#[test]
fn responses_input_includes_user_role_tool_results() {
    let request = MessageRequest {
        model: "gpt-5.5".to_string(),
        messages: vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    // The reasoning item must pair with the tool call: a
                    // reasoning-capable model's bare function_call is
                    // rejected by the API.
                    codex_reasoning_block("gpt-5.5"),
                    ContentBlock::ToolUse {
                        id: "call_abc|fc_123".to_string(),
                        name: "checklist_write".to_string(),
                        input: json!({"items": []}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_abc|fc_123".to_string(),
                    content: "<6 items>".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ],
        max_tokens: 128,
        system: None,
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    };

    let input = convert_messages_to_responses_input(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );

    assert_eq!(input[0]["type"], "reasoning");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["call_id"], "call_abc");
    assert_eq!(input[1]["name"], "checklist_write");
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "call_abc");
    assert_eq!(input[2]["output"], "<6 items>");
}

#[test]
fn responses_include_and_store_stay_in_lockstep_with_the_capture_set() {
    // `store:false`, `include`, and encrypted-reasoning capture must all key
    // off the same route set (`responses_route_sends_encrypted_reasoning_include`): a route
    // that requests the include but cannot capture ships reasoning items it
    // never stores, and a route that captures without requesting the include
    // loses them. The DeepSeek-CN arm is spelled out because it is the
    // sibling route most easily forgotten when the set is edited.
    for (provider, captures) in [
        (ApiProvider::OpenaiCodex, true),
        (ApiProvider::OpencodeZen, true),
        (ApiProvider::Custom, true),
        (ApiProvider::Deepseek, false),
        (ApiProvider::DeepseekCN, false),
        (ApiProvider::Concentrate, false),
    ] {
        let request = minimal_responses_request();
        let body = build_responses_body_for_provider(
            &request,
            provider,
            provider.as_str(),
            "fp-lockstep-endpoint",
        );
        assert_eq!(
            body.get("include").is_some(),
            captures,
            "include lockstep failed for {provider:?}: {body}"
        );
        assert_eq!(
            body.get("store").is_some(),
            captures,
            "store lockstep failed for {provider:?}: {body}"
        );
        assert_eq!(
            responses_route_sends_encrypted_reasoning_include(provider),
            captures,
            "the capture predicate must agree with the wire for {provider:?}"
        );
    }
}

#[test]
fn concentrate_route_keeps_tool_chains() {
    // The Concentrate route never captures encrypted reasoning (no
    // `store:false`, no `include`), so nothing can ever satisfy the replay
    // check on it. Its tool chains must therefore bypass the chain-drop
    // gate: gating them erased every prior tool call and result from the
    // second turn onward, on a route that ships bare calls against
    // server-side state and worked.
    let request = MessageRequest {
        model: "deepseek-v4-pro".to_string(),
        messages: vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call_abc|fc_123".to_string(),
                    name: "checklist_write".to_string(),
                    input: json!({"items": []}),
                    caller: None,
                    thought_signature: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_abc|fc_123".to_string(),
                    content: "<6 items>".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ],
        max_tokens: 128,
        system: None,
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    };

    let input = convert_messages_to_responses_input(
        &request,
        ApiProvider::Concentrate,
        ApiProvider::Concentrate.as_str(),
        "fp-concentrate-endpoint",
    );
    let types: Vec<&str> = input
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec!["function_call", "function_call_output"],
        "Concentrate must keep its tool history: {types:?}"
    );
}

#[test]
fn custom_provider_replay_scopes_to_the_exact_identity() {
    // Encrypted reasoning captured by one custom Responses gateway must not
    // replay on another: the generic `custom` kind is shared by every
    // user-defined endpoint, so the endpoint-scoped tag plus the endpoint
    // fingerprint gate the pairing (a failover between gateways would
    // otherwise ship payloads the new gateway cannot decrypt — an
    // unretryable 400). This pins the chain-drop side of that gate: when no
    // state replays, the whole tool chain leaves the wire with it.
    const GATEWAY_A: &str = "custom/gateway-a";
    const GATEWAY_A_FP: &str = "fp-gateway-a-endpoint";
    let request_captured_on = |fingerprint: Option<&str>| MessageRequest {
        model: "gpt-5.5".to_string(),
        messages: vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: None,
                        state: Some(OpaqueReasoningState {
                            provider: GATEWAY_A.to_string(),
                            api: "openai-responses".to_string(),
                            model: "gpt-5.5".to_string(),
                            id: None,
                            encrypted_content: "enc_custom".to_string(),
                            endpoint: fingerprint.map(str::to_string),
                        }),
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_abc|fc_123".to_string(),
                        name: "checklist_write".to_string(),
                        input: json!({"items": []}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_abc|fc_123".to_string(),
                    content: "<6 items>".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ],
        max_tokens: 128,
        system: None,
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    };

    // Same gateway (tag and fingerprint): the chain replays intact.
    let same = convert_messages_to_responses_input(
        &request_captured_on(Some(GATEWAY_A_FP)),
        ApiProvider::Custom,
        GATEWAY_A,
        GATEWAY_A_FP,
    );
    let same_types: Vec<&str> = same
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(
        same_types,
        vec!["reasoning", "function_call", "function_call_output"],
        "same-identity custom gateway must replay the chain: {same_types:?}"
    );

    // A failover to a different endpoint under the same table (the URL was
    // re-pointed): the fingerprint mismatch drops the whole chain fail-closed
    // instead of shipping encrypted content the new endpoint cannot decrypt.
    let switched = convert_messages_to_responses_input(
        &request_captured_on(Some(GATEWAY_A_FP)),
        ApiProvider::Custom,
        GATEWAY_A,
        "fp-gateway-b-endpoint",
    );
    let switched_types: Vec<&str> = switched
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert!(
        !switched_types.contains(&"function_call") && !switched_types.contains(&"reasoning"),
        "cross-endpoint custom failover must not replay foreign encrypted content: {switched_types:?}"
    );
}

#[test]
fn responses_input_encodes_tool_call_names() {
    let request = MessageRequest {
        model: "gpt-5.5".to_string(),
        messages: vec![Message {
            role: Role::Assistant,
            content: vec![
                codex_reasoning_block("gpt-5.5"),
                ContentBlock::ToolUse {
                    id: "call_abc|fc_123".to_string(),
                    name: "web.run".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        }],
        max_tokens: 128,
        system: None,
        tools: None,
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    };

    let input = convert_messages_to_responses_input(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );

    assert_eq!(input[0]["type"], "reasoning");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["name"], to_api_tool_name("web.run"));
}

#[test]
fn responses_function_tool_sanitizes_root_composition_schema() {
    let tool = Tool {
        tool_type: None,
        name: "web.run".to_string(),
        description: "Apply patch".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string"},
                "replace": {"type": "array"},
                "changes": {"type": "array"}
            },
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["replace"]},
                {"required": ["changes"]}
            ]
        }),
        allowed_callers: None,
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    };

    let payload = tool_to_responses_function(&tool);
    let parameters = &payload["parameters"];

    assert_eq!(payload["name"], to_api_tool_name("web.run"));
    assert_eq!(parameters["type"], "object");
    assert!(parameters.get("oneOf").is_none());
    assert!(parameters.get("anyOf").is_none());
    assert!(parameters.get("allOf").is_none());
    assert!(parameters.get("enum").is_none());
    assert!(parameters.get("not").is_none());
    assert!(parameters["properties"].get("patch").is_some());
    assert!(parameters["properties"].get("replace").is_some());
    assert!(parameters["properties"].get("changes").is_some());
    assert_eq!(
        payload["description"],
        "Apply patch\n\nExactly one of these parameter groups must be provided: `changes` | `patch` | `replace`."
    );
    assert!(tool.input_schema.get("oneOf").is_some());
}

#[test]
fn responses_function_tool_trims_description_before_constraint_note() {
    let tool = Tool {
        tool_type: None,
        name: "apply_patch".to_string(),
        description: "Apply patch\n".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string"},
                "replace": {"type": "array"},
                "changes": {"type": "array"}
            },
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["replace"]},
                {"required": ["changes"]}
            ]
        }),
        allowed_callers: None,
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    };

    let payload = tool_to_responses_function(&tool);

    assert_eq!(
        payload["description"],
        "Apply patch\n\nExactly one of these parameter groups must be provided: `changes` | `patch` | `replace`."
    );
}

#[test]
fn responses_function_tool_leaves_description_unchanged_without_constraint_note() {
    let tool = Tool {
        tool_type: None,
        name: "lookup".to_string(),
        description: "Lookup".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"}
            }
        }),
        allowed_callers: None,
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    };

    let payload = tool_to_responses_function(&tool);

    assert_eq!(payload["description"], "Lookup");
}

/// The Responses API projection of [`ContentBlock::ImageUrl`].
///
/// Responses is the odd one out: the image part carries `image_url` as a bare
/// string rather than the nested object Chat Completions uses. Getting that
/// wrong produces a schema error from OpenAI rather than anything that names
/// the image, so it is worth pinning explicitly.
#[test]
fn user_image_becomes_an_input_image_item() {
    const DATA_URL: &str = "data:image/png;base64,QUJD";

    let mut request = minimal_responses_request();
    request.messages[0].content.push(ContentBlock::ImageUrl {
        image_url: crate::models::ImageUrlContent {
            url: DATA_URL.to_string(),
        },
    });

    let items = convert_messages_to_responses_input(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );

    let user = items
        .iter()
        .find(|item| item["role"] == "user")
        .expect("a user item");
    let content = user["content"].as_array().expect("content items");

    let image = content
        .iter()
        .find(|part| part["type"] == "input_image")
        .expect("an input_image part");
    assert_eq!(
        image["image_url"], DATA_URL,
        "Responses takes image_url as a bare string, not a nested object: {image}"
    );

    assert!(
        content.iter().any(|part| part["type"] == "input_text"),
        "the accompanying question must survive: {user}"
    );
}

#[test]
fn tool_result_image_becomes_native_function_output_content() {
    let mut request = minimal_responses_request();
    request.messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                codex_reasoning_block("gpt-5.5"),
                ContentBlock::ToolUse {
                    id: "call_image_1".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({"path": "shot.png"}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_image_1".to_string(),
                content: "screenshot captured".to_string(),
                is_error: Some(false),
                content_blocks: Some(vec![
                    serde_json::json!({
                        "type": "image",
                        "mime_type": "image/png",
                        "data": "QUJD",
                    }),
                    serde_json::json!({
                        "type": "image",
                        "mime_type": "image/png",
                        "data": "REVG",
                        "artifact_path": "/fixture/local-only.png",
                    }),
                ]),
            }],
        },
    ];

    let items = convert_messages_to_responses_input(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );
    let output = items
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("function output");
    let content = output["output"].as_array().expect("rich output array");

    assert_eq!(
        content[0],
        serde_json::json!({
            "type": "input_text",
            "text": "screenshot captured",
        })
    );
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[1]["image_url"], "data:image/png;base64,QUJD");
    assert_eq!(content[2]["image_url"], "data:image/png;base64,REVG");
    assert!(
        !serde_json::to_string(&items)
            .unwrap()
            .contains("local-only.png")
    );
}

/// A `system`-role history message — the shape a compaction summary, a branch
/// summary, or an imported journal `system` entry takes once it reaches
/// `MessageRequest::messages` — must survive the Responses conversion. The
/// Chat Completions adapter already keeps it
/// (`request_builder_preserves_internal_system_messages`); dropping it here
/// silently deletes the only record of everything the compaction replaced.
#[test]
fn responses_input_keeps_system_role_history_messages() {
    let mut request = minimal_responses_request();
    request.messages.insert(
        0,
        Message {
            role: Role::System,
            content: vec![ContentBlock::Text {
                text: "[compaction summary] the user is porting the parser".to_string(),
                cache_control: None,
            }],
        },
    );

    let items = convert_messages_to_responses_input(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    );

    let system = items
        .iter()
        .find(|item| item["role"] == "system")
        .expect("system-role history message survives conversion");
    assert_eq!(system["type"], "message");
    assert_eq!(
        system["content"][0],
        serde_json::json!({
            "type": "input_text",
            "text": "[compaction summary] the user is porting the parser",
        })
    );
}

/// A `wire = "responses"` Custom table captures encrypted reasoning exactly
/// like the Codex backend: the stream yields an opaque reasoning-state delta
/// tagged with the client's provider tag, so the replay gate
/// (`state.provider == reasoning_provider_tag()`) matches on the next turn
/// (Pinvou PR #625).
#[tokio::test]
async fn forkguard_custom_responses_stream_captures_encrypted_reasoning_as_opaque_state() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_custom\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_custom\",\"summary\":[],\"encrypted_content\":\"enc_custom_state\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("responses"),
            &format!("{}/v1", server.uri()),
            "custom-responses-key",
            "gpt-6-sol",
        );
        DeepSeekClient::new(&config).expect("Custom responses client should resolve")
        // `DeepSeekClient::new` reads the table's `wire` dialect
        // (`provider_wire_format_for_config`), so this ambient client speaks
        // Responses; after the runtime-route fix the per-turn
        // `from_candidate` client carries the same wire.
    };
    assert_eq!(client.wire_format, WireFormat::Responses);
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();
    let mut captured = None;
    while let Some(event) = stream.next().await {
        if let StreamEvent::ContentBlockDelta {
            delta: Delta::ReasoningStateDelta { state },
            ..
        } = event.unwrap()
        {
            captured = Some(state);
        }
    }

    let state = captured.expect("encrypted reasoning state delta on the Custom route");
    assert_eq!(
        state.provider, "custom/pinvou_responses",
        "the tag must carry the minting table, not the shared `custom` slug"
    );
    assert_eq!(state.api, "openai-responses");
    assert_eq!(state.id.as_deref(), Some("rs_custom"));
    assert_eq!(state.encrypted_content, "enc_custom_state");
    assert_eq!(
        state.model, "gpt-5.5",
        "the captured wire model is the replay gate's other key"
    );
    assert!(
        client
            .reasoning_scope
            .as_ref()
            .unwrap()
            .verifies_item(&state),
        "the captured state is bound to the minting table's endpoint"
    );
}

/// A Chat-wire Custom table must not capture encrypted reasoning even if a
/// Responses-shaped stream reaches `handle_responses_stream`: the capture
/// gate keys on the transport's wire, not just on the stream's event shape.
#[tokio::test]
async fn forkguard_custom_chat_stream_does_not_capture_encrypted_reasoning() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_chat\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_chat\",\"summary\":[],\"encrypted_content\":\"enc_chat_state\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        // No `wire`: the legacy table default is the Chat transport.
        let config = crate::test_support::custom_named_table_config(
            "pinvou_chat_table",
            None,
            &format!("{}/v1", server.uri()),
            "custom-chat-key",
            "vendor-model",
        );
        DeepSeekClient::new(&config).expect("Custom chat client should resolve")
    };
    assert_eq!(client.wire_format, WireFormat::ChatCompletions);
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("request prepares"),
        )
        .await
        .unwrap();
    let mut captured = None;
    let mut blocks_closed = 0;
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            StreamEvent::ContentBlockDelta {
                delta: Delta::ReasoningStateDelta { state },
                ..
            } => captured = Some(state),
            StreamEvent::ContentBlockStop { .. } => blocks_closed += 1,
            _ => {}
        }
    }
    assert!(
        captured.is_none(),
        "a Chat-wire Custom table must not mint opaque reasoning state: {captured:?}"
    );
    // The fixture carries exactly one reasoning item whose done event closes
    // its block. Asserting the close proves the stream actually flowed
    // through the parser, so the empty capture above is the transport-wire
    // gate's doing — not a dead stream passing the test vacuously.
    assert_eq!(blocks_closed, 1, "the reasoning block must still close");
}

/// A reasoning item without (or with an empty) `encrypted_content` must not
/// be captured — replaying an empty blob would poison every later turn —
/// but the stream itself keeps flowing and closes the block.
#[tokio::test]
async fn forkguard_custom_responses_capture_tolerates_missing_or_empty_encrypted_content() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_missing\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_missing\",\"summary\":[]}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_empty\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_empty\",\"summary\":[],\"encrypted_content\":\"\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("responses"),
            &format!("{}/v1", server.uri()),
            "custom-responses-key",
            "gpt-6-sol",
        );
        DeepSeekClient::new(&config).expect("Custom responses client should resolve")
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .unwrap();
    let mut captured = None;
    let mut blocks_closed = 0;
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            StreamEvent::ContentBlockDelta {
                delta: Delta::ReasoningStateDelta { state },
                ..
            } => captured = Some(state),
            StreamEvent::ContentBlockStop { .. } => blocks_closed += 1,
            _ => {}
        }
    }
    assert!(
        captured.is_none(),
        "missing or empty encrypted_content must not be captured: {captured:?}"
    );
    assert_eq!(blocks_closed, 2, "both reasoning blocks still close");
}

/// The replay gate matches Custom-tagged reasoning state by endpoint-scoped
/// provider tag, endpoint fingerprint, and exact model: an exact
/// table+endpoint+model match replays the encrypted item, while a model
/// switch, a different table, a different provider, or an edited `base_url`
/// must not — table A's encrypted reasoning never rides to table B or to
/// whatever endpoint table A later points at. A pre-fingerprint state (no
/// endpoint field) carries no proof of origin, so on a Custom tag it fails
/// closed too: it must not ride a table's wire even at the table's current
/// URL, because the URL may not be the one that minted it. (Built-in tags
/// take the narrower official-endpoint rule, pinned by the two
/// legacy-state tests further down.)
#[test]
fn forkguard_custom_responses_replays_only_exact_model_opaque_reasoning_state() {
    const SENTINEL: &str = "readable private reasoning must not be replayed";
    const MINTING_TABLE: &str = "custom/pinvou_responses";
    const MINTING_ENDPOINT_FP: &str = "fp-pinvou-responses-endpoint";
    let state = OpaqueReasoningState {
        provider: MINTING_TABLE.to_string(),
        api: "openai-responses".to_string(),
        model: "gpt-6-sol".to_string(),
        id: Some("rs_custom".to_string()),
        encrypted_content: "enc_custom_payload".to_string(),
        endpoint: Some(MINTING_ENDPOINT_FP.to_string()),
    };
    let mut request = minimal_responses_request();
    request.model = "gpt-6-sol".to_string();
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: SENTINEL.to_string(),
                    signature: None,
                    state: Some(state),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message
                // so the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "Done.".to_string(),
                    cache_control: None,
                },
            ],
        },
    );

    let exact = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        MINTING_TABLE,
        MINTING_ENDPOINT_FP,
    );
    let exact_wire = exact.to_string();
    assert!(!exact_wire.contains(SENTINEL), "{exact}");
    assert_eq!(exact.pointer("/input/0/type"), Some(&json!("reasoning")));
    assert_eq!(exact.pointer("/input/0/id"), Some(&json!("rs_custom")));
    assert_eq!(exact.pointer("/input/0/summary"), Some(&json!([])));
    assert_eq!(
        exact.pointer("/input/0/encrypted_content"),
        Some(&json!("enc_custom_payload"))
    );

    // Same table and model, but the table's base_url was edited: the tag
    // alone pins the table NAME, so the endpoint fingerprint must stop the
    // old endpoint's opaque blobs from riding to the new one.
    let switched_endpoint = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        MINTING_TABLE,
        "fp-new-endpoint-after-base-url-edit",
    );
    assert!(
        !switched_endpoint.to_string().contains("enc_custom_payload"),
        "state must not replay onto a re-pointed endpoint: {switched_endpoint}"
    );
    assert!(
        switched_endpoint
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{switched_endpoint}"
    );

    // States minted before endpoint fingerprints existed carry none and fail
    // closed on Custom: with no proof of which endpoint minted the blob, a
    // stable table tag proves nothing about the URL behind it, so the blob
    // must not ride the wire even at the table's current URL. The state
    // stays in history and is dropped on every turn until compaction gives
    // the session a clean slate; fresh captures carry fingerprints and
    // replay resumes from the next captured turn.
    request.messages[0].content = vec![ContentBlock::Thinking {
        thinking: SENTINEL.to_string(),
        signature: None,
        state: Some(OpaqueReasoningState {
            provider: MINTING_TABLE.to_string(),
            api: "openai-responses".to_string(),
            model: "gpt-6-sol".to_string(),
            id: Some("rs_legacy".to_string()),
            encrypted_content: "enc_legacy_payload".to_string(),
            endpoint: None,
        }),
        redacted_data: None,
        reasoning_details: None,
    }];
    let legacy_state = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        MINTING_TABLE,
        MINTING_ENDPOINT_FP,
    );
    let legacy_wire = legacy_state.to_string();
    assert!(!legacy_wire.contains(SENTINEL), "{legacy_state}");
    assert!(
        !legacy_wire.contains("enc_legacy_payload"),
        "fingerprint-less Custom state must fail closed, not replay: {legacy_state}"
    );
    assert!(
        legacy_state
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{legacy_state}"
    );

    // The legacy-root custom table (identity "custom", tag "custom") is
    // endpoint-scoped Custom identity too and fails closed the same way.
    request.messages[0].content = vec![ContentBlock::Thinking {
        thinking: SENTINEL.to_string(),
        signature: None,
        state: Some(OpaqueReasoningState {
            provider: "custom".to_string(),
            api: "openai-responses".to_string(),
            model: "gpt-6-sol".to_string(),
            id: Some("rs_legacy_root".to_string()),
            encrypted_content: "enc_legacy_root_payload".to_string(),
            endpoint: None,
        }),
        redacted_data: None,
        reasoning_details: None,
    }];
    let legacy_root = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        "custom",
        MINTING_ENDPOINT_FP,
    );
    assert!(
        !legacy_root.to_string().contains("enc_legacy_root_payload"),
        "fingerprint-less legacy-root Custom state must fail closed: {legacy_root}"
    );

    // Same model on a DIFFERENT named table: the shared `custom` slug must
    // not match, so table A's opaque state never rides table B's wire.
    request.messages[0].content = vec![ContentBlock::Thinking {
        thinking: SENTINEL.to_string(),
        signature: None,
        state: Some(OpaqueReasoningState {
            provider: MINTING_TABLE.to_string(),
            api: "openai-responses".to_string(),
            model: "gpt-6-sol".to_string(),
            id: Some("rs_custom".to_string()),
            encrypted_content: "enc_custom_payload".to_string(),
            endpoint: Some(MINTING_ENDPOINT_FP.to_string()),
        }),
        redacted_data: None,
        reasoning_details: None,
    }];
    let switched_table = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        "custom/other_relay",
        MINTING_ENDPOINT_FP,
    );
    let switched_table_wire = switched_table.to_string();
    assert!(!switched_table_wire.contains(SENTINEL));
    assert!(
        !switched_table_wire.contains("enc_custom_payload")
            && !switched_table_wire.contains("enc_legacy_payload"),
        "cross-table replay must drop the foreign encrypted item: {switched_table}"
    );
    assert!(
        switched_table
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{switched_table}"
    );

    // State minted by a DIFFERENT provider (Codex) must not replay on a
    // Custom route even with the same model and api shape: the tag is exact.
    request.messages[0].content = vec![ContentBlock::Thinking {
        thinking: SENTINEL.to_string(),
        signature: None,
        state: Some(OpaqueReasoningState {
            provider: ApiProvider::OpenaiCodex.as_str().to_string(),
            api: "openai-responses".to_string(),
            model: "gpt-6-sol".to_string(),
            id: Some("rs_codex".to_string()),
            encrypted_content: "enc_codex_payload".to_string(),
            endpoint: Some(MINTING_ENDPOINT_FP.to_string()),
        }),
        redacted_data: None,
        reasoning_details: None,
    }];
    let codex_state_on_custom = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        MINTING_TABLE,
        MINTING_ENDPOINT_FP,
    );
    let codex_state_wire = codex_state_on_custom.to_string();
    assert!(!codex_state_wire.contains(SENTINEL));
    assert!(
        !codex_state_wire.contains("enc_codex_payload"),
        "foreign-provider state must not replay onto a Custom route: {codex_state_on_custom}"
    );

    request.model = "gpt-6-luna".to_string();
    let switched_model = build_responses_body_for_provider(
        &request,
        ApiProvider::Custom,
        MINTING_TABLE,
        MINTING_ENDPOINT_FP,
    );
    assert!(!switched_model.to_string().contains(SENTINEL));
    assert!(
        switched_model
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{switched_model}"
    );
}

/// An official endpoint still needs an authorization binding.
#[test]
fn forkguard_fixed_endpoint_legacy_state_without_scope_fails_closed() {
    const SENTINEL: &str = "readable private reasoning must not be replayed";
    const ENDPOINT_FP: &str = "fp-codex-endpoint";
    let mut request = minimal_responses_request();
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: SENTINEL.to_string(),
                    signature: None,
                    state: Some(OpaqueReasoningState {
                        provider: ApiProvider::OpenaiCodex.as_str().to_string(),
                        api: "openai-responses".to_string(),
                        model: request.model.clone(),
                        id: Some("rs_legacy_codex".to_string()),
                        encrypted_content: "enc_legacy_codex_payload".to_string(),
                        endpoint: None,
                    }),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message
                // so the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "Done.".to_string(),
                    cache_control: None,
                },
            ],
        },
    );
    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        ENDPOINT_FP,
    );
    assert!(!body.to_string().contains("enc_legacy_codex_payload"));
    assert!(!body.to_string().contains(SENTINEL));
    assert!(body.to_string().contains("Done."));
}

/// The previous URL-only format cannot establish the authorization binding.
#[tokio::test]
async fn forkguard_builtin_legacy_url_only_fingerprint_fails_closed() {
    const SENTINEL: &str = "readable private reasoning must not be replayed";
    let server = MockServer::start().await;
    let url = "https://chatgpt.com/backend-api";
    let mut config = test_codex_config(&server);
    config.providers.as_mut().unwrap().openai_codex.base_url = Some(url.to_owned());
    let _guard = crate::test_support::lock_test_env();
    let _token = crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
    let client = DeepSeekClient::new(&config).unwrap();
    assert!(client.reasoning_scope.is_some());
    let mut request = minimal_responses_request();
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: SENTINEL.to_string(),
                    signature: None,
                    state: Some(OpaqueReasoningState {
                        provider: ApiProvider::OpenaiCodex.as_str().to_string(),
                        api: "openai-responses".to_string(),
                        model: request.model.clone(),
                        id: Some("rs_legacy_codex".to_string()),
                        encrypted_content: "enc_legacy_codex_payload".to_string(),
                        endpoint: Some(codewhale_config::catalog::base_url_fingerprint(
                            &client.base_url,
                        )),
                    }),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message
                // so the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "Done.".to_string(),
                    cache_control: None,
                },
            ],
        },
    );
    let body = client
        .prepare_outbound_request(request.clone(), true)
        .unwrap()
        .body;
    assert!(
        !body.to_string().contains("enc_legacy_codex_payload"),
        "a URL-only fingerprint cannot authorize replay: {body}"
    );
    assert!(
        body.get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{body}"
    );

    let ContentBlock::Thinking {
        state: Some(state), ..
    } = &mut request.messages[0].content[0]
    else {
        panic!("fixture must have a reasoning item");
    };
    let scope = client.reasoning_scope.as_ref().expect("test replay scope");
    state.endpoint = scope.sign_item(state);
    let signed = client
        .prepare_outbound_request(request.clone(), true)
        .unwrap();
    assert!(signed.body.to_string().contains("enc_legacy_codex_payload"));

    let ContentBlock::Thinking {
        state: Some(state), ..
    } = &mut request.messages[0].content[0]
    else {
        panic!("fixture must have a reasoning item");
    };
    state.encrypted_content.push('x');
    let edited = client.prepare_outbound_request(request, true).unwrap();
    assert!(
        edited.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "reasoning"),
        "edited saved items must not participate in replay"
    );
}

/// Replay rides the same predicate that sends the `include`: Concentrate's
/// body deliberately omits `include: ["reasoning.encrypted_content"]`
/// (documented fields only), so even a Concentrate-tagged encrypted state
/// that matches tag, api, model, and endpoint must not be attached — the
/// replay gate cannot drift from the include gate. Deleting the predicate
/// half of the gate fails exactly this pin.
#[test]
fn forkguard_replay_never_rides_a_route_that_omits_the_include() {
    const SENTINEL: &str = "readable private reasoning must not be replayed";
    let state = OpaqueReasoningState {
        provider: ApiProvider::Concentrate.as_str().to_string(),
        api: "openai-responses".to_string(),
        model: "gpt-5.5".to_string(),
        id: Some("rs_concentrate".to_string()),
        encrypted_content: "enc_concentrate_payload".to_string(),
        endpoint: Some("fp-concentrate-endpoint".to_string()),
    };
    let mut request = minimal_responses_request();
    request.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: SENTINEL.to_string(),
                    signature: None,
                    state: Some(state),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message
                // so the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "Done.".to_string(),
                    cache_control: None,
                },
            ],
        },
    );
    let body = build_responses_body_for_provider(
        &request,
        ApiProvider::Concentrate,
        ApiProvider::Concentrate.as_str(),
        "fp-concentrate-endpoint",
    );
    assert!(
        !body.to_string().contains("enc_concentrate_payload"),
        "a route that omits the include must not receive an encrypted replay item: {body}"
    );
    assert!(
        body.get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{body}"
    );
}

/// Capture and replay must agree through the real per-turn client: the state
/// captured off turn 1's stream, placed back into history the way the turn
/// loop commits it (a Thinking block ahead of any tool call), reaches turn
/// 2's prepared request body as the paired reasoning item. The pure replay
/// test above pins the gate in isolation; this pins the seam where the
/// capture side's tag and endpoint fingerprint must equal the replay side's.
#[tokio::test]
async fn forkguard_custom_responses_captured_state_replays_on_the_next_turn() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_custom\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_custom\",\"summary\":[],\"encrypted_content\":\"enc_custom_state\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&server)
        .await;

    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "pinvou_responses",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "custom-responses-key",
        "gpt-6-sol",
    );
    let route = crate::route_runtime::resolve_runtime_route(
        &config,
        ApiProvider::Custom,
        Some("gpt-6-sol"),
    )
    .expect("named table resolves");
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate)
        .expect("per-turn client builds");

    let mut first = minimal_responses_request();
    first.model = "gpt-6-sol".to_string();
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(first, true)
                .expect("first request prepares"),
        )
        .await
        .unwrap();
    let mut captured = None;
    while let Some(event) = stream.next().await {
        if let StreamEvent::ContentBlockDelta {
            delta: Delta::ReasoningStateDelta { state },
            ..
        } = event.expect("first-turn stream event")
        {
            captured = Some(state);
        }
    }
    let state = captured.expect("state captured on turn 1");
    assert_eq!(state.provider, "custom/pinvou_responses");
    assert_eq!(state.encrypted_content, "enc_custom_state");

    // Turn loop placement: the Thinking block (state included) precedes any
    // tool call in the committed history.
    let mut follow_up = minimal_responses_request();
    follow_up.model = "gpt-6-sol".to_string();
    follow_up.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                    state: Some(state),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message
                // so the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "Done.".to_string(),
                    cache_control: None,
                },
            ],
        },
    );
    let prepared = client
        .prepare_outbound_request(follow_up.clone(), true)
        .expect("second request prepares");
    let second = &prepared.body;
    assert_eq!(
        second.pointer("/input/0/type"),
        Some(&serde_json::json!("reasoning")),
        "the reasoning item must lead the replayed input: {second}"
    );
    assert_eq!(
        second.pointer("/input/0/encrypted_content"),
        Some(&serde_json::json!("enc_custom_state")),
        "turn 2's wire carries the state captured on turn 1: {second}"
    );
    assert_eq!(
        second.pointer("/input/0/id"),
        Some(&serde_json::json!("rs_custom"))
    );

    let original_url = format!("{}/v1", server.uri());
    for (url, key) in [
        (
            format!("{original_url}?tenant=fixture-b"),
            "custom-responses-key",
        ),
        (original_url, "replacement-fixture-key"),
    ] {
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("responses"),
            &url,
            key,
            "gpt-6-sol",
        );
        let route = crate::route_runtime::resolve_runtime_route(
            &config,
            ApiProvider::Custom,
            Some("gpt-6-sol"),
        )
        .expect("same table resolves with updated authorization context");
        let changed = DeepSeekClient::from_candidate(&route.config, &route.candidate)
            .expect("new scoped client builds");
        let prepared = changed
            .prepare_outbound_request(follow_up.clone(), true)
            .unwrap();
        let body = prepared.body.to_string();
        assert!(
            !body.contains("enc_custom_state"),
            "opaque reasoning crossed its route binding"
        );
        assert!(
            body.contains("Done."),
            "plain conversation history remains usable"
        );
    }

    #[derive(Debug)]
    struct HostPolicy(Option<&'static [u8]>);

    impl crate::config::ModelHttpPolicy for HostPolicy {
        fn configure(
            &self,
            builder: reqwest::ClientBuilder,
            _base_url: &str,
        ) -> anyhow::Result<reqwest::ClientBuilder> {
            Ok(
                builder.default_headers(reqwest::header::HeaderMap::from_iter([(
                    reqwest::header::AUTHORIZATION,
                    reqwest::header::HeaderValue::from_static("Bearer host-fixture"),
                )])),
            )
        }

        fn responses_replay_scope(&self, _base_url: &str) -> Option<Vec<u8>> {
            self.0.map(<[u8]>::to_vec)
        }
    }
    let mut host_config = config;
    host_config.model_http_policy = Some(Arc::new(HostPolicy(None)));
    let host_route = crate::route_runtime::resolve_runtime_route(
        &host_config,
        ApiProvider::Custom,
        Some("gpt-6-sol"),
    )
    .unwrap();
    let host = DeepSeekClient::from_candidate(&host_route.config, &host_route.candidate).unwrap();
    assert!(host.reasoning_endpoint_fingerprint().is_none());
    let prepared = host
        .prepare_outbound_request(follow_up.clone(), true)
        .unwrap();
    assert!(!prepared.body.to_string().contains("enc_custom_state"));

    server.verify().await;
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer host-fixture",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let scoped_host = |proof| {
        let mut config = host_config.clone();
        config.model_http_policy = Some(Arc::new(HostPolicy(Some(proof))));
        let route = crate::route_runtime::resolve_runtime_route(
            &config,
            ApiProvider::Custom,
            Some("gpt-6-sol"),
        )
        .unwrap();
        DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap()
    };
    let host = scoped_host(b"host-tenant-a");
    let mut first = minimal_responses_request();
    first.model = "gpt-6-sol".to_owned();
    let first = host.prepare_outbound_request(first, true).unwrap();
    let mut stream = host.handle_responses_stream(&first).await.unwrap();
    let mut host_state = None;
    while let Some(event) = stream.next().await {
        if let StreamEvent::ContentBlockDelta {
            delta: Delta::ReasoningStateDelta { state },
            ..
        } = event.unwrap()
        {
            host_state = Some(state);
        }
    }
    assert!(host_state.is_some());
    let ContentBlock::Thinking { state, .. } = &mut follow_up.messages[0].content[0] else {
        panic!("expected captured state in the test request");
    };
    *state = host_state;
    for (proof, expected_replay) in [
        (b"host-tenant-a".as_slice(), true),
        (b"host-tenant-b".as_slice(), false),
    ] {
        let prepared = scoped_host(proof)
            .prepare_outbound_request(follow_up.clone(), true)
            .unwrap();
        assert_eq!(
            prepared.body.to_string().contains("enc_custom_state"),
            expected_replay
        );
    }
}

#[tokio::test]
async fn responses_rejects_a_tool_before_exposing_it_without_continuation_proof() {
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"read_file\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&server)
        .await;
    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "tool_continuation",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let mut request = minimal_responses_request();
    request.model = "gpt-5.5".to_owned();
    let request = client.prepare_outbound_request(request, true).unwrap();
    let mut stream = client.handle_responses_stream(&request).await.unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(StreamEvent::MessageStart { .. }))
    ));
    let error = stream.next().await.unwrap().unwrap_err();
    assert!(error.to_string().contains("Tool call skipped"));
    let error = error.downcast_ref::<ErrorEnvelope>().unwrap();
    assert_eq!(error.category, ErrorCategory::Tool);
    assert_eq!(error.code, "responses_tool_continuation_unverified");
    assert!(!error.recoverable);
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn responses_validates_scoped_alias_tool_batches() {
    let _env_lock = crate::test_support::lock_test_env();
    let tool = json!({
        "type": "function_call", "id": "fc_fixture", "call_id": "call_fixture",
        "name": "fixture_tool", "status": "completed", "arguments": "{}",
    });
    let preamble = json!({
        "type": "message", "id": "msg_fixture", "role": "assistant",
        "content": [{"type": "output_text", "text": "Checking the request."}],
    });
    for (
        resolved_model,
        requested_effort,
        output_tokens,
        reasoning_tokens,
        duplicate_item,
        terminal_only,
        includes_text,
        corrupt_frame,
        should_refuse,
    ) in [
        (
            "gateway-app",
            None,
            5,
            Some(0),
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "gateway-app",
            None,
            5,
            Some(0),
            false,
            false,
            true,
            false,
            false,
        ),
        (
            "gpt-4.1",
            Some("high"),
            5,
            Some(0),
            false,
            false,
            true,
            false,
            false,
        ),
        (
            "gpt-4.1",
            Some("xhigh"),
            5,
            None,
            false,
            false,
            true,
            false,
            true,
        ),
        (
            "gpt-4.1",
            Some("high"),
            5,
            Some(3),
            false,
            false,
            true,
            false,
            true,
        ),
        (
            "gateway-app",
            None,
            5,
            Some(3),
            false,
            false,
            true,
            false,
            true,
        ),
        (
            "gateway-app",
            None,
            0,
            Some(3),
            false,
            false,
            false,
            false,
            true,
        ),
        (
            "gpt-5.5",
            None,
            5,
            Some(0),
            false,
            false,
            false,
            false,
            true,
        ),
        (
            "gateway-app",
            None,
            5,
            Some(0),
            true,
            false,
            false,
            false,
            true,
        ),
        (
            "gateway-app",
            None,
            5,
            Some(0),
            false,
            true,
            false,
            false,
            true,
        ),
        (
            "gateway-app",
            None,
            5,
            Some(0),
            false,
            false,
            true,
            true,
            true,
        ),
    ] {
        let server = MockServer::start().await;
        let mut output = vec![tool.clone()];
        if includes_text {
            output.insert(0, preamble.clone());
        }
        if duplicate_item {
            let mut repeated = tool.clone();
            repeated["call_id"] = json!("second_call");
            output.push(repeated);
        }
        let mut events = Vec::new();
        if !terminal_only {
            for item in &output {
                events.push(json!({"type": "response.output_item.added", "item": item}));
                if item["type"] == "message" {
                    events.push(json!({
                        "type": "response.output_text.delta", "delta": "Checking the request."
                    }));
                }
                events.push(json!({"type": "response.output_item.done", "item": item}));
            }
        }
        events.push(json!({"type": "response.completed", "response": {
            "status": "completed", "output": output, "model": resolved_model,
            "usage": { "output_tokens": output_tokens, "output_tokens_details": { "reasoning_tokens": reasoning_tokens } },
        }}));
        let mut sse = String::new();
        for (index, event) in events.iter().enumerate() {
            if corrupt_frame && index == 0 {
                sse.push_str("event: response.output_item.done\n");
            }
            sse.push_str(&format!("data: {event}\n\n"));
        }
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;
        let config = crate::test_support::custom_named_table_config(
            "alias_continuation",
            Some("responses"),
            &format!("{}/v1", server.uri()),
            "fixture-key",
            "gateway-app",
        );
        let route = crate::route_runtime::resolve_runtime_route(
            &config,
            ApiProvider::Custom,
            Some("gateway-app"),
        )
        .unwrap();
        let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
        assert!(client.reasoning_scope.is_some());
        let mut request = minimal_responses_request();
        request.model = "gateway-app".to_owned();
        request.reasoning_effort = requested_effort.map(str::to_owned);
        let request = client.prepare_outbound_request(request, true).unwrap();
        assert_eq!(
            request
                .body
                .pointer("/reasoning/effort")
                .and_then(Value::as_str),
            requested_effort,
        );
        let response = client.handle_responses_message(&request).await;
        if should_refuse {
            let error = response.unwrap_err().downcast::<ErrorEnvelope>().unwrap();
            assert_eq!(error.code, "responses_tool_continuation_unverified");
        } else {
            let response = response.unwrap();
            assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
            if includes_text {
                let saved = Message {
                    role: Role::Assistant,
                    content: response.content,
                };
                let saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
                let result = serde_json::from_value(json!({
                    "role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_fixture|fc_fixture", "content": "done"}
                    ],
                }))
                .unwrap();
                let mut follow_up = minimal_responses_request();
                follow_up.model = "gateway-app".to_owned();
                follow_up.messages.extend([saved, result]);
                let replay = client.prepare_outbound_request(follow_up, true).unwrap();
                let items = replay.body["input"].as_array().unwrap();
                let [message, tool_call, output] = &items[items.len() - 3..] else {
                    panic!("expected assistant message, tool call and output");
                };
                assert_eq!(message["content"][0]["text"], "Checking the request.");
                assert_eq!(tool_call["type"], "function_call");
                assert_eq!(tool_call["call_id"], "call_fixture");
                assert_eq!(
                    *output,
                    json!({"type": "function_call_output", "call_id": "call_fixture", "output": "done"})
                );
                assert_eq!(replay.extra_mixed_replay_tokens, 0);
            }
        }
    }
}

#[tokio::test]
async fn concentrate_responses_accepts_native_tools_without_an_opaque_replay_witness() {
    let server = MockServer::start().await;
    let item = json!({
        "type":"function_call", "id":"fc_concentrate", "call_id":"call_concentrate",
        "name":"read_file", "status":"completed", "arguments":"{\"path\":\"fixture.txt\"}",
    });
    let body = [
        json!({"type":"response.output_item.added","output_index":0,"item":item}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,
            "item_id":"fc_concentrate","delta":item["arguments"]}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
    ]
    .into_iter()
    .map(|event| format!("data: {event}\n\n"))
    .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let _env_lock = crate::test_support::lock_test_env();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = Config {
        provider: Some("concentrate".into()),
        providers: Some(ProvidersConfig {
            concentrate: ProviderConfig {
                api_key: Some("fixture".into()),
                base_url: Some(format!("{}/v1", server.uri())),
                model: Some("openai/gpt-5.6-sol".into()),
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let client = DeepSeekClient::new(&config).unwrap();
    let mut request = minimal_responses_request();
    request.model = "openai/gpt-5.6-sol".into();
    let prepared = client.prepare_outbound_request(request, true).unwrap();
    assert_eq!(
        prepared.dialect,
        crate::client::prepared::WireDialect::OpenAiResponses
    );
    assert!(prepared.body.get("include").is_none());
    let response = client.handle_responses_message(&prepared).await.unwrap();
    assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
    assert!(matches!(response.content.as_slice(),
        [ContentBlock::ToolUse { id, name, input, .. }]
        if id == "call_concentrate|fc_concentrate" && name == "read_file" && input == &json!({"path":"fixture.txt"})
    ));
}

#[tokio::test]
async fn responses_exposes_a_native_tool_after_its_replayable_response_completes() {
    const TOOL_NAME: &str = "mcp__fixture_literal-x00002E";
    const WIRE_NAME: &str = "mcp__fixture_literal--x00002E";
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_fixture\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_fixture\",\"encrypted_content\":\"fixture_reasoning\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"mcp__fixture_literal--x00002E\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"mcp__fixture_literal--x00002E\",\"status\":\"completed\",\"arguments\":\"{\\\"value\\\":42}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
        "{\"id\":\"rs_fixture\",\"encrypted_content\":\"fixture_reasoning\",\"type\":\"reasoning\"},",
        "{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"mcp__fixture_literal--x00002E\",\"status\":\"completed\",\"arguments\":\"{\\\"value\\\":42}\"}",
        "]}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&server)
        .await;
    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "tool_continuation",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let mut request = minimal_responses_request();
    request.model = "gpt-5.5".to_owned();
    request.tools = Some(vec![Tool {
        tool_type: None,
        name: crate::mcp::McpPool::mcp_model_tool_name("_fixture", "literal-x00002E"),
        description: "Return a fixture value.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": { "value": { "type": "integer" } },
            "required": ["value"],
        }),
        allowed_callers: None,
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    }]);
    let prepared = client
        .prepare_outbound_request(request.clone(), true)
        .unwrap();
    assert_eq!(prepared.body["tools"][0]["name"], WIRE_NAME);
    let response = client.handle_responses_message(&prepared).await.unwrap();
    assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
    assert!(matches!(
        response.content.as_slice(),
        [ContentBlock::Thinking { state: Some(_), .. }, ContentBlock::ToolUse { id, name, input, .. }]
        if id == "call_fixture|fc_fixture" && name == TOOL_NAME && input == &json!({"value": 42})
    ));
    request.messages.extend([
        Message {
            role: Role::Assistant,
            content: response.content,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_fixture|fc_fixture".to_owned(),
                content: "tool receipt".to_owned(),
                is_error: None,
                content_blocks: None,
            }],
        },
    ]);
    let prepared = client.prepare_outbound_request(request, true).unwrap();
    let input = prepared.body["input"].as_array().unwrap();
    assert!(input.windows(3).any(|chain| chain[0]["id"] == "rs_fixture"
        && chain[1]["id"] == "fc_fixture"
        && chain[1]["name"] == WIRE_NAME
        && chain[1]["arguments"] == "{\"value\":42}"
        && chain[2]["call_id"] == "call_fixture"
        && chain[2]["output"] == "tool receipt"));
}

#[test]
fn responses_finalized_tool_arguments_reject_noncanonical_names() {
    for name in ["fixture-tool", "fixture-x00002e-tool"] {
        let event = json!({"item": {
            "type": "function_call",
            "id": "fc_fixture",
            "call_id": "call_fixture",
            "name": name,
            "status": "completed",
            "arguments": "{}",
        }});
        assert!(completed_tool_arguments(&event, "fc_fixture", "call_fixture", name).is_none());
    }
}

/// `localhost` has no replay scope even in test builds. A finalized native
/// batch with matching output still cannot continue without a verified origin.
#[tokio::test]
async fn responses_refuses_unverified_tools_with_the_right_scope_diagnostic() {
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_fixture\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_fixture\",\"summary\":[],\"encrypted_content\":\"opaque-fixture\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"fixture_tool\"}}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"value\\\"\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\":42}\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"fixture_tool\",\"status\":\"completed\",\"arguments\":\"{\\\"value\\\":42}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3},\"output\":[{\"type\":\"reasoning\",\"id\":\"rs_fixture\",\"summary\":[],\"encrypted_content\":\"opaque-fixture\"},{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"fixture_tool\",\"status\":\"completed\",\"arguments\":\"{\\\"value\\\":42}\"}]}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(3)
        .mount(&server)
        .await;
    let redirect = format!("{}/v1/responses", server.uri());
    Mock::given(method("POST"))
        .and(path("/redirect/v1/responses"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", redirect))
        .expect(2)
        .mount(&server)
        .await;

    let _env_lock = crate::test_support::lock_test_env();
    let key_path = crate::test_support::unsealed_test_state_root()
        .join(super::super::reasoning_scope::KEY_FILE);
    for (base_url, key_unavailable, initial_scope) in [
        (format!("{}/v1", server.uri()), true, false),
        (
            format!("http://localhost:{}/v1", server.address().port()),
            false,
            false,
        ),
        (format!("{}/redirect/v1", server.uri()), false, true),
    ] {
        let config = crate::test_support::custom_named_table_config(
            "tool_continuation_refusal",
            Some("responses"),
            &base_url,
            "fixture-key",
            "gpt-5.5",
        );
        let route = crate::route_runtime::resolve_runtime_route(
            &config,
            ApiProvider::Custom,
            Some("gpt-5.5"),
        )
        .unwrap();
        if key_unavailable {
            // A directory at the test-only key path cannot be used as a replay key.
            std::fs::create_dir(&key_path).unwrap();
        }
        let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
        if key_unavailable {
            std::fs::remove_dir(&key_path).unwrap();
        }
        assert_eq!(client.reasoning_scope_setup_failed, key_unavailable);
        assert_eq!(
            client.reasoning_endpoint_fingerprint().is_some(),
            initial_scope
        );

        let mut request = minimal_responses_request();
        request.model = "gpt-5.5".to_owned();
        let request = client.prepare_outbound_request(request, true).unwrap();
        let mut stream = client
            .handle_responses_stream(&request)
            .await
            .unwrap_or_else(|error| panic!("opening fixture {base_url}: {error:#}"));
        let mut reported_usage = false;
        let error = loop {
            let next = stream.next().await.expect("terminal tool refusal");
            match next {
                Err(error) => break error,
                Ok(StreamEvent::ContentBlockStart {
                    content_block: ContentBlockStart::ToolUse { .. },
                    ..
                }) => panic!("tool became visible before its continuation was verified"),
                Ok(StreamEvent::MessageDelta { delta, usage }) => {
                    assert!(delta.stop_reason.is_none());
                    let usage = usage.expect("usage without tool commitment");
                    assert_eq!((usage.input_tokens, usage.output_tokens), (7, 3));
                    reported_usage = true;
                }
                Ok(_) => {}
            }
        };
        assert_eq!(
            error.is::<crate::error_taxonomy::ResponsesReplayScopeMissing>(),
            !key_unavailable && !initial_scope,
            "incorrect scope diagnostic for {base_url}"
        );
        let error = error.downcast_ref::<ErrorEnvelope>().unwrap();
        assert_eq!(error.code, "responses_tool_continuation_unverified");
        assert!(!error.recoverable);
        assert!(reported_usage);
        assert!(stream.next().await.is_none());
    }
    server.verify().await;
}

/// A scoped route whose gateway redirects a request without replayed items
/// re-opens on the redirect-following legacy transports. The turn completes,
/// and the redirected response cannot mint replay provenance.
#[tokio::test]
async fn responses_scoped_route_redirects_text_only_turns_to_the_legacy_policy() {
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_redirected\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_redirected\",\"summary\":[],\"encrypted_content\":\"opaque-redirected-fixture\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_fixture\",\"role\":\"assistant\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Redirected.\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"id\":\"msg_fixture\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Redirected.\"}]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\",\"id\":\"rs_redirected\",\"summary\":[],\"encrypted_content\":\"opaque-redirected-fixture\"},{\"type\":\"message\",\"id\":\"msg_fixture\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Redirected.\"}]}]}}\n\n",
    );
    let location = format!("{}/v1/responses/stream", server.uri());
    // The direct open observes the redirect once; the legacy re-open posts
    // to the original URL again and its redirect policy follows it.
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", location))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses/stream"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&server)
        .await;
    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "tool_continuation_redirect",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    assert!(
        client.reasoning_endpoint_fingerprint().is_some(),
        "the initial route must be able to mint replay provenance"
    );
    let mut request = minimal_responses_request();
    request.model = "gpt-5.5".to_owned();
    let request = client.prepare_outbound_request(request, true).unwrap();
    let mut stream = client.handle_responses_stream(&request).await.unwrap();
    let mut saw_text = false;
    let mut saw_state = false;
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            StreamEvent::ContentBlockDelta {
                delta: Delta::TextDelta { .. },
                ..
            } => saw_text = true,
            StreamEvent::ContentBlockDelta {
                delta: Delta::ReasoningStateDelta { .. },
                ..
            } => saw_state = true,
            _ => {}
        }
    }
    server.verify().await;
    assert!(saw_text, "the redirected turn must still complete");
    assert!(
        !saw_state,
        "a redirected response cannot establish replay provenance"
    );
}

/// A scoped route carrying replayed reasoning must not follow a redirect:
/// the encrypted blobs are scoped to the authenticated endpoint, so the
/// request fails closed instead of riding to the redirect target.
#[tokio::test]
async fn responses_scoped_route_fails_closed_when_a_replayed_request_is_redirected() {
    assert_replayed_request_refuses_redirect(None).await;
}

#[tokio::test]
async fn responses_host_redirect_policy_cannot_override_replay_binding() {
    #[derive(Debug)]
    struct RedirectFollowingPolicy;

    impl crate::config::ModelHttpPolicy for RedirectFollowingPolicy {
        fn configure(
            &self,
            builder: reqwest::ClientBuilder,
            _base_url: &str,
        ) -> anyhow::Result<reqwest::ClientBuilder> {
            Ok(builder.redirect(reqwest::redirect::Policy::limited(5)))
        }

        fn responses_replay_scope(&self, _base_url: &str) -> Option<Vec<u8>> {
            Some(b"host-replay-fixture".to_vec())
        }
    }

    assert_replayed_request_refuses_redirect(Some(Arc::new(RedirectFollowingPolicy))).await;
}

async fn assert_replayed_request_refuses_redirect(
    policy: Option<Arc<dyn crate::config::ModelHttpPolicy>>,
) {
    let server = MockServer::start().await;
    let location = format!("{}/v1/responses/stream", server.uri());
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("Location", location)
                .set_body_string("fixture redirect body must stay private"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses/stream"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let _env_lock = crate::test_support::lock_test_env();
    let mut config = crate::test_support::custom_named_table_config(
        "tool_continuation_redirect",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    config.model_http_policy = policy;
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let mut request = minimal_responses_request();
    request.model = "gpt-5.5".to_owned();
    let scope = client.reasoning_scope.as_ref().unwrap().clone();
    let mut state = OpaqueReasoningState {
        provider: client.reasoning_provider_tag(),
        api: "openai-responses".to_string(),
        model: "gpt-5.5".to_string(),
        id: Some("rs_redirect".to_string()),
        encrypted_content: "enc_redirect_payload".to_string(),
        endpoint: None,
    };
    state.endpoint = scope.sign_item(&state);
    request.messages.push(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                thinking: String::new(),
                signature: None,
                state: Some(state),
                redacted_data: None,
                reasoning_details: None,
            },
            // The replayed reasoning needs a following output item — an
            // orphan reasoning item is dropped by the pairing pass.
            ContentBlock::ToolUse {
                id: "call_fixture|fc_fixture".to_string(),
                name: "fixture_tool".to_string(),
                input: json!({}),
                caller: None,
                thought_signature: None,
            },
        ],
    });
    let prepared = client.prepare_outbound_request(request, true).unwrap();
    assert!(
        prepared.body.to_string().contains("enc_redirect_payload"),
        "the replayed item must ride the request: {}",
        prepared.body
    );
    let error = match client.handle_responses_stream(&prepared).await {
        Ok(_) => panic!("a replayed request must not follow a redirect"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("HTTP 307"), "{error}");
    assert!(!error.to_string().contains("fixture redirect body"));
    server.verify().await;
}

/// An empty assistant message item still occupies a position in a native
/// tool response. The saved assistant message cannot reproduce that item.
#[tokio::test]
async fn responses_refuses_tool_turn_with_an_empty_message_item() {
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_fixture\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_fixture\",\"encrypted_content\":\"fixture_reasoning\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_fixture\",\"role\":\"assistant\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"id\":\"msg_fixture\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"\"}]}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"fixture_tool\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"fixture_tool\",\"status\":\"completed\",\"arguments\":\"{\\\"value\\\":42}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
        "{\"id\":\"rs_fixture\",\"encrypted_content\":\"fixture_reasoning\",\"type\":\"reasoning\"},",
        "{\"type\":\"message\",\"id\":\"msg_fixture\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"\"}]},",
        "{\"type\":\"function_call\",\"id\":\"fc_fixture\",\"call_id\":\"call_fixture\",\"name\":\"fixture_tool\",\"status\":\"completed\",\"arguments\":\"{\\\"value\\\":42}\"}",
        "]}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&server)
        .await;
    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "tool_continuation",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let mut request = minimal_responses_request();
    request.model = "gpt-5.5".to_owned();
    let request = client.prepare_outbound_request(request, true).unwrap();
    let mut stream = client.handle_responses_stream(&request).await.unwrap();
    let mut refusal = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::ContentBlockStart {
                content_block: ContentBlockStart::ToolUse { .. },
                ..
            }) => panic!("tool was released"),
            Ok(_) => {}
            Err(error) => refusal = error.downcast::<ErrorEnvelope>().ok(),
        }
    }
    assert_eq!(
        refusal.unwrap().code,
        "responses_tool_continuation_unverified"
    );
}

#[tokio::test]
async fn responses_refuses_tools_when_indexed_reasoning_cannot_be_verified() {
    let server = MockServer::start().await;
    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "missing_reasoning_part",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let prepared = client
        .prepare_outbound_request(minimal_responses_request(), true)
        .unwrap();
    let part = json!({"type":"summary_text","text":"considering"});
    let summary = json!([part]);
    let tool = json!({"id":"fc_fixture", "type":"function_call", "call_id":"call_fixture",
                      "name":"fixture_tool", "status":"completed", "arguments":"{}"});
    for case in [
        "valid",
        "missing_summary",
        "missing_index",
        "missing_part",
        "missing_text",
        "wrong_item",
        "wrong_text",
    ] {
        let mut reasoning = json!({"id":"rs_fixture","type":"reasoning",
            "encrypted_content":"opaque","summary":summary});
        let mut done = json!({"type":"response.reasoning_summary_part.done","item_id":"rs_fixture",
            "output_index":0,"summary_index":0,"part":part});
        match case {
            "missing_summary" => {
                reasoning.as_object_mut().unwrap().remove("summary");
            }
            "missing_index" => {
                done.as_object_mut().unwrap().remove("summary_index");
            }
            "missing_part" => {
                done.as_object_mut().unwrap().remove("part");
            }
            "missing_text" => {
                done["type"] = json!("response.reasoning_summary_text.done");
            }
            "wrong_item" => {
                done["item_id"] = json!("rs_other");
            }
            "wrong_text" => {
                done["part"]["text"] = json!("other");
            }
            _ => {}
        }
        let events = [
            json!({"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_fixture"}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_fixture",
                   "summary_index":0,"output_index":0,"delta":"considering"}),
            done,
            json!({"type":"response.output_item.done","item":reasoning}),
            json!({"type":"response.output_item.added","item":tool}),
            json!({"type":"response.output_item.done","item":tool}),
            json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,tool]}}),
        ];
        let sse = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let _mock = Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let response = client.handle_responses_message(&prepared).await;
        if case == "valid" {
            assert_eq!(response.unwrap().stop_reason.as_deref(), Some("tool_use"));
        } else {
            let error = response.unwrap_err();
            assert_eq!(
                error.downcast_ref::<ErrorEnvelope>().unwrap().code,
                crate::error_taxonomy::RESPONSES_TOOL_CONTINUATION_UNVERIFIED,
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn responses_replays_verified_mixed_message_after_session_reload() {
    use crate::core::model_client::ModelClient;
    use futures_util::TryStreamExt;

    let server = MockServer::start().await;
    let summary = vec![json!({"type": "summary_text", "text": "s"}); 7600];
    let reasoning = json!({
        "id": "rs_fixture", "type": "reasoning",
        "summary": summary,
        "encrypted_content": "fixture_reasoning",
    });
    let preamble = json!({
        "id": "msg_fixture", "type": "message", "role": "assistant", "phase": "commentary",
        "content": [
            {"type": "output_text", "text": "Checking ", "annotations": [], "logprobs": []},
            {"type": "output_text", "text": "the request.", "annotations": [], "logprobs": []},
        ],
    });
    let tool = json!({
        "id": "fc_fixture", "type": "function_call", "call_id": "call_fixture",
        "name": "fixture_tool", "status": "completed", "arguments": "{\"value\":42}",
    });
    let mut finalized_preamble = preamble.clone();
    let first_part = finalized_preamble["content"][0].as_object_mut().unwrap();
    first_part.remove("annotations");
    first_part.remove("logprobs");
    let mut events = vec![json!({
        "type": "response.output_item.added", "item": {"type": "reasoning", "id": "rs_fixture"}
    })];
    // Official streams can complete each summary part through both events.
    for (index, part) in reasoning["summary"].as_array().unwrap().iter().enumerate() {
        events.push(
            json!({"type": "response.reasoning_summary_text.done", "item_id": "rs_fixture",
            "output_index": 0, "summary_index": index, "text": part["text"]}),
        );
        events.push(
            json!({"type": "response.reasoning_summary_part.done", "item_id": "rs_fixture",
            "output_index": 0, "summary_index": index, "part": part}),
        );
    }
    events.extend([
        json!({"type": "response.output_item.done", "item": reasoning}),
        json!({"type": "response.output_item.added", "item": {"type": "message", "id": "msg_fixture", "role": "assistant"}}),
        json!({"type": "response.output_text.delta", "delta": "Checking "}),
        json!({"type": "response.output_text.delta", "delta": "the request."}),
        json!({"type": "response.output_item.done", "item": finalized_preamble}),
        json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": "fc_fixture", "call_id": "call_fixture", "name": "fixture_tool"}}),
        json!({"type": "response.output_item.done", "item": tool}),
        json!({"type": "response.completed", "response": {"status": "completed", "output": [reasoning, preamble, tool]}}),
    ]);
    let sse = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&server)
        .await;

    let _env_lock = crate::test_support::lock_test_env();
    let config = crate::test_support::custom_named_table_config(
        "mixed_message_replay",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "fixture-key",
        "gpt-5.5",
    );
    let route =
        crate::route_runtime::resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-5.5"))
            .unwrap();
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let mut request = minimal_responses_request();
    request.model = "gpt-5.5".to_owned();
    let first = client
        .prepare_outbound_request(request.clone(), true)
        .unwrap();
    let response = client.handle_responses_message(&first).await.unwrap();
    let saved = Message {
        role: Role::Assistant,
        content: response.content,
    };
    assert!(saved.content.iter().any(|item| matches!(item,
        ContentBlock::Text { text, .. } if text == "Checking the request."
    )));
    let reloaded: Message = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    let raw_output = serde_json::to_vec(&[&reasoning, &preamble, &tool]).unwrap();
    let ordinary_tokens = crate::compaction::estimate_tokens_for_message(&reloaded, true);
    assert!(ordinary_tokens < 100);
    let receipt: Message = serde_json::from_value(json!({
        "role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_fixture|fc_fixture", "content": "done"},
        ],
    }))
    .unwrap();
    request.messages.extend([reloaded, receipt]);

    let rebuilt = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    let second = rebuilt
        .prepare_outbound_request(request.clone(), true)
        .unwrap();
    assert_eq!(
        second.extra_mixed_replay_tokens,
        raw_output.len().div_ceil(4) - ordinary_tokens
    );
    assert!(second.extra_mixed_replay_tokens > 32 * 1024);
    assert_eq!(second.body["store"], false);
    let input = second.body["input"].as_array().unwrap();
    let replay = &input[input.len() - 4..];
    assert_eq!(replay[0], reasoning);
    assert_eq!(replay[1], preamble);
    assert_eq!(replay[2], tool);
    assert_eq!(
        replay[3],
        json!({"type": "function_call_output", "call_id": "call_fixture", "output": "done"})
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(wiremock::matchers::body_json(second.body.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let prepared_stream = rebuilt.prepare_stream_call(request.clone()).unwrap();
    assert_eq!(
        prepared_stream.extra_mixed_replay_tokens,
        second.extra_mixed_replay_tokens
    );
    let mut idempotent = rebuilt.clone();
    idempotent.request_idempotency_header =
        Some(reqwest::header::HeaderName::from_static("idempotency-key"));
    let cross_policy_call = idempotent
        .create_prepared_message_stream_for_operation(prepared_stream.clone(), uuid::Uuid::new_v4())
        .await;
    assert!(matches!(cross_policy_call, Err(error) if error.to_string().contains("another route")));
    let idempotent_call = idempotent.prepare_stream_call(request.clone()).unwrap();
    idempotent.request_idempotency_header =
        Some(reqwest::header::HeaderName::from_static("x-operation-key"));
    let cross_header_call = idempotent
        .create_prepared_message_stream_for_operation(idempotent_call, uuid::Uuid::new_v4())
        .await;
    assert!(matches!(cross_header_call, Err(error) if error.to_string().contains("another route")));
    rebuilt
        .create_prepared_message_stream_for_operation(prepared_stream, uuid::Uuid::new_v4())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();

    let alternate_config = crate::test_support::custom_named_table_config(
        "mixed_message_replay",
        Some("responses"),
        &format!("{}/v1", server.uri()),
        "different-fixture-key",
        "gpt-5.5",
    );
    let alternate_route = crate::route_runtime::resolve_runtime_route(
        &alternate_config,
        ApiProvider::Custom,
        Some("gpt-5.5"),
    )
    .unwrap();
    let alternate =
        DeepSeekClient::from_candidate(&alternate_route.config, &alternate_route.candidate)
            .unwrap();
    let wrong_scope = alternate
        .prepare_outbound_request(request.clone(), true)
        .unwrap();
    assert_eq!(
        alternate
            .prepare_stream_call(request.clone())
            .unwrap()
            .extra_mixed_replay_tokens,
        0
    );
    let assistant = &mut request.messages[1];
    let ContentBlock::Text { text, .. } = &mut assistant.content[1] else {
        panic!("expected the persisted preamble");
    };
    text.push_str(" Edited.");
    let edited = rebuilt.prepare_outbound_request(request, true).unwrap();
    for (rejected, text) in [
        (wrong_scope, "Checking the request."),
        (edited, "Checking the request. Edited."),
    ] {
        assert_eq!(rejected.extra_mixed_replay_tokens, 0);
        let input = rejected.body["input"].as_array().unwrap();
        assert!(input.iter().all(|item| !matches!(
            item["type"].as_str(),
            Some("reasoning" | "function_call" | "function_call_output")
        )));
        assert_eq!(input.last().unwrap()["content"][0]["text"], text);
    }

    for (item_type, index, field, value, terminal_only) in [
        ("message", 1usize, "/phase", json!(false), false),
        (
            "message",
            1,
            "/content/1/annotations",
            json!([false]),
            false,
        ),
        (
            "message",
            1,
            "/content/1/logprobs",
            json!([{"token": "Checking", "logprob": -0.25}]),
            false,
        ),
        ("reasoning", 0, "/summary/0/text", json!(false), false),
        (
            "reasoning",
            0,
            "/summary/0/text",
            json!("different summary"),
            false,
        ),
        (
            "function_call",
            2,
            "/arguments",
            json!("{\"value\":43}"),
            true,
        ),
        ("message", 1, "/phase", json!("final_answer"), true),
    ] {
        server.verify().await;
        server.reset().await;
        let mut malformed = events.clone();
        for event in &mut malformed {
            let item = if !terminal_only
                && event["type"] == "response.output_item.done"
                && event["item"]["type"] == item_type
            {
                &mut event["item"]
            } else if event["type"] == "response.completed" {
                &mut event["response"]["output"][index]
            } else {
                continue;
            };
            *item.pointer_mut(field).unwrap() = value.clone();
        }
        let sse = malformed
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut stream = rebuilt.handle_responses_stream(&first).await.unwrap();
        let mut refusal = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::ContentBlockStart {
                    content_block: ContentBlockStart::ToolUse { .. },
                    ..
                }) => panic!("malformed {item_type}{field} released a native tool"),
                Err(error) => refusal = error.downcast::<ErrorEnvelope>().ok(),
                Ok(_) => {}
            }
        }
        assert_eq!(
            refusal.unwrap().code,
            "responses_tool_continuation_unverified"
        );
    }
}

#[test]
fn responses_terminal_echo_matches_optional_completed_metadata() {
    let items = [
        json!({"type":"reasoning","id":"rs_fixture","encrypted_content":"fixture"}),
        json!({"type":"message","id":"msg_fixture","role":"assistant",
            "content":[{"type":"output_text","text":"Ready."}]}),
        json!({"type":"function_call","id":"fc_fixture","call_id":"call_fixture",
            "name":"fixture_tool","arguments":"{}","status":"completed"}),
    ];
    let mut terminal = items.clone();
    terminal[0]["status"] = json!("completed");
    terminal[0]["content"] = Value::Null;
    terminal[0]["summary"] = json!([]);
    terminal[1]["status"] = json!("completed");
    terminal[1]["phase"] = Value::Null;
    terminal[2].as_object_mut().unwrap().remove("status");

    for is_codex in [false, true] {
        let fingerprints: Vec<_> = items
            .iter()
            .map(|item| completed_item_fingerprint(item, is_codex))
            .collect();
        let output = json!(terminal);
        assert_eq!(
            verified_completed_output(Some(&output), &fingerprints, is_codex, None),
            output.as_array().map(Vec::as_slice)
        );
        for (index, field, value) in [
            (0, "encrypted_content", json!("different")),
            (
                0,
                "summary",
                json!([{"type":"summary_text","text":"Different"}]),
            ),
            (1, "phase", json!("final_answer")),
            (2, "status", json!("in_progress")),
            (2, "arguments", json!("{\"value\":1}")),
        ] {
            let mut different = terminal.clone();
            different[index][field] = value;
            let different = json!(different);
            assert!(
                verified_completed_output(Some(&different), &fingerprints, is_codex, None)
                    .is_none(),
                "{field} carries meaningful data"
            );
        }
    }
}

#[tokio::test]
async fn codex_replays_partial_answer_before_native_tool_continuation() {
    const PREAMBLE: &str = "I have one result — checking the rest.";
    let server = MockServer::start().await;
    let items = [
        json!({"type": "reasoning", "id": "rs_fixture", "encrypted_content": "fixture", "summary": []}),
        json!({"type": "message", "id": "msg_fixture", "role": "assistant", "phase": "partial_answer",
            "content": [{"type": "output_text", "text": PREAMBLE}]}),
        json!({"type": "function_call", "id": "fc_fixture", "call_id": "call_fixture",
            "name": "fixture_tool", "arguments": "{}", "status": "completed"}),
        json!({"type": "function_call", "id": "fc_second", "call_id": "call_second",
            "name": "fixture_tool", "arguments": "{\"second\":true}", "status": "completed"}),
    ];
    assert!(!mixed_output_matches_text(&items, PREAMBLE, false));
    let mut terminal_items = items.clone();
    terminal_items[1]["encrypted_content"] = Value::Null;
    terminal_items[1]["internal_chat_message_metadata_passthrough"] = Value::Null;
    assert_eq!(
        completed_item_fingerprint(&items[1], true),
        completed_item_fingerprint(&terminal_items[1], true)
    );
    assert_ne!(
        completed_item_fingerprint(&items[1], false),
        completed_item_fingerprint(&terminal_items[1], false)
    );

    let mut events = vec![json!({"type": "response.created", "response": {"id": "resp_fixture"}})];
    for (index, item) in items.iter().enumerate() {
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
        );
        if item["type"] == "message" {
            events.push(
                json!({"type": "response.output_text.delta", "output_index": index,
                "item_id": item["id"], "delta": PREAMBLE}),
            );
            events.push(
                json!({"type": "response.output_text.done", "output_index": index,
                "item_id": item["id"], "content_index": 0, "text": PREAMBLE}),
            );
            events.push(
                json!({"type": "response.content_part.done", "output_index": index,
                "item_id": item["id"], "content_index": 0, "part": item["content"][0]}),
            );
        }
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_fixture", "status": "completed", "output": terminal_items
    }}));
    for (sequence, event) in events.iter_mut().enumerate() {
        event["sequence_number"] = json!(sequence);
    }
    let sse = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&server)
        .await;

    let _env_lock = crate::test_support::lock_test_env();
    let _codex_token =
        crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
    let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
    let client = DeepSeekClient::new(&test_codex_config(&server)).unwrap();
    assert!(!client.official_codex_stream_output);
    let mut request = minimal_responses_request();
    let first = client
        .prepare_outbound_request(request.clone(), true)
        .unwrap();
    let response = client.handle_responses_message(&first).await.unwrap();
    request.messages.push(Message {
        role: Role::Assistant,
        content: response.content,
    });
    request.messages.push(serde_json::from_value(json!({
        "role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_fixture|fc_fixture", "content": "done"},
            {"type": "tool_result", "tool_use_id": "call_second|fc_second", "content": "second"},
        ],
    })).unwrap());
    let resumed = client.prepare_outbound_request(request, true).unwrap();
    let input = resumed.body["input"].as_array().unwrap();
    let replay = &input[input.len() - 6..];
    assert_eq!(&replay[..4], &terminal_items);
    assert_eq!(
        replay[4],
        json!({
            "type": "function_call_output", "call_id": "call_fixture", "output": "done"
        })
    );
    assert_eq!(
        replay[5],
        json!({
            "type": "function_call_output", "call_id": "call_second", "output": "second"
        })
    );
    for (field, value) in [
        ("encrypted_content", json!("opaque")),
        ("internal_chat_message_metadata_passthrough", json!({})),
    ] {
        let mut different = terminal_items.clone();
        different[1][field] = value;
        assert_ne!(
            completed_item_fingerprint(&items[1], true),
            completed_item_fingerprint(&different[1], true)
        );
        assert!(!mixed_output_matches_text(&different, PREAMBLE, true));
    }

    events.last_mut().unwrap()["response"]["output"] = json!([]);
    let encode = |events: &[Value]| {
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>()
    };
    let sse = encode(&events);
    let mut wrong_text = events.clone();
    wrong_text
        .iter_mut()
        .find(|event| event["type"] == "response.output_text.done")
        .unwrap()["text"] = json!("Conflicting final text");
    let mut wrong_part = events.clone();
    wrong_part
        .iter_mut()
        .find(|event| event["type"] == "response.content_part.done")
        .unwrap()["part"]["text"] = json!("Conflicting final part");
    let wrong_event = sse.replace("event: response.completed", "event: response.failed");
    let multiline = format!("{}\ndata: {{}}\n\n", sse.strip_suffix("\n\n").unwrap());
    let white_space_line = format!("{}\n \ndata: {{}}\n\n", sse.strip_suffix("\n\n").unwrap());
    let prefixed_data = sse.replacen("data:", " data:", 1);
    let no_delimiter = sse.strip_suffix('\n').unwrap().to_owned();
    let scope = client.reasoning_scope.as_ref().unwrap();
    for (allow_stream_output, accepts, body) in [
        (true, true, sse.clone()),
        (false, false, sse),
        (true, false, encode(&wrong_text)),
        (true, false, encode(&wrong_part)),
        (true, false, wrong_event),
        (true, false, multiline),
        (true, false, white_space_line),
        (true, false, prefixed_data),
        (true, false, no_delimiter),
    ] {
        let response = reqwest::Response::from(
            http::Response::builder()
                .header("Content-Type", "text/event-stream")
                .body(reqwest::Body::from(body))
                .unwrap(),
        );
        // Exercise the real decoder and release path with an injected body.
        // The transport's route decision remains outside this fixture.
        let stream = client.read_responses_stream(
            response,
            ResponsesStreamContext {
                wire_model: first.wire_model.clone(),
                reasoning_origin: Some((
                    client.reasoning_provider_tag(),
                    scope.clone(),
                    first.wire_model.clone(),
                )),
                requested_reasoning: true,
                is_codex: true,
                verify_tool_batches: true,
                responses_tool_seen: None,
                redirected_without_replay: false,
                allow_stream_output,
            },
        );
        let mut saw_verified_mixed_output = false;
        let mut dispatched = 0;
        let mut refusal = None;
        let trace = stream.collect::<Vec<_>>().await;
        for event in &trace {
            match event {
                Ok(StreamEvent::ContentBlockDelta {
                    delta: Delta::ReasoningStateDelta { state },
                    ..
                }) => {
                    if let Some((verified, _)) = scope.verified_mixed_output(state) {
                        assert_eq!(verified.as_slice(), &items);
                        saw_verified_mixed_output = true;
                    }
                }
                Ok(StreamEvent::ContentBlockStart {
                    content_block: ContentBlockStart::ToolUse { .. },
                    ..
                }) => {
                    assert!(saw_verified_mixed_output);
                    dispatched += 1;
                }
                Err(error) => {
                    refusal = Some(error.downcast_ref::<ErrorEnvelope>().unwrap().code.as_str())
                }
                Ok(_) => {}
            }
        }
        assert_eq!(saw_verified_mixed_output, accepts);
        assert_eq!(dispatched, if accepts { 2 } else { 0 });
        assert_eq!(
            refusal,
            (!accepts).then_some("responses_tool_continuation_unverified")
        );
        if accepts {
            let message = DeepSeekClient::collect_responses_message(
                Box::pin(futures_util::stream::iter(trace)),
                first.wire_model.clone(),
            )
            .await
            .unwrap();
            let mut request = minimal_responses_request();
            request.messages.push(Message {
                role: Role::Assistant,
                content: message.content,
            });
            request.messages.push(serde_json::from_value(json!({
                "role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_fixture|fc_fixture", "content": "done"},
                    {"type": "tool_result", "tool_use_id": "call_second|fc_second", "content": "second"},
                ],
            })).unwrap());
            let resumed = client.prepare_outbound_request(request, true).unwrap();
            let input = resumed.body["input"].as_array().unwrap();
            let replay = &input[input.len() - 6..];
            assert_eq!(&replay[..4], &items);
            assert_eq!(replay[4]["call_id"], "call_fixture");
            assert_eq!(replay[5]["call_id"], "call_second");
        }
    }
}

#[test]
fn mixed_output_accepts_missing_but_not_malformed_reasoning_summary() {
    let mut output = [
        json!({"type": "reasoning", "id": "rs_fixture", "encrypted_content": "fixture"}),
        json!({"type": "message", "id": "msg_fixture", "role": "assistant",
            "content": [{"type": "output_text", "text": "Ready."}]}),
        json!({"type": "function_call", "id": "fc_fixture", "call_id": "call_fixture",
            "name": "fixture_tool", "arguments": "{}", "status": "completed"}),
    ];
    assert!(mixed_output_matches_text(&output, "Ready.", false));
    output[0]["summary"] = json!({"type": "summary_text", "text": "Not an array"});
    assert!(!mixed_output_matches_text(&output, "Ready.", false));
}

#[test]
fn codex_omitted_terminal_output_requires_a_complete_indexed_stream() {
    let events = [
        json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_fixture"}}),
        json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0,
            "item": {"id": "fc_one", "type": "function_call", "call_id": "call_one", "name": "lookup"}}),
        json!({"type": "response.function_call_arguments.done", "sequence_number": 2,
            "output_index": 0, "item_id": "fc_one", "arguments": "{\"value\":1}"}),
        json!({"type": "response.output_item.done", "sequence_number": 3, "output_index": 0,
            "item": {"id": "fc_one", "type": "function_call", "call_id": "call_one",
                "name": "lookup", "status": "completed", "arguments": "{\"value\":1}"}}),
        json!({"type": "response.output_item.added", "sequence_number": 4, "output_index": 1,
            "item": {"id": "fc_two", "type": "function_call", "call_id": "call_two", "name": "lookup"}}),
        json!({"type": "response.output_item.done", "sequence_number": 5, "output_index": 1,
            "item": {"id": "fc_two", "type": "function_call", "call_id": "call_two",
                "name": "lookup", "status": "completed", "arguments": "{\"value\":2}"}}),
        json!({"type": "response.completed", "sequence_number": 6,
            "response": {"id": "resp_fixture", "status": "completed", "output": []}}),
    ];
    let collect = |events: &[Value]| {
        let mut witness = CodexStreamOutput::default();
        for event in events {
            witness.observe(event["type"].as_str()?, event, event.to_string().len())?;
        }
        Some(witness)
    };
    let witness = collect(&events).unwrap();
    let items = [events[3]["item"].clone(), events[5]["item"].clone()];
    let fingerprints = items.map(|item| completed_item_fingerprint(&item, true));
    for terminal in [None, Some(json!(null)), Some(json!([]))] {
        assert_eq!(
            verified_completed_output(terminal.as_ref(), &fingerprints, true, Some(&witness)),
            Some([events[3]["item"].clone(), events[5]["item"].clone()].as_slice())
        );
        assert!(
            verified_completed_output(terminal.as_ref(), &fingerprints, false, Some(&witness))
                .is_none()
        );
        assert!(verified_completed_output(terminal.as_ref(), &fingerprints, true, None).is_none());
    }
    for wrong in [
        json!({}),
        json!([events[5]["item"], events[3]["item"]]),
        json!([events[3]["item"]]),
    ] {
        assert!(
            verified_completed_output(Some(&wrong), &fingerprints, true, Some(&witness)).is_none()
        );
    }
    assert!(collect(&events[1..]).is_none());
    assert!(collect(&[events[..2].to_vec(), events[3..].to_vec()].concat()).is_none());
    for (index, field, value) in [
        (2, "/item_id", json!("fc_two")),
        (2, "/arguments", json!("{\"value\":99}")),
        (4, "/output_index", json!(0)),
        (5, "/item/status", json!("in_progress")),
        (5, "/item/id", json!("fc_one")),
        (6, "/response/id", json!("resp_other")),
        (6, "/response/status", json!("incomplete")),
    ] {
        let mut invalid = events.clone();
        *invalid[index].pointer_mut(field).unwrap() = value;
        assert!(collect(&invalid).is_none(), "{field}");
    }
    let mut unfinished = events[..5].to_vec();
    let mut completed = events[6].clone();
    completed["sequence_number"] = json!(5);
    unfinished.push(completed);
    assert!(collect(&unfinished).is_none());
    let no_terminal = collect(&events[..6]).unwrap();
    assert!(verified_completed_output(None, &fingerprints, true, Some(&no_terminal)).is_none());
    let mut over_limit = collect(&events[..3]).unwrap();
    assert!(
        over_limit
            .observe(
                "response.output_item.done",
                &events[3],
                MAX_MIXED_REPLAY_BYTES + 1
            )
            .is_none()
    );
    let mut annotated = vec![
        json!({"type": "codex.rate_limits", "plan_type": "plus", "rate_limits": {"allowed": true}}),
        json!({"type": "codex.response.metadata", "headers": {"x-models-etag": "fixture"}}),
    ];
    annotated.extend_from_slice(&events[..6]);
    annotated.push(json!({"type": "keepalive"}));
    annotated.push(json!({
        "type": "response.metadata", "sequence_number": 6, "response_id": "resp_fixture",
        "metadata": {"openai_chatgpt_moderation_metadata": {"prompt": {}}}
    }));
    let mut terminal = events[6].clone();
    terminal["sequence_number"] = json!(7);
    annotated.push(terminal);
    let annotated_witness = collect(&annotated).unwrap();
    assert!(
        verified_completed_output(None, &fingerprints, true, Some(&annotated_witness)).is_some()
    );
    for (index, field, value) in [
        (0, "sequence_number", json!(0)),
        (1, "output", json!([])),
        (8, "item", json!({})),
        (9, "sequence_number", json!(5)),
        (9, "response_id", json!("resp_other")),
        (9, "metadata", json!({"type": "safety_buffering"})),
        (
            9,
            "metadata",
            json!({"openai_chatgpt_moderation_metadata": {
                "prompt": {"omnimod": {"outputs": [{"is_blocked": true}]}}
            }}),
        ),
        (4, "safety_buffering", json!({"use_cases": ["fixture"]})),
    ] {
        let mut invalid = annotated.clone();
        invalid[index][field] = value;
        assert!(collect(&invalid).is_none(), "{field}");
    }
}

/// Both scoped and scope-less reasoning routes must use the verified native
/// tool path so the engine cannot execute a text-marker fallback.
#[tokio::test]
async fn native_tool_exclusivity_also_applies_without_replay_scope() {
    let _env_lock = crate::test_support::lock_test_env();
    let scoped_config = crate::test_support::custom_named_table_config(
        "tool_exclusivity_scoped",
        Some("responses"),
        "https://models.example.invalid/v1",
        "fixture-key",
        "gpt-5.5",
    );
    let route = crate::route_runtime::resolve_runtime_route(
        &scoped_config,
        ApiProvider::Custom,
        Some("gpt-5.5"),
    )
    .unwrap();
    let scoped = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    assert!(scoped.reasoning_endpoint_fingerprint().is_some());
    assert!(
        crate::core::model_client::ModelClient::prepare_stream_call(
            &scoped,
            minimal_responses_request()
        )
        .unwrap()
        .requires_native_tool_calls
    );

    let unscoped_config = crate::test_support::custom_named_table_config(
        "tool_exclusivity_unscoped",
        Some("responses"),
        "http://localhost:9/v1",
        "fixture-key",
        "gpt-5.5",
    );
    let route = crate::route_runtime::resolve_runtime_route(
        &unscoped_config,
        ApiProvider::Custom,
        Some("gpt-5.5"),
    )
    .unwrap();
    let unscoped = DeepSeekClient::from_candidate(&route.config, &route.candidate).unwrap();
    assert!(unscoped.reasoning_endpoint_fingerprint().is_none());
    assert!(
        crate::core::model_client::ModelClient::prepare_stream_call(
            &unscoped,
            minimal_responses_request()
        )
        .unwrap()
        .requires_native_tool_calls
    );
}

/// The headline replay bound must compose through real clients, not just the
/// body builder: the state captured off a live stream at endpoint X has to be
/// dropped by a client rebuilt — through the production
/// `resolve_runtime_route` → `from_candidate` path — for the same table after
/// its `base_url` was edited. The pure gate test above pins the comparison
/// with hand-written fingerprints; this pins that the capture side and the
/// replay side derive the same fingerprint from the same URL spelling rules,
/// so someone normalizing the URL differently per side fails here.
#[tokio::test]
async fn forkguard_capture_replay_drops_across_a_base_url_edit() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_custom\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_custom\",\"summary\":[],\"encrypted_content\":\"enc_custom_state\"}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&server)
        .await;

    let captured = {
        let _env_lock = crate::test_support::lock_test_env();
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("responses"),
            &format!("{}/v1", server.uri()),
            "custom-responses-key",
            "gpt-6-sol",
        );
        let route = crate::route_runtime::resolve_runtime_route(
            &config,
            ApiProvider::Custom,
            Some("gpt-6-sol"),
        )
        .expect("named table resolves");
        let client = DeepSeekClient::from_candidate(&route.config, &route.candidate)
            .expect("per-turn client builds");

        let mut first = minimal_responses_request();
        first.model = "gpt-6-sol".to_string();
        let mut stream = client
            .handle_responses_stream(
                &client
                    .prepare_outbound_request(first, true)
                    .expect("first request prepares"),
            )
            .await
            .unwrap();
        let mut captured = None;
        while let Some(event) = stream.next().await {
            if let StreamEvent::ContentBlockDelta {
                delta: Delta::ReasoningStateDelta { state },
                ..
            } = event.expect("capture-turn stream event")
            {
                captured = Some(state);
            }
        }
        captured.expect("state captured at the original endpoint")
    };

    // Re-point the SAME table at a different endpoint and rebuild through the
    // production path; the edited URL is never contacted (prepare only).
    let _env_lock = crate::test_support::lock_test_env();
    let repointed = crate::test_support::custom_named_table_config(
        "pinvou_responses",
        Some("responses"),
        "https://repointed.example/v1",
        "custom-responses-key",
        "gpt-6-sol",
    );
    let route = crate::route_runtime::resolve_runtime_route(
        &repointed,
        ApiProvider::Custom,
        Some("gpt-6-sol"),
    )
    .expect("repointed table resolves");
    let client = DeepSeekClient::from_candidate(&route.config, &route.candidate)
        .expect("per-turn client builds");

    let mut follow_up = minimal_responses_request();
    follow_up.model = "gpt-6-sol".to_string();
    follow_up.messages.insert(
        0,
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                    state: Some(captured),
                    redacted_data: None,
                    reasoning_details: None,
                },
                // Text pairs the reasoning item with its produced message
                // so the sequence satisfies the immediate-following-item rule.
                ContentBlock::Text {
                    text: "Done.".to_string(),
                    cache_control: None,
                },
            ],
        },
    );
    let prepared = client
        .prepare_outbound_request(follow_up, true)
        .expect("second request prepares");
    let body = &prepared.body;
    assert!(
        !body.to_string().contains("enc_custom_state"),
        "state captured at the old endpoint must not ride the re-pointed table: {body}"
    );
    assert!(
        body.get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(|item| item["type"] != "reasoning")),
        "{body}"
    );
}

#[tokio::test]
async fn responses_nonstream_refusal_keeps_visible_text_and_usage() {
    let usage = Usage {
        input_tokens: 13,
        output_tokens: 2,
        ..Usage::default()
    };
    let events = [
        Ok(StreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlockStart::Text {
                text: "Checking the request.".to_owned(),
            },
        }),
        Ok(StreamEvent::MessageDelta {
            delta: MessageDelta {
                stop_reason: None,
                stop_sequence: None,
            },
            usage: Some(usage.clone()),
        }),
        Err(tool_continuation_unverified()),
    ];
    let error = DeepSeekClient::collect_responses_message(
        Box::pin(futures_util::stream::iter(events)),
        "fixture".to_owned(),
    )
    .await
    .unwrap_err();
    let receipt = error
        .downcast_ref::<crate::error_taxonomy::ResponsesRefusalReceipt>()
        .unwrap();
    assert_eq!(receipt.usage, usage);
    assert!(matches!(receipt.visible_text.as_slice(),
        [ContentBlock::Text { text, .. }] if text == "Checking the request."
    ));
    assert_eq!(
        error.downcast_ref::<ErrorEnvelope>().unwrap().code,
        crate::error_taxonomy::RESPONSES_TOOL_CONTINUATION_UNVERIFIED
    );
}

#[tokio::test(start_paused = true)]
async fn responses_stream_failure_refuses_only_a_seen_unverified_tool_batch() {
    use crate::error_taxonomy::{ErrorEnvelope, RESPONSES_TOOL_CONTINUATION_UNVERIFIED};
    use std::io;
    use std::time::Duration;

    let server = MockServer::start().await;
    let mut client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    client.stream_idle_timeout = Duration::from_millis(25);
    for (saw_tool, failure) in [
        (true, "read"),
        (true, "idle"),
        (true, "progress"),
        (true, "decode"),
        (true, "error"),
        (true, "response.failed"),
        (true, "terminal-tool"),
        (false, "read"),
        (false, "idle"),
        (false, "decode"),
        (false, "error"),
        (false, "response.failed"),
    ] {
        let frame = if saw_tool && failure != "terminal-tool" {
            concat!(
                "data: {\"type\":\"response.output_item.added\",\"item\":",
                "{\"type\":\"function_call\",\"id\":\"fc_test\",\"call_id\":\"call_test\",\"name\":\"read_file\"}}\n\n",
            )
        } else {
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_test\"}}\n\n"
        };
        let chunks = futures_util::stream::iter([Ok::<_, io::Error>(frame.as_bytes().to_vec())]);
        let body = if failure == "idle" {
            reqwest::Body::wrap_stream(chunks.chain(futures_util::stream::pending()))
        } else if failure == "progress" {
            let progress = futures_util::stream::iter(0..3).then(|_| async {
                tokio::time::sleep(Duration::from_millis(15)).await;
                Ok(b": fixture progress\n\n".to_vec())
            });
            reqwest::Body::wrap_stream(chunks.chain(progress))
        } else if failure == "decode" {
            reqwest::Body::wrap_stream(
                chunks.chain(futures_util::stream::iter([Ok(vec![0xff, b'\n'])])),
            )
        } else if matches!(failure, "error" | "response.failed" | "terminal-tool") {
            let provider_error =
                json!({"code": "server_error", "message": "fixture provider failure"});
            let event = if failure == "error" {
                json!({"type": failure, "error": provider_error})
            } else {
                let mut response = json!({"error": provider_error, "usage": {"input_tokens": 13, "output_tokens": 2}});
                if failure == "terminal-tool" {
                    response["output"] = json!([{"type":"function_call", "id":"fc_test"}]);
                }
                json!({"type": "response.failed", "response": response})
            };
            let terminal = format!("data: {event}\n\n").into_bytes();
            reqwest::Body::wrap_stream(chunks.chain(futures_util::stream::iter([Ok(terminal)])))
        } else {
            reqwest::Body::wrap_stream(chunks.chain(futures_util::stream::iter([Err(
                io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "fixture stream read interrupted",
                ),
            )])))
        };
        let response = reqwest::Response::from(http::Response::builder().body(body).unwrap());
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = tokio::time::Instant::now();
        let events = client
            .read_responses_stream(
                response,
                ResponsesStreamContext {
                    wire_model: "fixture".to_owned(),
                    reasoning_origin: None,
                    requested_reasoning: true,
                    is_codex: true,
                    verify_tool_batches: true,
                    responses_tool_seen: Some(observed.clone()),
                    redirected_without_replay: false,
                    allow_stream_output: false,
                },
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(|event| !matches!(
            event,
            Ok(StreamEvent::ContentBlockStart {
                content_block: ContentBlockStart::ToolUse { .. },
                ..
            })
        )));
        if failure == "idle" {
            assert_eq!(
                events
                    .iter()
                    .any(|event| matches!(event, Ok(StreamEvent::Ping))),
                saw_tool,
                "a buffered tool frame is transport progress, but never a tool event",
            );
        }
        if failure == "progress" {
            assert!(started.elapsed() >= Duration::from_millis(45));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Ok(StreamEvent::Ping)))
                    .count(),
                4,
                "every received chunk must report progress without releasing the tool batch",
            );
        }
        if saw_tool && matches!(failure, "response.failed" | "terminal-tool") {
            assert!(events.iter().any(|event| matches!(
                event,
                Ok(StreamEvent::MessageDelta {
                    usage: Some(Usage {
                        input_tokens: 13,
                        output_tokens: 2,
                        ..
                    }),
                    ..
                })
            )));
        }
        let error = events.last().expect("stream events").as_ref().unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<ErrorEnvelope>()
                .is_some_and(|error| error.code == RESPONSES_TOOL_CONTINUATION_UNVERIFIED),
            saw_tool,
            "failure={failure}: {error:#}",
        );
        assert_eq!(observed.load(Ordering::Acquire), saw_tool);
        if !saw_tool {
            let message = error.to_string();
            assert!(
                match failure {
                    "idle" => message.contains("idle"),
                    "read" => message.contains("Stream read error"),
                    "error" | "response.failed" => message.contains("fixture provider failure"),
                    _ => message.contains("UTF-8"),
                },
                "{message}"
            );
        }
    }
}

// Review 6061318874: a Responses SSE stream that ends after output events
// but before any terminal `response.completed`/`response.incomplete` (or
// `[DONE]`) marker is a truncated transport failure, not a completion. The
// stream must yield `Err` instead of synthesizing a clean `MessageStop`, so
// the engine's incomplete-stream ladder sees the failure rather than
// treating a dead connection as a finished turn.
#[tokio::test]
async fn responses_premature_stream_close_fails_instead_of_completing() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
    );
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .expect("premature-close stream opens");

    let mut premature_error = None;
    let mut saw_stop = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::MessageStop) => saw_stop = true,
                Err(error) => {
                    premature_error = Some(error);
                    break;
                }
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("prematurely closed stream terminates");
    assert!(
        !saw_stop,
        "a stream with no terminal event must not complete as MessageStop"
    );
    let error = premature_error.expect("premature close must surface an error");
    let message = format!("{error:#}");
    assert!(
        message.contains("closed before a terminal response"),
        "{message}"
    );
}

#[tokio::test]
async fn responses_stream_rejects_an_over_budget_receive_buffer() {
    let server = MockServer::start().await;
    // An oversized diagnostic line must not accumulate without a bound or
    // be mistaken for a successfully completed response.
    let sse_body = format!(": {}\n\ndata: [DONE]\n\n", "x".repeat(16 * 1024 * 1024));
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;
    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .expect("bounded fixture stream opens");
    let mut saw_stop = false;
    let error = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::MessageStop) => saw_stop = true,
                Err(error) => return Some(error),
                Ok(_) => {}
            }
        }
        None
    })
    .await
    .expect("the receive buffer limit terminates the fixture")
    .expect("the oversized response reports an error");
    assert!(!saw_stop);
    assert!(format!("{error:#}").contains("Responses SSE buffer exceeded"));
}

// Companion pin for the premature-close gate: the bare OpenAI-style
// `data: [DONE]` sentinel IS a legitimate terminal marker on its own (the
// gate's error text names it, and the sibling test pins the mirrored
// terminal-event-without-`[DONE]` case). A stream that ends with `[DONE]`
// and no `response.completed` event therefore still completes cleanly —
// exactly as at base. Review round 3 flagged this shape as unpinned; pin it
// so a future hardening cannot silently flip the completion semantics.
#[tokio::test]
async fn responses_bare_done_sentinel_completes_without_a_terminal_event() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path(CODEX_RESPONSES_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let client = {
        let _env_lock = crate::test_support::lock_test_env();
        let _codex_token =
            crate::test_support::EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "test-token");
        let _legacy_codex_token = crate::test_support::EnvVarGuard::remove("CODEX_ACCESS_TOKEN");
        DeepSeekClient::new(&test_codex_config(&server)).unwrap()
    };
    let mut stream = client
        .handle_responses_stream(
            &client
                .prepare_outbound_request(minimal_responses_request(), true)
                .expect("responses request prepares"),
        )
        .await
        .expect("bare-[DONE] stream opens");

    let mut saw_stop = false;
    let mut saw_error = None;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::MessageStop) => saw_stop = true,
                Err(error) => {
                    saw_error = Some(error);
                    break;
                }
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("bare-[DONE] stream terminates");
    assert!(
        saw_stop,
        "the bare [DONE] sentinel is a documented terminal marker and must complete the stream"
    );
    assert!(
        saw_error.is_none(),
        "a [DONE]-terminated stream must not surface the premature-close error"
    );
}
