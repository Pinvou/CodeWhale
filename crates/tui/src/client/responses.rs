//! OpenAI Responses API bridge for the OpenAI Codex / ChatGPT provider.
//!
//! Implements a dedicated Responses API client that maps CodeWhale's internal
//! message/tool types to the Responses wire format and parses streaming SSE
//! events back into CodeWhale's `StreamEvent` / `MessageResponse` types.
//!
//! This is intentionally separate from the Chat Completions path
//! (`client/chat.rs`) to avoid protocol hacks.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

use crate::config::ApiProvider;
use crate::error_taxonomy::{ErrorCategory, ErrorEnvelope, ErrorSeverity};
use crate::llm_client::StreamEventBox;
use crate::logging;
use crate::models::{
    ContentBlock, ContentBlockStart, Delta, MessageDelta, MessageRequest, MessageResponse,
    OpaqueReasoningState, StreamEvent, Tool, Usage,
};
use crate::tools::schema_sanitize;

use super::prepared::WireDialect;
use super::reasoning_scope::{MAX_MIXED_REPLAY_BYTES, ReplayScope};
use super::role_placement::{RolePlacement, role_placement};
use super::wire::{extract_sse_data_value, next_raw_sse_line};
use super::{
    DeepSeekClient, ERROR_BODY_MAX_BYTES, bounded_error_text, decode_delimited_tool_name,
    from_api_tool_name, system_to_instructions, to_api_tool_name,
};

/// Base URL path for the Codex Responses endpoint.
pub(super) const CODEX_RESPONSES_PATH: &str = "/codex/responses";

/// Build the Responses API request body from a `MessageRequest`.
#[cfg(test)]
pub(super) fn build_responses_body(request: &MessageRequest) -> Value {
    build_responses_body_for_provider(
        request,
        ApiProvider::OpenaiCodex,
        ApiProvider::OpenaiCodex.as_str(),
        "fp-codex-endpoint",
    )
}

/// Whether a Responses route's request body carries
/// `include: ["reasoning.encrypted_content"]`: every Responses-wire provider
/// except DeepSeek (stateless, plain `reasoning_text`, no `include`) and
/// Concentrate (documented fields only). The capture gate in
/// `handle_responses_stream` derives from this same predicate, so include and
/// capture cover the same route set by construction.
pub(super) fn responses_route_sends_encrypted_reasoning_include(provider: ApiProvider) -> bool {
    !matches!(
        provider,
        ApiProvider::Deepseek | ApiProvider::DeepseekCN | ApiProvider::Concentrate
    )
}

/// Build a provider-aware Responses API request body.
///
/// DeepSeek-V4-Flash-0731 implements the Responses wire shape but is stateless
/// and exposes plain reasoning text rather than OpenAI encrypted summaries.
/// Keep those exact-route differences here instead of leaking them into the
/// provider-neutral message model.
///
/// Captured reasoning can replay only on the same provider table, API, exact
/// model and authorization scope. Prior URL-only values do not match the
/// current scoped binding, even when the provider uses its official endpoint.
#[cfg(test)]
pub(super) fn build_responses_body_for_provider(
    request: &MessageRequest,
    provider: ApiProvider,
    reasoning_provider_tag: &str,
    reasoning_endpoint_fingerprint: &str,
) -> Value {
    build_scoped_responses_body(
        request,
        provider,
        reasoning_provider_tag,
        reasoning_endpoint_fingerprint,
        None,
    )
    .0
}

pub(super) fn build_scoped_responses_body(
    request: &MessageRequest,
    provider: ApiProvider,
    reasoning_provider_tag: &str,
    reasoning_endpoint_fingerprint: &str,
    scope: Option<&ReplayScope>,
) -> (Value, usize, bool) {
    let is_deepseek = matches!(provider, ApiProvider::Deepseek | ApiProvider::DeepseekCN);
    // Concentrate documents `model`, `input`, `stream`, `max_output_tokens`,
    // `tools` / `tool_choice` / `parallel_tool_calls`, and `reasoning.effort`;
    // `store`, `include`, `instructions`, and `reasoning.summary` are absent
    // from its parameter reference, so this route sends only documented
    // fields and carries the system prompt as a leading `system` message item
    // (a documented input role) instead of `instructions`.
    // https://concentrate.ai/docs/api-reference/endpoint/request-parameters
    let is_concentrate = provider == ApiProvider::Concentrate;
    let model = &request.model;
    let mut body = json!({
        "model": model,
        "stream": true,
    });
    // One shared route set decides `store:false`, `include`, and capture —
    // see `responses_route_sends_encrypted_reasoning_include`. Keeping all
    // three on the same predicate is what makes capture symmetric with the
    // request.
    let captures_reasoning = responses_route_sends_encrypted_reasoning_include(provider);
    if captures_reasoning {
        body["store"] = json!(false);
    }
    // Every Responses route receives the same resolved request envelope as
    // Chat and Messages. Omitting this field let auxiliary Responses calls
    // escape the central route cap and made preview unable to prove the wire
    // allowance. The Codex OAuth backend is the exception: its Responses
    // endpoint rejects the field outright ("Unsupported parameter:
    // max_output_tokens"), so its requests carry no client-side output cap
    // instead of failing every call — the same lesson the Chat path learned
    // in `apply_provider_token_limit`.
    if request.max_tokens > 0 && provider != ApiProvider::OpenaiCodex {
        body["max_output_tokens"] = json!(request.max_tokens);
    }
    if is_deepseek {
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = request.top_p {
            body["top_p"] = json!(top_p);
        }
    }

    // Instructions (system prompt). The Codex Responses backend rejects
    // requests without instructions, so fall back to a minimal system
    // prompt when the caller did not supply one.
    let instructions = system_to_instructions(request.system.clone())
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| "You are a helpful assistant.".to_string());

    // Convert messages to Responses input items.
    let (mut input, extra_mixed_replay_tokens, legacy_images_omitted) = scoped_responses_input(
        request,
        provider,
        reasoning_provider_tag,
        reasoning_endpoint_fingerprint,
        scope,
    );
    if is_concentrate {
        input.insert(
            0,
            json!({
                "type": "message",
                "role": "system",
                "content": [{ "type": "input_text", "text": instructions }],
            }),
        );
    } else {
        body["instructions"] = json!(instructions);
    }
    body["input"] = Value::Array(input);

    // Convert tools to Responses function tools.
    if let Some(tools) = request.tools.as_ref() {
        let responses_tools: Vec<Value> = tools.iter().map(tool_to_responses_function).collect();
        if !responses_tools.is_empty() {
            body["tools"] = json!(responses_tools);
            body["tool_choice"] = json!("auto");
            body["parallel_tool_calls"] = json!(true);
        }
    }

    // Reasoning configuration. The Codex Responses backend accepts
    // low/medium/high/xhigh, so provider-aware callers normalize inherited
    // DeepSeek-only values before request construction: "off" becomes
    // "low", and CodeWhale's "auto" falls back to "medium". DeepSeek's
    // Responses API documents `reasoning.effort: "none"` to disable
    // thinking, so its branch sends "none" for the off tier instead of
    // collapsing it into low (see `responses_reasoning_effort`).
    if let Some(raw) = request.reasoning_effort.as_deref()
        && let Some(effort) = responses_reasoning_effort(raw, is_deepseek)
    {
        body["reasoning"] = if is_deepseek || is_concentrate {
            json!({ "effort": effort })
        } else {
            json!({
                "effort": effort,
                "summary": "auto",
            })
        };
    }

    // Every Responses route that receives this builder can replay encrypted
    // reasoning. The include predicate is the same one the capture gate in
    // `handle_responses_stream` derives from, so include and capture cover
    // the same route set by construction — a future Responses-wire provider
    // cannot silently start sending `include` without capturing.
    if responses_route_sends_encrypted_reasoning_include(provider) {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }

    (body, extra_mixed_replay_tokens, legacy_images_omitted)
}

struct ResponsesStreamContext {
    wire_model: String,
    reasoning_origin: Option<(String, Box<ReplayScope>, String)>,
    requested_reasoning: bool,
    is_codex: bool,
    verify_tool_batches: bool,
    responses_tool_seen: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    redirected_without_replay: bool,
    allow_stream_output: bool,
}

impl DeepSeekClient {
    /// Handle a streaming Responses API request for the OpenAI Codex provider.
    pub(super) async fn handle_responses_stream(
        &self,
        prepared: &super::PreparedOutboundRequest,
    ) -> Result<StreamEventBox> {
        // Body, endpoint, and route shape all come from the shared
        // prepared-request seam (`prepare_outbound_request`).
        let body = &prepared.body;
        let is_codex = prepared.endpoint.shape == super::RouteShape::CodexResponses;
        let url = prepared.endpoint.url.clone();
        // The synthetic MessageStart below is emitted from inside the stream
        // closure, which outlives `prepared`. Clone the wire model — the id
        // actually placed on the body by the shared seam, after route
        // remapping — rather than borrowing the request that no longer exists
        // at this layer.
        let wire_model = prepared.wire_model.clone();
        let route_includes_reasoning =
            responses_route_sends_encrypted_reasoning_include(self.api_provider);
        let requested_reasoning = body
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| effort != "none");
        // Encrypted-reasoning capture applies to every Responses route whose
        // request carries `include: ["reasoning.encrypted_content"]` — the
        // same predicate the body builder uses to send the include — and
        // replays by the endpoint-scoped provider tag from
        // `reasoning_provider_tag` plus the endpoint fingerprint from
        // `reasoning_endpoint_fingerprint`. The transport-wire half keeps
        // Chat-wire Custom tables (and any other dialect) excluded.
        let reasoning_origin = self
            .reasoning_scope
            .clone()
            .map(|scope| (self.reasoning_provider_tag(), scope, wire_model.clone()));

        // The bearer Authorization header is already installed as a default
        // header on both the dual and the HTTP/1.1 twin client (resolved from
        // the Codex OAuth access token), so it must not be set again here or
        // it would be duplicated. The ChatGPT backend additionally requires
        // the account id and the experimental Responses beta opt-in.
        //
        // The open itself goes through the shared stream-entry transport
        // policy: bounded header wait, policy-selected client, and at most
        // one HTTP/1.1 fallback retry on a classified H2 header stall. The
        // pre-existing provider retry loop (rate limit / transient upstream)
        // stays inside each open attempt, before any stream body exists.
        let account_id = self.codex_account_id.clone();
        let request_body = axum::body::Bytes::from(
            serde_json::to_vec(&body).context("Failed to serialize Responses API request body")?,
        );
        let open_req = super::stream_entry::StreamOpenRequest::new(
            super::stream_entry::stream_open_timeout(),
            self.stream_idle_timeout,
        );
        let has_replayed_reasoning = body["input"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("encrypted_content").is_some())
        });
        let open_response = |require_direct_route: bool| {
            let url = url.clone();
            let account_id = account_id.clone();
            let request_body = request_body.clone();
            super::stream_entry::open_sse_response(&open_req, move |policy| {
                let url = url.clone();
                let account_id = account_id.clone();
                let request_body = request_body.clone();
                async move {
                    let (normal, http1) = self
                        .reasoning_http_clients
                        .as_ref()
                        .filter(|_| require_direct_route)
                        .map_or(
                            (&self.http_client, self.http1_fallback_client()),
                            |(normal, http1)| (normal, http1),
                        );
                    let client = super::stream_entry::client_for_policy(normal, http1, policy);
                    // Stream open: no per-request total — the response body
                    // outlives the open, and a total would ride on it and
                    // truncate the stream.
                    let open_attempt = || {
                        let mut builder = client
                            .post(&url)
                            .header("Content-Type", "application/json")
                            .header("Accept", "text/event-stream");
                        if is_codex {
                            builder = builder
                                .header("OpenAI-Beta", "responses=experimental")
                                .header("originator", "codex_cli_rs");
                            if let Some(account_id) = &account_id {
                                builder = builder.header("chatgpt-account-id", account_id);
                            }
                        }
                        builder.body(request_body.clone())
                    };
                    let response = if require_direct_route {
                        // The bound route must observe the raw redirect to
                        // choose between the legacy re-open and failing
                        // closed.
                        self.send_stream_open_probing_redirects(open_attempt).await
                    } else {
                        self.send_stream_open_with_retry(open_attempt).await
                    };
                    response.context("Responses API request failed")
                }
            })
        };
        let direct_response = open_response(true).await?;
        let redirected_without_replay = direct_response.status().is_redirection()
            && reasoning_origin.is_some()
            && !has_replayed_reasoning;
        let (response, reasoning_origin) = if redirected_without_replay {
            // Text-only requests can still use the legacy redirect policy.
            // A request allowed to redirect cannot create replay provenance.
            (open_response(false).await?, None)
        } else {
            (direct_response, reasoning_origin)
        };
        // A missing replay scope cannot prove that necessary reasoning will
        // survive the next request. Keep buffering on the redirect fallback
        // as well, so a tool cannot run before this check.
        let verify_tool_batches = route_includes_reasoning;

        let status = response.status();
        crate::client::record_provider_response(self.api_provider, status.as_u16());
        if status.is_redirection() && has_replayed_reasoning {
            anyhow::bail!("Responses replay endpoint refused a redirect (HTTP {status})");
        }
        if !status.is_success() {
            let raw = bounded_error_text(response, ERROR_BODY_MAX_BYTES).await;
            anyhow::bail!("Responses API error (HTTP {status}): {raw}");
        }

        let allow_stream_output =
            self.allows_codex_stream_output(response.url(), is_codex, reasoning_origin.is_some());
        Ok(self.read_responses_stream(
            response,
            ResponsesStreamContext {
                wire_model,
                reasoning_origin,
                requested_reasoning,
                is_codex,
                verify_tool_batches,
                responses_tool_seen: prepared.responses_tool_seen.clone(),
                redirected_without_replay,
                allow_stream_output,
            },
        ))
    }

    pub(super) fn allows_codex_stream_output(
        &self,
        url: &reqwest::Url,
        is_codex: bool,
        has_scope: bool,
    ) -> bool {
        is_codex
            && has_scope
            && self.official_codex_stream_output
            && url.as_str() == "https://chatgpt.com/backend-api/codex/responses"
    }

    fn read_responses_stream(
        &self,
        response: reqwest::Response,
        context: ResponsesStreamContext,
    ) -> StreamEventBox {
        let ResponsesStreamContext {
            wire_model,
            reasoning_origin,
            requested_reasoning,
            is_codex,
            verify_tool_batches,
            responses_tool_seen,
            redirected_without_replay,
            allow_stream_output,
        } = context;
        let reasoning_capable_model = crate::models::model_supports_reasoning(&wire_model);
        let reasoning_scope_setup_failed = self.reasoning_scope_setup_failed;
        let stream_idle_timeout = self.stream_idle_timeout;
        let byte_stream = response.bytes_stream();

        let stream = async_stream::stream! {
            use futures_util::StreamExt;

            // Emit synthetic MessageStart.
            yield Ok(StreamEvent::MessageStart {
                message: MessageResponse {
                    malformed_tool_arguments: None,
                    id: String::new(),
                    r#type: "message".to_string(),
                    role: "assistant".to_string(),
                    content: vec![],
                    model: wire_model.clone(),
                    stop_reason: None,
                    stop_sequence: None,
                    container: None,
                    usage: Usage::default(),
                },
            });

            let mut current_block_index: Option<u32> = None;
            // Whether reasoning text has already been emitted for the current
            // reasoning block. Used to insert a paragraph break between
            // consecutive summary parts, which the wire protocol delivers
            // back-to-back with no separator.
            let mut reasoning_text_emitted = false;
            let mut reasoning_items = 0usize;
            let mut verified_reasoning_items = 0usize;
            let mut response_used_reasoning = false;
            let mut response_reasoning_tokens = None;
            let mut opened_output_item: Option<(String, String)> = None;
            let mut current_tool_item = None;
            let mut tool_order_is_replayable = true;
            let mut verified_tool_response = false;
            let mut finalized_items = Vec::new();
            let mut terminal_output_disagrees = false;
            let mut codex_output = allow_stream_output.then(CodexStreamOutput::default);
            let mut awaiting_terminal_frame_end = false;
            let mut frame_event = None;
            let mut frame_has_data = false;
            let mut streamed_assistant_text = Some(String::new());
            let mut captured_reasoning = None;
            let mut mixed_replay_state = None;
            let mut completed_reasoning_parts: HashMap<(&'static str, usize), String> = HashMap::new();
            let mut completed_reasoning_bytes = 0usize;
            let mut last_reasoning_part_indices = [None; 2];
            let mut verified_text_tool_output = false;
            let mut saw_text_item = false;
            let mut saw_tool_call = false;
            let mut saw_unopened_tool_call = false;
            let mut call_ids = HashSet::new();
            let mut output_item_ids = HashSet::new();
            let mut buffered_tool_events = Vec::new();
            const MAX_BUFFERED_TOOL_BYTES: usize = 16 * 1024 * 1024;
            const MAX_SSE_BUFFER_BYTES: usize = MAX_BUFFERED_TOOL_BYTES;
            let mut tool_buffer_start = None;

            // Once a tool appears, retain its stream segment until the
            // complete response establishes a replayable tool turn.
            let mut usage_data: Option<Usage> = None;
            // Raw byte buffer: decode only COMPLETE lines (or the stream-end
            // tail) via the shared take_sse_line / flush_sse_line helpers so a
            // multi-byte UTF-8 char split across HTTP/2 DATA is never
            // corrupted to U+FFFD. Genuine invalid bytes fail closed.
            let mut buffer: Vec<u8> = Vec::new();
            let mut done = false;
            let mut ended = false;
            let mut content_block_counter: u32 = 0;
            let stream_start = std::time::Instant::now();
            let mut last_chunk_at = std::time::Instant::now();
            let mut bytes_received: usize = 0;

            tokio::pin!(byte_stream);

            while !done {
                if !ended {
                    match tokio::time::timeout(stream_idle_timeout, byte_stream.next()).await {
                        Ok(Some(Ok(chunk))) => {
                            let received = bytes_received.saturating_add(chunk.len());
                            if tool_buffer_start.is_some_and(|start| received - start > MAX_BUFFERED_TOOL_BYTES) {
                                yield Err(tool_continuation_unverified());
                                return;
                            }
                            if buffer.len().saturating_add(chunk.len()) > MAX_SSE_BUFFER_BYTES {
                                let error = if verify_tool_batches && (saw_tool_call || saw_unopened_tool_call) {
                                    tool_continuation_unverified()
                                } else {
                                    anyhow::anyhow!("Responses SSE buffer exceeded {MAX_SSE_BUFFER_BYTES} bytes")
                                };
                                yield Err(error);
                                return;
                            }
                            bytes_received = received;
                            last_chunk_at = std::time::Instant::now();
                            buffer.extend_from_slice(&chunk);
                        }
                        Ok(Some(Err(e))) => {
                            // A buffered native batch is already a response. Refuse it
                            // explicitly so the engine cannot treat this as a pre-response retry.
                            let error = if verify_tool_batches && (saw_tool_call || saw_unopened_tool_call) {
                                tool_continuation_unverified()
                            } else {
                                anyhow::anyhow!("Stream read error: {e}")
                            };
                            yield Err(error);
                            return;
                        }
                        Ok(None) => ended = true,
                        Err(_) => {
                            let error = if verify_tool_batches && (saw_tool_call || saw_unopened_tool_call) {
                                tool_continuation_unverified()
                            } else {
                                anyhow::anyhow!(super::stream_entry::idle_timeout_message(
                                    stream_idle_timeout,
                                    bytes_received,
                                    stream_start.elapsed(),
                                    last_chunk_at.elapsed(),
                                ))
                            };
                            yield Err(error);
                            return;
                        }
                    }
                }

                // Process complete SSE lines, and the unterminated tail at stream end.
                loop {
                    let line_start = bytes_received - buffer.len();
                    let raw_line = match next_raw_sse_line(&mut buffer, ended) {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(err) => {
                            let error = if verify_tool_batches && (saw_tool_call || saw_unopened_tool_call) {
                                tool_continuation_unverified()
                            } else {
                                anyhow::anyhow!("{err}")
                            };
                            yield Err(error);
                            return;
                        }
                    };

                    if raw_line.is_empty() {
                        if awaiting_terminal_frame_end {
                            done = true;
                            break;
                        }
                        frame_event = None;
                        frame_has_data = false;
                        continue;
                    }
                    if raw_line.starts_with(':') {
                        continue;
                    }
                    if awaiting_terminal_frame_end {
                        // Only a blank delimiter can close the single-data
                        // terminal frame. No earlier line can release tools.
                        verified_tool_response = false;
                        terminal_output_disagrees = true;
                        done = true;
                        break;
                    }
                    if verify_tool_batches
                        && let Some(label) = raw_line.strip_prefix("event:")
                    {
                        if frame_has_data || frame_event.is_some() {
                            codex_output = None;
                            tool_order_is_replayable = false;
                        } else {
                            frame_event = Some(label.strip_prefix(' ').unwrap_or(label).to_owned());
                        }
                        continue;
                    }

                    let line = raw_line.trim();
                    if raw_line.len() != raw_line.trim_start().len() {
                        codex_output = None;
                        tool_order_is_replayable = false;
                    }
                    if let Some(data) = extract_sse_data_value(line) {
                        if data == "[DONE]" {
                            done = true;
                            break;
                        }

                        let event: Value = match serde_json::from_str(data) {
                            Ok(v) => v,
                            Err(e) => {
                                codex_output = None;
                                tool_order_is_replayable = false;
                                logging::warn(format!(
                                    "Failed to parse Responses SSE event: {e}"
                                ));
                                continue;
                            }
                        };

                        let event_type =
                            event.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if frame_has_data
                            || frame_event.as_deref().is_some_and(|name| name != event_type)
                        {
                            codex_output = None;
                            tool_order_is_replayable = false;
                        }
                        frame_has_data = true;
                        if let Some(output) = codex_output.as_mut()
                            && output.observe(event_type, &event, data.len()).is_none()
                        {
                            codex_output = None;
                        }

                        match event_type {
                            "response.output_item.added" => {
                                if let Some(item) = event.get("item").filter(|item| item.is_object()) {
                                    let item_type = item
                                        .get("type")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    tool_order_is_replayable &= opened_output_item.is_none();
                                    opened_output_item = item.get("id").and_then(Value::as_str)
                                        .filter(|id| !id.is_empty() && id.trim() == *id)
                                        .map(|id| (id.to_owned(), item_type.to_owned()));
                                    if verify_tool_batches {
                                        tool_order_is_replayable &= opened_output_item.as_ref()
                                            .is_some_and(|(id, _)| output_item_ids.insert(id.clone()));
                                    }

                                    match item_type {
                                        "message" => {
                                            tool_order_is_replayable &= !saw_text_item && !saw_tool_call && current_block_index.is_none();
                                            saw_text_item = true;
                                            content_block_counter += 1;
                                            if let Some(event) = buffer_tool_event(
                                                verify_tool_batches && saw_tool_call,
                                                &mut buffered_tool_events,
                                                StreamEvent::ContentBlockStart {
                                                index: content_block_counter - 1,
                                                content_block: ContentBlockStart::Text {
                                                    text: String::new(),
                                                },
                                            },
                                            ) {
                                                yield Ok(event);
                                            }
                                            current_block_index =
                                                Some(content_block_counter - 1);
                                        }
                                        "function_call" => {
                                            if current_block_index.is_some() {
                                                tool_order_is_replayable = false;
                                            }
                                            if verify_tool_batches && !saw_tool_call {
                                                if bytes_received - line_start > MAX_BUFFERED_TOOL_BYTES {
                                                    yield Err(tool_continuation_unverified());
                                                    return;
                                                }
                                                tool_buffer_start = Some(line_start);
                                            }
                                            let call_id = item
                                                .get("call_id")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let item_id = item
                                                .get("id")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let name = item
                                                .get("name")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let tool_name = if verify_tool_batches {
                                                decode_delimited_tool_name(&name)
                                            } else {
                                                from_api_tool_name(&name)
                                            };
                                            if verify_tool_batches {
                                                tool_order_is_replayable &= !item_id.is_empty()
                                                    && !call_id.is_empty()
                                                    && !call_id.contains('|')
                                                    && call_ids.insert(call_id.clone());
                                            }
                                            current_tool_item = Some((item_id.clone(), call_id.clone(), name.clone()));
                                            saw_tool_call = true;
                                            if let Some(seen) = &responses_tool_seen {
                                                seen.store(true, std::sync::atomic::Ordering::Release);
                                            }
                                            // call_id and item_id are folded
                                            // into a composite tool-use id so
                                            // the function_call_output can be
                                            // routed back to the right call.
                                            let composite_id =
                                                format!("{call_id}|{item_id}");
                                            content_block_counter += 1;
                                            if let Some(event) = buffer_tool_event(
                                                verify_tool_batches && saw_tool_call,
                                                &mut buffered_tool_events,
                                                StreamEvent::ContentBlockStart {
                                                index: content_block_counter - 1,
                                                content_block:
                                                    ContentBlockStart::ToolUse {
                                                        id: composite_id,
                                                        name: tool_name,
                                                        input: json!({}),
                                                        caller: None,
                                                    thought_signature: None,
                                                },
                                            },
                                            ) {
                                                yield Ok(event);
                                            }
                                            current_block_index =
                                                Some(content_block_counter - 1);
                                        }
                                        "reasoning" => {
                                            tool_order_is_replayable &= !saw_text_item && !saw_tool_call && current_block_index.is_none();
                                            reasoning_items += 1;

                                            reasoning_text_emitted = false;
                                            content_block_counter += 1;
                                            if let Some(event) = buffer_tool_event(
                                                verify_tool_batches && saw_tool_call,
                                                &mut buffered_tool_events,
                                                StreamEvent::ContentBlockStart {
                                                index: content_block_counter - 1,
                                                content_block:
                                                    ContentBlockStart::Thinking {
                                                        thinking: String::new(),
                                                    },
                                            },
                                            ) {
                                                yield Ok(event);
                                            }
                                            current_block_index =
                                                Some(content_block_counter - 1);
                                        }
                                        // DeepSeek can run server-side web
                                        // search on this route, but Codewhale
                                        // does not yet replay `web_search_call`
                                        // items or their citations (the
                                        // offering keeps
                                        // `server_side_web_search: Unknown`).
                                        // Surface a visible notice instead of
                                        // dropping the item silently so the
                                        // user is not handed an ungrounded
                                        // answer with no explanation.
                                        "web_search_call" => {
                                            tool_order_is_replayable = false;
                                            content_block_counter += 1;
                                            if let Some(event) = buffer_tool_event(
                                                verify_tool_batches && saw_tool_call,
                                                &mut buffered_tool_events,
                                                StreamEvent::ContentBlockStart {
                                                index: content_block_counter - 1,
                                                content_block:
                                                    ContentBlockStart::Text {
                                                        text: "[Web search ran server-side; results are not replayed on this route.]".to_string(),
                                                    },
                                            },
                                            ) {
                                                yield Ok(event);
                                            }
                                            current_block_index =
                                                Some(content_block_counter - 1);
                                        }
                                        _ => tool_order_is_replayable = false,
                                    }
                                } else {
                                    tool_order_is_replayable = false;
                                }
                            }
                            "response.output_text.delta" => {
                                if let Some(delta_text) =
                                    event.get("delta").and_then(|d| d.as_str())
                                    && let Some(idx) = current_block_index
                                {
                                    if verify_tool_batches && !opened_output_item.as_ref().is_some_and(|(_, kind)| kind == "message") {
                                        tool_order_is_replayable = false;
                                    }
                                    if verify_tool_batches && let Some(text) = streamed_assistant_text.as_mut() {
                                        if text.len().saturating_add(delta_text.len()) <= MAX_MIXED_REPLAY_BYTES {
                                            text.push_str(delta_text);
                                        } else {
                                            streamed_assistant_text = None;
                                        }
                                    }
                                    if let Some(event) = buffer_tool_event(
                                        verify_tool_batches && saw_tool_call,
                                        &mut buffered_tool_events,
                                        StreamEvent::ContentBlockDelta {
                                        index: idx,
                                        delta: Delta::TextDelta {
                                            text: delta_text.to_string(),
                                        },
                                    },
                                    ) {
                                        yield Ok(event);
                                    }
                                }
                            }
                            "response.function_call_arguments.delta" => {
                                if verify_tool_batches {
                                    // The buffer is dispatched with the finalized arguments
                                    // from output_item.done, not intermediate deltas.
                                    continue;
                                }
                                if let Some(delta_text) =
                                    event.get("delta").and_then(|d| d.as_str())
                                    && let Some(idx) = current_block_index
                                    && let Some(event) = buffer_tool_event(
                                        verify_tool_batches && saw_tool_call,
                                        &mut buffered_tool_events,
                                        StreamEvent::ContentBlockDelta {
                                            index: idx,
                                            delta: Delta::InputJsonDelta {
                                                partial_json: delta_text.to_string(),
                                            },
                                        },
                                    )
                                {
                                    yield Ok(event);
                                }
                            }
                            "response.reasoning_summary_text.delta"
                            | "response.reasoning_text.delta" => {
                                if verify_tool_batches && !record_reasoning_event(
                                    event_type, &event, opened_output_item.as_ref(), finalized_items.len(),
                                    &mut last_reasoning_part_indices,
                                ) {
                                    tool_order_is_replayable = false;
                                }
                                if let Some(delta_text) =
                                    event.get("delta").and_then(|d| d.as_str())
                                    && let Some(idx) = current_block_index
                                {
                                    if !delta_text.is_empty() {
                                        reasoning_text_emitted = true;
                                    }
                                    if let Some(event) = buffer_tool_event(
                                        verify_tool_batches && saw_tool_call,
                                        &mut buffered_tool_events,
                                        StreamEvent::ContentBlockDelta {
                                        index: idx,
                                        delta: Delta::ThinkingDelta {
                                            thinking: delta_text.to_string(),
                                        },
                                    },
                                    ) {
                                        yield Ok(event);
                                    }
                                }
                            }
                            "response.reasoning_summary_part.done"
                            | "response.reasoning_summary_text.done"
                            | "response.reasoning_text.done" => {
                                if verify_tool_batches {
                                    let matches_item = record_reasoning_event(
                                        event_type, &event, opened_output_item.as_ref(), finalized_items.len(),
                                        &mut last_reasoning_part_indices,
                                    );
                                    if matches_item && let Some((field, index, text)) = completed_reasoning_part(event_type, &event) {
                                        if let Some(previous) = completed_reasoning_parts.get(&(field, index)) {
                                            tool_order_is_replayable &= previous == text;
                                        } else {
                                            // Both summary done events can describe the same
                                            // part. Bound retained parts instead of SSE envelopes.
                                            completed_reasoning_bytes = completed_reasoning_bytes
                                                .saturating_add(text.len())
                                                .saturating_add(std::mem::size_of::<(&str, usize, String)>());
                                            if completed_reasoning_bytes <= MAX_MIXED_REPLAY_BYTES {
                                                completed_reasoning_parts.insert((field, index), text.to_owned());
                                            } else {
                                                tool_order_is_replayable = false;
                                            }
                                        }
                                    } else {
                                        tool_order_is_replayable = false;
                                    }
                                }
                            }
                            "response.reasoning_summary_part.added" => {
                                if verify_tool_batches && !record_reasoning_event(
                                    event_type, &event, opened_output_item.as_ref(), finalized_items.len(),
                                    &mut last_reasoning_part_indices,
                                ) {
                                    tool_order_is_replayable = false;
                                }
                                // Consecutive summary parts arrive with no
                                // separator in the text deltas, so without a
                                // boundary they concatenate as
                                // "…done.**Next Phase**…". Insert a paragraph
                                // break before every part after the first.
                                if reasoning_text_emitted
                                    && let Some(idx) = current_block_index
                                    && let Some(event) = buffer_tool_event(
                                        verify_tool_batches && saw_tool_call,
                                        &mut buffered_tool_events,
                                        StreamEvent::ContentBlockDelta {
                                            index: idx,
                                            delta: Delta::ThinkingDelta {
                                                thinking: "\n\n".to_string(),
                                            },
                                        },
                                    )
                                {
                                    yield Ok(event);
                                }
                            }
                            "response.output_item.done" => {
                                if event.pointer("/item/type").and_then(Value::as_str) == Some("function_call")
                                    && current_tool_item.is_none()
                                {
                                    saw_unopened_tool_call = true;
                                    if let Some(seen) = &responses_tool_seen {
                                        seen.store(true, std::sync::atomic::Ordering::Release);
                                    }
                                }
                                let matching_item = event.get("item").filter(|item| {
                                    current_block_index.is_some() && opened_output_item.as_ref().is_some_and(|(id, kind)| {
                                        item.get("id").and_then(Value::as_str) == Some(id.as_str())
                                            && item.get("type").and_then(Value::as_str) == Some(kind.as_str())
                                    })
                                });
                                opened_output_item = None;
                                if verify_tool_batches {
                                    if let Some(item) = matching_item {
                                        for (field, index) in ["summary", "content"]
                                            .into_iter().zip(last_reasoning_part_indices)
                                        {
                                            tool_order_is_replayable &= index.is_none_or(|index| {
                                                item.get(field).and_then(Value::as_array)
                                                    .is_some_and(|parts| index < parts.len())
                                            });
                                        }
                                        tool_order_is_replayable &= completed_reasoning_parts.iter().all(
                                            |((field, index), text)| {
                                                item[*field].get(*index).and_then(|part| part["text"].as_str())
                                                    == Some(text.as_str())
                                            }
                                        );
                                        finalized_items.push(completed_item_fingerprint(item, is_codex));
                                    } else {
                                        tool_order_is_replayable = false;
                                    }
                                    completed_reasoning_parts.clear();
                                    completed_reasoning_bytes = 0;
                                    last_reasoning_part_indices = [None; 2];
                                }
                                if let Some((item_id, call_id, name)) = current_tool_item.take()
                                    && verify_tool_batches
                                {
                                    let finalized = completed_tool_arguments(&event, &item_id, &call_id, &name);
                                    if let (Some(index), Some(arguments)) = (current_block_index, finalized) {
                                        buffered_tool_events.push(StreamEvent::ContentBlockDelta {
                                            index,
                                            delta: Delta::InputJsonDelta { partial_json: arguments.to_owned() },
                                        });
                                    } else {
                                        tool_order_is_replayable = false;
                                    }
                                }
                                if let Some(idx) = current_block_index {
                                    if let (Some((provider, scope, model)), Some(item)) =
                                        (reasoning_origin.as_ref(), matching_item)
                                        && item.get("type").and_then(Value::as_str)
                                            == Some("reasoning")
                                    {
                                        match item
                                            .get("encrypted_content")
                                            .and_then(Value::as_str)
                                            .filter(|value| !value.is_empty())
                                        {
                                            Some(encrypted_content) if encrypted_content.len() > MAX_MIXED_REPLAY_BYTES => {
                                                tool_order_is_replayable = false;
                                                tracing::warn!("Responses encrypted reasoning item exceeded the replay byte limit");
                                            }
                                            Some(encrypted_content) => {
                                                let mut state = OpaqueReasoningState {
                                                    provider: provider.clone(),
                                                    api: "openai-responses".to_string(),
                                                    model: model.clone(),
                                                    id: item
                                                        .get("id")
                                                        .and_then(Value::as_str)
                                                        .map(str::to_string),
                                                    encrypted_content: encrypted_content.to_string(),
                                                    endpoint: None,
                                                };
                                                state.endpoint = scope.sign_item(&state);
                                                if state.endpoint.is_some() {
                                                    verified_reasoning_items += 1;
                                                    captured_reasoning = Some((idx, state.clone()));
                                                    if let Some(event) = buffer_tool_event(
                                                        verify_tool_batches && saw_tool_call,
                                                        &mut buffered_tool_events,
                                                        StreamEvent::ContentBlockDelta {
                                                            index: idx,
                                                            delta: Delta::ReasoningStateDelta { state },
                                                        },
                                                    ) {
                                                        yield Ok(event);
                                                    }
                                                } else {
                                                    tool_order_is_replayable = false;
                                                }
                                            }
                                            None => {
                                                // With `store:false` this item
                                                // cannot be replayed; its
                                                // paired tool calls would be
                                                // rejected on the next request.
                                                logging::warn(
                                                    "Responses reasoning item completed without encrypted_content; replay will omit it and its paired tool calls may be rejected by the provider",
                                                );
                                            }
                                        }
                                    }
                                    if let Some(event) = buffer_tool_event(
                                        verify_tool_batches && saw_tool_call,
                                        &mut buffered_tool_events,
                                        StreamEvent::ContentBlockStop { index: idx },
                                    ) {
                                        yield Ok(event);
                                    }
                                    current_block_index = None;
                                }
                            }
                            "response.completed" | "response.incomplete" => {
                                let terminal = event.pointer("/response/output");
                                let output = terminal.and_then(Value::as_array);
                                saw_unopened_tool_call |= !saw_tool_call && output.is_some_and(|items| {
                                    items.iter().any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
                                });
                                if saw_unopened_tool_call && let Some(seen) = &responses_tool_seen {
                                    seen.store(true, std::sync::atomic::Ordering::Release);
                                }
                                let completed = event_type == "response.completed"
                                    && event.pointer("/response/status").and_then(Value::as_str) == Some("completed");
                                let verified_output = if verify_tool_batches && completed && (saw_tool_call || saw_unopened_tool_call) {
                                    let output = verified_completed_output(
                                        terminal, &finalized_items, is_codex, codex_output.as_ref(),
                                    );
                                    verified_tool_response = output.is_some();
                                    terminal_output_disagrees = !verified_tool_response;
                                    output
                                } else {
                                    None
                                };
                                if verified_tool_response
                                    && saw_text_item
                                    && saw_tool_call
                                    && let Some(output) = verified_output
                                    && let Some(text) = streamed_assistant_text.as_deref()
                                {
                                    verified_text_tool_output =
                                        text_tool_output_matches_text(output, text, is_codex);
                                    if mixed_output_matches_text(output, text, is_codex)
                                        && let Some((index, mut state)) = captured_reasoning.take()
                                        && let Some((_, scope, _)) = reasoning_origin.as_ref()
                                        && let Some(proof) = scope.sign_mixed_output(&state, output)
                                    {
                                        state.endpoint = Some(proof);
                                        mixed_replay_state = Some((index, state));
                                    }
                                }
                                if let Some(resp) = event.get("response") {
                                    response_used_reasoning = resp.get("model").and_then(Value::as_str)
                                        .is_some_and(crate::models::model_supports_reasoning);
                                    if let Some(usage_val) = resp.get("usage") {
                                        // A positive assertion matters for safe replay even when
                                        // the gateway's totals make it unusable for billing.
                                        response_reasoning_tokens = usage_val
                                            .pointer("/output_tokens_details/reasoning_tokens")
                                            .and_then(Value::as_u64);
                                        response_used_reasoning |= response_reasoning_tokens.is_some_and(|tokens| tokens > 0);
                                        usage_data = Some(parse_responses_usage(usage_val));
                                    }
                                    // Usage also belongs to responses whose tools are refused.
                                    // Report it without releasing the terminal tool stop reason.
                                    let defer_tool_response = verify_tool_batches && (saw_tool_call || saw_unopened_tool_call);
                                    if defer_tool_response && let Some(usage) = usage_data.take() {
                                        yield Ok(StreamEvent::MessageDelta {
                                            delta: MessageDelta { stop_reason: None, stop_sequence: None },
                                            usage: Some(usage),
                                        });
                                    }
                                    if defer_tool_response && event_type == "response.incomplete" {
                                        let reason = match string_at(resp, "/incomplete_details/reason") {
                                            Some("max_output_tokens" | "max_tokens") => "max_output_tokens",
                                            Some("content_filter") => "content_filter",
                                            _ => "unknown",
                                        };
                                        tracing::warn!(reason, "Responses provider ended an incomplete native tool batch");
                                    }
                                    let stop_reason = responses_stop_reason(resp, saw_tool_call);
                                    if let Some(event) = buffer_tool_event(
                                        defer_tool_response,
                                        &mut buffered_tool_events,
                                        StreamEvent::MessageDelta {
                                        delta: MessageDelta {
                                            stop_reason: Some(stop_reason),
                                            stop_sequence: None,
                                        },
                                        usage: usage_data.take(),
                                    },
                                    ) {
                                        yield Ok(event);
                                    }
                                }
                                if saw_tool_call && verified_tool_response {
                                    awaiting_terminal_frame_end = true;
                                    continue;
                                }
                                // DeepSeek terminates semantic Responses
                                // streams with this event and deliberately does
                                // not send `data: [DONE]`.
                                done = true;
                                break;
                            }
                            "error" | "response.failed" => {
                                let failed_with_tool = event.pointer("/response/output")
                                    .and_then(Value::as_array)
                                    .is_some_and(|items| items.iter().any(|item| {
                                        item.get("type").and_then(Value::as_str) == Some("function_call")
                                    }));
                                if verify_tool_batches && (saw_tool_call || saw_unopened_tool_call || failed_with_tool) {
                                    if let Some(seen) = &responses_tool_seen {
                                        seen.store(true, std::sync::atomic::Ordering::Release);
                                    }
                                    if let Some(usage) = event.pointer("/response/usage").filter(|value| value.is_object()) {
                                        yield Ok(StreamEvent::MessageDelta {
                                            delta: MessageDelta { stop_reason: None, stop_sequence: None },
                                            usage: Some(parse_responses_usage(usage)),
                                        });
                                    }
                                    // A provider terminal error has the same
                                    // retry boundary as a failed stream read.
                                    yield Err(tool_continuation_unverified());
                                    return;
                                }
                                let (code, msg) = responses_event_error_details(&event);
                                let detail = format!("Responses API error [{code}]: {msg}");
                                yield Err(crate::error_taxonomy::provider_stream_error(&code, detail));
                                return;
                            }
                            _ => {
                                // Ignore unknown event types.
                            }
                        }
                    }
                }

                if ended {
                    break;
                }
                if !done && tool_buffer_start.is_some() {
                    // The engine can observe transport progress without receiving
                    // tool arguments or treating the response as dispatchable.
                    yield Ok(StreamEvent::Ping);
                }
            }

            if verify_tool_batches && (saw_tool_call || saw_unopened_tool_call) {
                if reasoning_origin.is_none() {
                    if redirected_without_replay {
                        tracing::warn!(
                            "Responses redirect fallback cannot establish replay provenance; native tools were skipped"
                        );
                    }
                    let error = tool_continuation_unverified();
                    let error = if redirected_without_replay || reasoning_scope_setup_failed {
                        error
                    } else {
                        error.context(crate::error_taxonomy::ResponsesReplayScopeMissing)
                    };
                    yield Err(error);
                    return;
                }
                // Interactive requests can carry a default effort even for
                // non-reasoning models. Explicit zero usage on such a response
                // can disprove that hint; absent usage remains inconclusive.
                let requires_reasoning = reasoning_capable_model || response_used_reasoning || reasoning_items > 0
                    || (requested_reasoning && response_reasoning_tokens != Some(0));
                // Stored assistant messages put thinking before all calls.
                // A response with multiple reasoning groups cannot be replayed
                // in its original order.
                if !done
                    || !verified_tool_response
                    || saw_unopened_tool_call
                    || current_block_index.is_some()
                    || !tool_order_is_replayable
                    || (requires_reasoning && (reasoning_items != 1 || verified_reasoning_items != 1))
                {
                    if terminal_output_disagrees {
                        tracing::warn!(
                            "Responses completed output is missing or disagrees with finalized output items; native tools were skipped"
                        );
                    }
                    yield Err(tool_continuation_unverified());
                    return;
                }
                if saw_text_item && requires_reasoning {
                    let Some((index, state)) = mixed_replay_state else {
                        yield Err(tool_continuation_unverified());
                        return;
                    };
                    // Complete the existing opaque block before any buffered
                    // native tool events can reach the dispatcher.
                    yield Ok(StreamEvent::ContentBlockDelta {
                        index,
                        delta: Delta::ReasoningStateDelta { state },
                    });
                } else if saw_text_item && !verified_text_tool_output {
                    yield Err(tool_continuation_unverified());
                    return;
                }
                for event in buffered_tool_events {
                    yield Ok(event);
                }
            }

            if !done {
                yield Err(anyhow::anyhow!(
                    "Responses API stream closed before a terminal response event or [DONE]"
                ));
                return;
            }

            // Emit MessageStop.
            yield Ok(StreamEvent::MessageStop);
        };

        Box::pin(stream)
    }

    /// Non-streaming Responses request: drive the streaming handler and fold
    /// its events into a single `MessageResponse`.
    ///
    /// The ChatGPT Codex backend only serves streaming responses, so the
    /// non-streaming entry point (`create_message`, used by `exec`) reuses the
    /// same wire path as the interactive stream rather than a second request
    /// shape.
    pub(super) async fn handle_responses_message(
        &self,
        prepared: &super::PreparedOutboundRequest,
    ) -> Result<MessageResponse> {
        let model = prepared.wire_model.clone();
        let stream = self.handle_responses_stream(prepared).await?;
        Self::collect_responses_message(stream, model).await
    }

    async fn collect_responses_message(
        mut stream: StreamEventBox,
        model: String,
    ) -> Result<MessageResponse> {
        use futures_util::StreamExt;
        let mut response = MessageResponse {
            malformed_tool_arguments: None,
            id: String::new(),
            r#type: "message".to_string(),
            role: "assistant".to_string(),
            content: Vec::new(),
            model,
            stop_reason: None,
            stop_sequence: None,
            container: None,
            usage: Usage::default(),
        };
        // Accumulated tool-call argument JSON, parallel to `response.content`.
        let mut tool_args: Vec<String> = Vec::new();

        while let Some(event) = stream.next().await {
            let event = match event {
                Ok(event) => event,
                Err(error)
                    if error
                        .downcast_ref::<ErrorEnvelope>()
                        .is_some_and(|envelope| {
                            envelope.code
                                == crate::error_taxonomy::RESPONSES_TOOL_CONTINUATION_UNVERIFIED
                        }) =>
                {
                    let receipt = crate::error_taxonomy::ResponsesRefusalReceipt {
                        id: response.id,
                        visible_text: response.content.into_iter().filter(|block| {
                            matches!(block, ContentBlock::Text { text, .. } if !text.trim().is_empty())
                        }).collect(),
                        usage: response.usage,
                    };
                    return Err(error.context(receipt));
                }
                Err(error) => return Err(error),
            };
            match event {
                StreamEvent::MessageStart { message } => {
                    response.id = message.id;
                    response.usage = message.usage;
                }
                StreamEvent::ContentBlockStart { content_block, .. } => {
                    let block = match content_block {
                        ContentBlockStart::Text { text } => ContentBlock::Text {
                            text,
                            cache_control: None,
                        },
                        ContentBlockStart::Thinking { thinking } => ContentBlock::Thinking {
                            thinking,
                            signature: None,
                            state: None,
                            redacted_data: None,
                            reasoning_details: None,
                        },
                        // Redacted thinking does not occur on Responses
                        // routes (encrypted reasoning rides the reasoning
                        // item's `encrypted_content` instead); keep the
                        // match total without inventing a block shape.
                        ContentBlockStart::RedactedThinking { .. } => {
                            continue;
                        }
                        ContentBlockStart::ToolUse {
                            id,
                            name,
                            input,
                            caller,
                            thought_signature,
                        } => ContentBlock::ToolUse {
                            id,
                            name,
                            input,
                            caller,
                            thought_signature,
                        },
                        ContentBlockStart::ServerToolUse { id, name, input } => {
                            ContentBlock::ServerToolUse { id, name, input }
                        }
                    };
                    response.content.push(block);
                    tool_args.push(String::new());
                }
                StreamEvent::ContentBlockDelta { index, delta } => {
                    let i = index as usize;
                    match delta {
                        Delta::TextDelta { text } => {
                            if let Some(ContentBlock::Text { text: existing, .. }) =
                                response.content.get_mut(i)
                            {
                                existing.push_str(&text);
                            }
                        }
                        Delta::ThinkingDelta { thinking } => {
                            if let Some(ContentBlock::Thinking {
                                thinking: existing, ..
                            }) = response.content.get_mut(i)
                            {
                                existing.push_str(&thinking);
                            }
                        }
                        Delta::InputJsonDelta { partial_json } => {
                            if let Some(buf) = tool_args.get_mut(i) {
                                buf.push_str(&partial_json);
                            }
                        }
                        Delta::SignatureDelta { .. } => {
                            // Anthropic-native signature deltas never occur on
                            // the Responses bridge (#3014).
                        }
                        Delta::ToolThoughtSignatureDelta { .. } => {
                            // Google compat-route signatures never occur on
                            // the Responses bridge.
                        }
                        Delta::ReasoningStateDelta { state } => {
                            if let Some(ContentBlock::Thinking {
                                state: existing, ..
                            }) = response.content.get_mut(i)
                            {
                                *existing = Some(state);
                            }
                        }
                        Delta::ReasoningDetailsDelta { .. } => {
                            // OpenRouter chat-route details never occur on
                            // the Responses bridge.
                        }
                    }
                }
                StreamEvent::ContentBlockStop { index } => {
                    let i = index as usize;
                    if let Some(buf) = tool_args.get(i)
                        && !buf.trim().is_empty()
                        && let Ok(parsed) = serde_json::from_str::<Value>(buf)
                        && let Some(ContentBlock::ToolUse { input, .. }) =
                            response.content.get_mut(i)
                    {
                        *input = parsed;
                    }
                }
                StreamEvent::MessageDelta { delta, usage } => {
                    if let Some(stop_reason) = delta.stop_reason {
                        response.stop_reason = Some(stop_reason);
                    }
                    if let Some(usage) = usage {
                        response.usage = usage;
                    }
                }
                StreamEvent::MessageStop => break,
                _ => {}
            }
        }

        Ok(response)
    }
}

pub(super) fn responses_tool_output(content: &str, content_blocks: Option<&[Value]>) -> Value {
    let (images, omitted) = crate::image_attach::provider_tool_result_image_refs(content_blocks);
    let content = crate::image_attach::tool_result_text_with_omission(content, omitted);
    if images.is_empty() {
        return json!(content);
    }
    let mut output = Vec::with_capacity(images.len() + 1);
    if !content.is_empty() {
        output.push(json!({ "type": "input_text", "text": content }));
    }
    output.extend(images.into_iter().map(|(mime_type, data)| {
        json!({
            "type": "input_image",
            "image_url": format!("data:{mime_type};base64,{data}"),
            "detail": "auto",
        })
    }));
    json!(output)
}

/// Whether an assistant message carries tool calls.
fn message_has_tool_calls(msg: &crate::models::Message) -> bool {
    msg.content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
}

fn can_replay_reasoning(
    state: &OpaqueReasoningState,
    provider_tag: &str,
    scope: &str,
    model: &str,
) -> bool {
    !scope.is_empty()
        && state.provider == provider_tag
        && state.api == "openai-responses"
        && state.model == model
        && state.endpoint.as_deref() == Some(scope)
}

fn message_thinking_requires_replay(msg: &crate::models::Message) -> bool {
    msg.content
        .iter()
        .any(|block| matches!(block, ContentBlock::Thinking { state: Some(_), .. }))
}

fn message_has_replayable_reasoning(
    msg: &crate::models::Message,
    reasoning_provider_tag: &str,
    reasoning_endpoint_fingerprint: &str,
    model: &str,
) -> bool {
    let mut chain = msg.content.iter().filter(|block| {
        matches!(
            block,
            ContentBlock::Thinking { state: Some(_), .. } | ContentBlock::ToolUse { .. }
        )
    });
    // The one verified opaque item must precede every call it accompanies.
    matches!(chain.next(), Some(ContentBlock::Thinking {
        state: Some(state), redacted_data: None, ..
    }) if can_replay_reasoning(state, reasoning_provider_tag, reasoning_endpoint_fingerprint, model))
        && chain.all(|block| matches!(block, ContentBlock::ToolUse { .. }))
}

fn buffer_tool_event(
    defer: bool,
    pending: &mut Vec<StreamEvent>,
    event: StreamEvent,
) -> Option<StreamEvent> {
    if defer {
        pending.push(event);
        None
    } else {
        Some(event)
    }
}

fn completed_tool_arguments<'a>(
    event: &'a Value,
    item_id: &str,
    call_id: &str,
    name: &str,
) -> Option<&'a str> {
    let item = event.get("item")?;
    if item.get("id").and_then(Value::as_str) != Some(item_id)
        || item.get("type").and_then(Value::as_str) != Some("function_call")
        || item.get("call_id").and_then(Value::as_str) != Some(call_id)
        || item.get("name").and_then(Value::as_str) != Some(name)
        || name.is_empty()
        || call_id.trim() != call_id
        || name.trim() != name
        || to_api_tool_name(&decode_delimited_tool_name(name)) != name
        || item
            .get("status")
            .is_some_and(|status| status.as_str() != Some("completed"))
    {
        return None;
    }
    let arguments = item.get("arguments")?.as_str()?;
    serde_json::from_str::<Value>(arguments)
        .ok()
        .is_some_and(|value| value.is_object())
        .then_some(arguments)
}

/// Witness for a directly authenticated Codex response that omits the output echo.
/// Any gap, unexpected event, unmatched item, or over-budget capture disables it.
#[derive(Default)]
struct CodexStreamOutput {
    next_sequence: u64,
    response_id: Option<String>,
    open_item_id: Option<String>,
    finished_tool_arguments: Option<Value>,
    finished_text: Vec<(usize, String)>,
    items: Vec<Value>,
    captured_bytes: usize,
    completed: bool,
}

impl CodexStreamOutput {
    fn observe(&mut self, kind: &str, event: &Value, frame_bytes: usize) -> Option<()> {
        if self.completed {
            return None;
        }
        if event
            .get("safety_buffering")
            .is_some_and(|value| value != false)
        {
            return None;
        }
        if event.get("sequence_number").is_none() && self.is_out_of_band(kind, event) {
            return Some(());
        }
        if event["sequence_number"].as_u64()? != self.next_sequence {
            return None;
        }
        self.next_sequence = self.next_sequence.checked_add(1)?;
        if self.next_sequence == 1 {
            let id = event.pointer("/response/id")?.as_str()?;
            if kind != "response.created"
                || id.is_empty()
                || event
                    .get("response_id")
                    .is_some_and(|value| value.as_str() != Some(id))
            {
                return None;
            }
            self.response_id = Some(id.to_owned());
            return Some(());
        }

        let response_id = self.response_id.as_deref()?;
        if event
            .get("response_id")
            .is_some_and(|id| id.as_str() != Some(response_id))
        {
            return None;
        }
        match kind {
            "response.metadata" => {
                if event["response_id"].as_str() != Some(response_id)
                    || !only_item_fields(
                        event,
                        &["type", "sequence_number", "response_id", "metadata"],
                    )
                    || !only_item_fields(
                        &event["metadata"],
                        &["openai_chatgpt_moderation_metadata"],
                    )
                {
                    return None;
                }
                let moderation = &event["metadata"]["openai_chatgpt_moderation_metadata"];
                if !only_item_fields(moderation, &["prompt"])
                    || !moderation["prompt"].as_object().is_some_and(|layers| {
                        layers.values().all(|layer| {
                            layer.get("outputs").is_none_or(|outputs| {
                                outputs.as_array().is_some_and(|outputs| {
                                    outputs.iter().all(|entry| entry["is_blocked"] == false)
                                })
                            })
                        })
                    })
                {
                    return None;
                }
            }
            "response.in_progress" | "response.completed" => {
                if event.pointer("/response/id")?.as_str()? != response_id
                    || self.open_item_id.is_some()
                {
                    return None;
                }
                if kind == "response.completed" {
                    if event.pointer("/response/status").and_then(Value::as_str)
                        != Some("completed")
                    {
                        return None;
                    }
                    self.completed = true;
                }
            }
            "response.output_item.added" => {
                if self.open_item_id.is_some() || !self.is_next_item(event) {
                    return None;
                }
                let id = event.pointer("/item/id")?.as_str()?;
                self.open_item_id = Some(id.to_owned());
            }
            "response.output_item.done" => {
                let item = event.get("item")?;
                if !self.is_next_item(event)
                    || item.get("id")?.as_str()? != self.open_item_id.as_deref()?
                    || !completed_item_status(item)
                {
                    return None;
                }
                self.reserve(frame_bytes)?;
                if let Some(arguments) = self.finished_tool_arguments.take()
                    && (item["type"] != "function_call"
                        || serde_json::from_str::<Value>(item["arguments"].as_str()?).ok()?
                            != arguments)
                {
                    return None;
                }
                for (index, text) in self.finished_text.drain(..) {
                    let part = item["content"].get(index)?;
                    if item["type"] != "message"
                        || part["type"] != "output_text"
                        || part["text"].as_str()? != text
                    {
                        return None;
                    }
                }
                self.open_item_id = None;
                self.items.push(item.clone());
            }
            "response.function_call_arguments.done" => {
                if !self.is_next_item(event)
                    || event["item_id"].as_str()? != self.open_item_id.as_deref()?
                    || self.finished_tool_arguments.is_some()
                {
                    return None;
                }
                self.reserve(frame_bytes)?;
                let arguments: Value = serde_json::from_str(event["arguments"].as_str()?).ok()?;
                if !arguments.is_object() {
                    return None;
                }
                self.finished_tool_arguments = Some(arguments);
            }
            "response.output_text.done" | "response.content_part.done" => {
                if !self.matches_open_item(event) {
                    return None;
                }
                let index = usize::try_from(event["content_index"].as_u64()?).ok()?;
                let text = if kind == "response.output_text.done" {
                    if !empty_text_metadata(event) {
                        return None;
                    }
                    event["text"].as_str()?
                } else {
                    let part = &event["part"];
                    if part["type"] != "output_text"
                        || !only_item_fields(part, &["type", "text", "annotations", "logprobs"])
                        || !empty_text_metadata(part)
                    {
                        return None;
                    }
                    part["text"].as_str()?
                };
                self.reserve(frame_bytes)?;
                self.finished_text.push((index, text.to_owned()));
            }
            "response.content_part.added"
            | "response.output_text.delta"
            | "response.function_call_arguments.delta"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done" => {
                if !self.matches_open_item(event)
                    || (kind == "response.function_call_arguments.delta"
                        && self.finished_tool_arguments.is_some())
                {
                    return None;
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn reserve(&mut self, frame_bytes: usize) -> Option<()> {
        self.captured_bytes = self.captured_bytes.checked_add(frame_bytes)?;
        (self.captured_bytes <= MAX_MIXED_REPLAY_BYTES).then_some(())
    }

    fn matches_open_item(&self, event: &Value) -> bool {
        self.is_next_item(event)
            && self
                .open_item_id
                .as_deref()
                .is_some_and(|id| event["item_id"].as_str() == Some(id))
    }

    fn is_next_item(&self, event: &Value) -> bool {
        event["output_index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            == Some(self.items.len())
    }

    fn is_out_of_band(&self, kind: &str, event: &Value) -> bool {
        // The official transport may send these notifications outside the
        // numbered response. Accept only their non-output envelope shapes.
        match kind {
            "keepalive" => only_item_fields(event, &["type"]),
            "codex.rate_limits" if self.next_sequence == 0 => {
                only_item_fields(
                    event,
                    &[
                        "type",
                        "plan_type",
                        "rate_limits",
                        "additional_rate_limits",
                        "credits",
                        "rate_limit_id",
                        "limit_name",
                    ],
                ) && event["rate_limits"].is_object()
            }
            "codex.response.metadata" if self.next_sequence == 0 => {
                only_item_fields(event, &["type", "headers"])
                    && event["headers"].as_object().is_some_and(|headers| {
                        headers.iter().all(|(name, value)| {
                            ["x-models-etag", "x-codex-turn-state", "openai-model"]
                                .iter()
                                .any(|header| header.eq_ignore_ascii_case(name))
                                && value.is_string()
                        })
                    })
            }
            _ => false,
        }
    }
}

fn verified_completed_output<'a>(
    terminal: Option<&'a Value>,
    finalized_items: &[String],
    is_codex: bool,
    codex_output: Option<&'a CodexStreamOutput>,
) -> Option<&'a [Value]> {
    if let Some(items) = terminal.and_then(Value::as_array)
        && !items.is_empty()
    {
        return items
            .iter()
            .map(|item| completed_item_fingerprint(item, is_codex))
            .eq(finalized_items.iter().cloned())
            .then_some(items.as_slice());
    }
    let stream = codex_output?;
    (is_codex
        && stream.completed
        && stream.items.len() == finalized_items.len()
        && !stream.items.is_empty()
        && terminal
            .is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty)))
    .then_some(stream.items.as_slice())
}

// Hash canonical JSON directly from borrowed values. Object sorting allocates
// only references to the fields; large reasoning strings and tool arguments
// never need a cloned Value tree or a second serialized string.
#[derive(Clone, Copy)]
enum FingerprintShape {
    Item { is_codex: bool },
    AssistantContent,
    ContentPart,
    Plain,
}

struct FingerprintValue<'a> {
    value: &'a Value,
    shape: FingerprintShape,
}

impl FingerprintValue<'_> {
    fn omit_field(&self, field: &str, value: &Value) -> bool {
        let empty_array = value.as_array().is_some_and(Vec::is_empty);
        match self.shape {
            FingerprintShape::Item { is_codex } => {
                let reasoning = self.value["type"] == "reasoning";
                let assistant =
                    self.value["type"] == "message" && self.value["role"] == "assistant";
                (field == "status"
                    && value == "completed"
                    && (reasoning || assistant || self.value["type"] == "function_call"))
                    || (assistant && field == "phase" && value.is_null())
                    || (reasoning && field == "summary" && empty_array)
                    || (reasoning && field == "content" && (value.is_null() || empty_array))
                    || (assistant && is_codex && is_null_codex_assistant_metadata(field, value))
            }
            FingerprintShape::ContentPart => {
                self.value["type"] == "output_text"
                    && matches!(field, "annotations" | "logprobs")
                    && empty_array
            }
            FingerprintShape::AssistantContent | FingerprintShape::Plain => false,
        }
    }
}

impl serde::Serialize for FingerprintValue<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};

        match self.value {
            Value::Object(fields) => {
                let mut entries: Vec<_> = fields
                    .iter()
                    .filter(|(field, value)| !self.omit_field(field, value))
                    .collect();
                entries.sort_unstable_by_key(|(field, _)| *field);
                let assistant = matches!(self.shape, FingerprintShape::Item { .. })
                    && self.value["type"] == "message"
                    && self.value["role"] == "assistant";
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (field, value) in entries {
                    let shape = if assistant && field == "content" {
                        FingerprintShape::AssistantContent
                    } else {
                        FingerprintShape::Plain
                    };
                    map.serialize_entry(field, &FingerprintValue { value, shape })?;
                }
                map.end()
            }
            Value::Array(items) => {
                let shape = if matches!(self.shape, FingerprintShape::AssistantContent) {
                    FingerprintShape::ContentPart
                } else {
                    FingerprintShape::Plain
                };
                let mut sequence = serializer.serialize_seq(Some(items.len()))?;
                for value in items {
                    sequence.serialize_element(&FingerprintValue { value, shape })?;
                }
                sequence.end()
            }
            value => serde::Serialize::serialize(value, serializer),
        }
    }
}

struct FingerprintWriter(ring::digest::Context);

impl std::io::Write for FingerprintWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn completed_item_fingerprint(item: &Value, is_codex: bool) -> String {
    let mut digest = FingerprintWriter(ring::digest::Context::new(&ring::digest::SHA256));
    serde_json::to_writer(
        &mut digest,
        &FingerprintValue {
            value: item,
            shape: FingerprintShape::Item { is_codex },
        },
    )
    .expect("serializing a JSON value into the digest writer is infallible");
    crate::hashing::hex_bytes(digest.0.finish().as_ref())
}

fn mixed_output_matches_text(output: &[Value], text: &str, is_codex: bool) -> bool {
    let [reasoning, assistant_output @ ..] = output else {
        return false;
    };
    if reasoning["type"] != "reasoning"
        || !only_item_fields(
            reasoning,
            &[
                "type",
                "id",
                "encrypted_content",
                "summary",
                "content",
                "status",
            ],
        )
        || !completed_item_status(reasoning)
        || !reasoning.get("summary").is_none_or(|summary| {
            summary.as_array().is_some_and(|parts| {
                parts
                    .iter()
                    .all(|part| is_reasoning_text_part(part, "summary_text"))
            })
        })
        || !reasoning.get("content").is_none_or(|value| {
            value.is_null()
                || value.as_array().is_some_and(|parts| {
                    parts
                        .iter()
                        .all(|part| is_reasoning_text_part(part, "reasoning_text"))
                })
        })
    {
        return false;
    }
    text_tool_output_matches_text(assistant_output, text, is_codex)
}

fn text_tool_output_matches_text(output: &[Value], text: &str, is_codex: bool) -> bool {
    let [message, tools @ ..] = output else {
        return false;
    };
    if message["type"] != "message"
        || message["role"] != "assistant"
        || !message.as_object().is_some_and(|fields| {
            fields.iter().all(|(field, value)| {
                matches!(
                    field.as_str(),
                    "type" | "id" | "role" | "content" | "phase" | "status"
                ) || (is_codex && is_null_codex_assistant_metadata(field, value))
            })
        })
        || !completed_item_status(message)
        || !message.get("phase").is_none_or(|phase| {
            phase.is_null()
                || matches!(phase.as_str(), Some("commentary" | "final_answer"))
                || (is_codex && phase == "partial_answer")
        })
        || tools.is_empty()
        || tools.iter().any(|tool| {
            tool["type"] != "function_call"
                || !only_item_fields(
                    tool,
                    &["type", "id", "call_id", "name", "arguments", "status"],
                )
        })
        || text.trim().is_empty()
    {
        return false;
    }
    message["content"].as_array().is_some_and(|parts| {
        parts.iter().try_fold(text, |rest, part| {
            if part["type"] != "output_text"
                || !only_item_fields(part, &["type", "text", "annotations", "logprobs"])
                || !empty_text_metadata(part)
            {
                return None;
            }
            rest.strip_prefix(part["text"].as_str()?)
        }) == Some("")
    })
}

fn empty_text_metadata(part: &Value) -> bool {
    ["annotations", "logprobs"].into_iter().all(|field| {
        part.get(field)
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
    })
}

fn only_item_fields(item: &Value, allowed: &[&str]) -> bool {
    item.as_object()
        .is_some_and(|object| object.keys().all(|key| allowed.contains(&key.as_str())))
}

fn is_null_codex_assistant_metadata(field: &str, value: &Value) -> bool {
    value.is_null()
        && matches!(
            field,
            "encrypted_content" | "internal_chat_message_metadata_passthrough"
        )
}

fn completed_item_status(item: &Value) -> bool {
    item.get("status")
        .is_none_or(|status| status == "completed")
}

fn is_reasoning_text_part(part: &Value, kind: &str) -> bool {
    part["type"] == kind && part["text"].is_string() && only_item_fields(part, &["type", "text"])
}

fn record_reasoning_event(
    kind: &str,
    event: &Value,
    open_item: Option<&(String, String)>,
    output_index: usize,
    last_part_indices: &mut [Option<usize>; 2],
) -> bool {
    let Some((id, item_type)) = open_item else {
        return false;
    };
    if item_type != "reasoning"
        || !event
            .get("item_id")
            .is_none_or(|value| value.as_str() == Some(id.as_str()))
        || !event.get("output_index").is_none_or(|value| {
            value.as_u64().and_then(|index| usize::try_from(index).ok()) == Some(output_index)
        })
    {
        return false;
    }
    let summary = kind.starts_with("response.reasoning_summary_");
    let index_key = if summary {
        "summary_index"
    } else {
        "content_index"
    };
    if let Some(index) = event.get(index_key) {
        let Some(index) = index.as_u64().and_then(|index| usize::try_from(index).ok()) else {
            return false;
        };
        let furthest = &mut last_part_indices[if summary { 0 } else { 1 }];
        *furthest = Some(furthest.map_or(index, |previous| previous.max(index)));
    }
    match kind {
        "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
            is_reasoning_text_part(&event["part"], "summary_text")
        }
        "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
            event["text"].is_string()
        }
        _ => event["delta"].is_string(),
    }
}

fn completed_reasoning_part<'a>(
    kind: &str,
    event: &'a Value,
) -> Option<(&'static str, usize, &'a str)> {
    let (field, index_key, text) = match kind {
        "response.reasoning_summary_part.done" => {
            ("summary", "summary_index", &event["part"]["text"])
        }
        "response.reasoning_summary_text.done" => ("summary", "summary_index", &event["text"]),
        _ => ("content", "content_index", &event["text"]),
    };
    let index = usize::try_from(event[index_key].as_u64()?).ok()?;
    Some((field, index, text.as_str()?))
}

fn replay_mixed_output(
    content: &[ContentBlock],
    scope: &ReplayScope,
    provider: &str,
    model: &str,
    is_codex: bool,
) -> Option<(Vec<Value>, usize)> {
    let [
        ContentBlock::Thinking {
            state: Some(state),
            redacted_data: None,
            ..
        },
        ContentBlock::Text { text, .. },
        tools @ ..,
    ] = content
    else {
        return None;
    };
    if state.provider != provider || state.api != "openai-responses" || state.model != model {
        return None;
    }
    let (output, output_bytes) = scope.verified_mixed_output(state)?;
    if !mixed_output_matches_text(&output, text, is_codex)
        || output[0]["id"].as_str() != state.id.as_deref()
        || output[0]["encrypted_content"].as_str() != Some(&state.encrypted_content)
        || output.len() - 2 != tools.len()
    {
        return None;
    }
    for (item, tool) in output[2..].iter().zip(tools) {
        let ContentBlock::ToolUse {
            id, name, input, ..
        } = tool
        else {
            return None;
        };
        let (call_id, item_id) = parse_tool_use_id(id);
        let arguments: Value = serde_json::from_str(item["arguments"].as_str()?).ok()?;
        if item["call_id"].as_str() != Some(&call_id)
            || item["id"].as_str() != Some(&item_id)
            || item["name"].as_str() != Some(&to_api_tool_name(name))
            || arguments != *input
        {
            return None;
        }
    }
    Some((output, output_bytes))
}

pub(crate) fn tool_continuation_unverified() -> anyhow::Error {
    ErrorEnvelope::new(
        ErrorCategory::Tool,
        ErrorSeverity::Error,
        false,
        crate::error_taxonomy::RESPONSES_TOOL_CONTINUATION_UNVERIFIED,
        // Fallback for surfaces that do not run the engine's localized
        // replacement; kept word-identical to the en locale copy so every
        // surface shows the same sentence for this code.
        "Tool call skipped because this Responses route could not verify that the tool turn can continue.",
    ).into()
}

/// Convert Codewhale messages to Responses API input items.
///
/// `reasoning_provider_tag` scopes opaque-reasoning replay to the endpoint
/// that minted the state; see [`build_responses_body_for_provider`].
/// Pairing integrity: with `store:false`, a `function_call` item needs the
/// encrypted `reasoning` item that produced it replayed ahead of it, and a
/// `reasoning` item needs the item(s) it produced to follow it — the docs'
/// rule is completeness plus original positions ("all items between the last
/// user message and your function call output are passed into the next
/// response untouched"), and the API rejects a reasoning item whose
/// following item is missing. When a message's reasoning is unusable on
/// this route (captured on a different model, endpoint tag or fingerprint,
/// or by a build that did not capture it), its whole tool chain — reasoning,
/// function calls, and their outputs — is dropped instead of shipping a
/// request the API rejects outright.
#[cfg(test)]
pub(super) fn convert_messages_to_responses_input(
    request: &MessageRequest,
    provider: ApiProvider,
    reasoning_provider_tag: &str,
    reasoning_endpoint_fingerprint: &str,
) -> Vec<Value> {
    scoped_responses_input(
        request,
        provider,
        reasoning_provider_tag,
        reasoning_endpoint_fingerprint,
        None,
    )
    .0
}

fn scoped_responses_input(
    request: &MessageRequest,
    provider: ApiProvider,
    reasoning_provider_tag: &str,
    reasoning_endpoint_fingerprint: &str,
    scope: Option<&ReplayScope>,
) -> (Vec<Value>, usize, bool) {
    let is_deepseek = matches!(provider, ApiProvider::Deepseek | ApiProvider::DeepseekCN);
    // Replay rides the same predicate that sends the `include`: a provider
    // whose body omits `include: ["reasoning.encrypted_content"]` (DeepSeek's
    // plain `reasoning_text`, Concentrate's documented-fields contract) must
    // never receive an encrypted replay item either, so the replay gate
    // cannot drift from the include gate.
    let replays_encrypted_reasoning = responses_route_sends_encrypted_reasoning_include(provider);
    // Hoisted: the reasoning-capability lookup lowercases and consults the
    // catalog, and the loop would otherwise repeat it per assistant message.
    let reasoning_capable_model = crate::models::model_supports_reasoning(&request.model);
    let mut items = Vec::new();
    let mut orphaned_tool_ids: HashSet<String> = HashSet::new();
    let mut dropped_chains: usize = 0;
    let mut legacy_images_omitted = false;
    let mut extra_mixed_replay_tokens = 0usize;

    for msg in &request.messages {
        // Channel selection lives in the shared placement table; this adapter
        // owns only the shape of each channel's items.
        let placement = role_placement(&msg.role, WireDialect::OpenAiResponses);
        match placement {
            RolePlacement::User => {
                let mut content_items = Vec::new();
                let mut blocks = msg.content.as_slice();
                while let Some((block, rest)) = blocks.split_first() {
                    blocks = rest;
                    match block {
                        ContentBlock::Text { text, .. } => {
                            content_items.push(json!({
                                "type": "input_text",
                                "text": text,
                            }));
                        }
                        ContentBlock::ImageUrl { image_url } => {
                            content_items.push(json!({
                                "type": "input_image",
                                "image_url": image_url.url,
                            }));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            content_blocks,
                            ..
                        } => {
                            if !content_items.is_empty() {
                                items.push(json!({
                                    "type": "message",
                                    "role": "user",
                                    "content": content_items,
                                }));
                                content_items = Vec::new();
                            }
                            let (call_id, _item_id) = parse_tool_use_id(tool_use_id);
                            if orphaned_tool_ids.contains(tool_use_id.as_str()) {
                                let remaining =
                                    crate::image_attach::ambiguous_legacy_image_triplets(blocks);
                                if remaining.len() != blocks.len() {
                                    legacy_images_omitted = true;
                                    blocks = remaining;
                                }
                                continue;
                            }
                            items.push(json!({
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": responses_tool_output(content, content_blocks.as_deref()),
                            }));
                        }
                        _ => {}
                    }
                }
                if !content_items.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content_items,
                    }));
                }
            }
            RolePlacement::Assistant | RolePlacement::InterruptedAssistant => {
                orphaned_tool_ids.clear();
                if replays_encrypted_reasoning
                    && placement == RolePlacement::Assistant
                    && let Some(scope) = scope
                    && let Some((output, output_bytes)) = replay_mixed_output(
                        &msg.content,
                        scope,
                        reasoning_provider_tag,
                        &request.model,
                        provider == ApiProvider::OpenaiCodex,
                    )
                {
                    let additional = output_bytes
                        .div_ceil(4)
                        .saturating_sub(crate::compaction::estimate_tokens_for_message(msg, true));
                    extra_mixed_replay_tokens =
                        extra_mixed_replay_tokens.saturating_add(additional);
                    items.extend(output);
                    continue;
                }
                // Tool calls whose producing reasoning is not replayable on
                // this route would ship as orphaned `function_call` items —
                // an automatic 400 on reasoning models. Drop the whole chain
                // instead; the tool outputs are filtered out of the following
                // user/tool messages by their full composite identity. The gate applies
                // to reasoning-capable request models and to any stored
                // message that carries opaque reasoning — a `function_call`
                // produced by a reasoning response needs its reasoning item
                // replayed ahead of it no matter which model is answering
                // now — and only on routes that capture at all: a route whose
                // requests carry no `include` can never satisfy the replay
                // check, so gating there would erase history the route
                // itself accepts.
                let mut chain_dropped = false;
                if replays_encrypted_reasoning
                    && message_has_tool_calls(msg)
                    && (reasoning_capable_model || message_thinking_requires_replay(msg))
                    && (msg
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::Text { .. }))
                        || !message_has_replayable_reasoning(
                            msg,
                            reasoning_provider_tag,
                            reasoning_endpoint_fingerprint,
                            &request.model,
                        ))
                {
                    chain_dropped = true;
                    dropped_chains += 1;
                    for block in &msg.content {
                        if let ContentBlock::ToolUse { id, .. } = block {
                            orphaned_tool_ids.insert(id.clone());
                        }
                    }
                }
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text, .. } => {
                            let text = if placement == RolePlacement::InterruptedAssistant {
                                format!(
                                    "{}{}",
                                    crate::models::INTERRUPTED_ASSISTANT_CONTEXT_PREFIX,
                                    text
                                )
                            } else {
                                text.clone()
                            };
                            items.push(json!({
                                "type": "message",
                                "role": "assistant",
                                "content": [{
                                    "type": "output_text",
                                    "text": text,
                                }],
                            }));
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => {
                            if chain_dropped {
                                continue;
                            }
                            let (call_id, item_id) = parse_tool_use_id(id);
                            let mut item = json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": to_api_tool_name(name),
                                "arguments": serde_json::to_string(input).unwrap_or_default(),
                            });
                            if replays_encrypted_reasoning && !item_id.is_empty() {
                                item["id"] = json!(item_id);
                            }
                            items.push(item);
                        }
                        ContentBlock::Thinking {
                            thinking,
                            state,
                            redacted_data,
                            ..
                        } => {
                            if chain_dropped || redacted_data.is_some() {
                                // Redacted Anthropic payloads have no
                                // Responses representation; skip rather than
                                // emit an empty reasoning item.
                                continue;
                            }
                            if let Some(state) = state {
                                if replays_encrypted_reasoning
                                    && can_replay_reasoning(
                                        state,
                                        reasoning_provider_tag,
                                        reasoning_endpoint_fingerprint,
                                        &request.model,
                                    )
                                {
                                    let mut item = json!({
                                        "type": "reasoning",
                                        "summary": [],
                                        "encrypted_content": state.encrypted_content,
                                    });
                                    if let Some(id) = state.id.as_ref() {
                                        item["id"] = json!(id);
                                    }
                                    items.push(item);
                                }
                            } else if is_deepseek {
                                items.push(json!({
                                    "type": "reasoning",
                                    "content": [{
                                        "type": "reasoning_text",
                                        "text": thinking,
                                    }],
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            }
            // `System` and `Developer` are typed placements for load-bearing
            // in-history context. `Omitted` also receives compatible transcript
            // spellings that predate the closed Role enum; preserve the
            // representable `tool`, `system`, and `developer` wire shapes
            // instead of silently deleting them.
            RolePlacement::System | RolePlacement::Developer | RolePlacement::Omitted => {
                match msg.role.as_str() {
                    "tool" => {
                        for block in &msg.content {
                            if let ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                content_blocks,
                                ..
                            } = block
                            {
                                let (call_id, _item_id) = parse_tool_use_id(tool_use_id);
                                if orphaned_tool_ids.contains(tool_use_id.as_str()) {
                                    // The call was chain-dropped with its
                                    // reasoning; shipping the bare output is
                                    // another pairing 400.
                                    continue;
                                }
                                items.push(json!({
                                    "type": "function_call_output",
                                    "call_id": call_id,
                                    "output": responses_tool_output(
                                        content,
                                        content_blocks.as_deref(),
                                    ),
                                }));
                            }
                        }
                    }
                    role @ ("system" | "developer") => {
                        let content_items: Vec<Value> = msg
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text { text, .. } => Some(json!({
                                    "type": "input_text",
                                    "text": text,
                                })),
                                _ => None,
                            })
                            .collect();
                        if !content_items.is_empty() {
                            items.push(json!({
                                "type": "message",
                                "role": role,
                                "content": content_items,
                            }));
                        }
                    }
                    other => {
                        logging::warn(format!(
                            "Responses adapter dropped a message with unsupported role {other:?}"
                        ));
                    }
                }
            }
            // The outbound seam refuses rejected pairs before body building;
            // keeping this arm empty is fail-closed defense in depth.
            RolePlacement::Rejected => {}
        }
    }

    if dropped_chains > 0 {
        // One summary per request instead of one line per affected message:
        // stale history re-fires the condition on every subsequent request
        // until compaction retires the turns. The default TUI log and the
        // explicit verbose output should each get at most one summary.
        if logging::is_verbose() {
            logging::warn(format!(
                "Responses replay dropped {dropped_chains} assistant tool chain(s) with unavailable reasoning or unsupported output layout; their tool calls and outputs are omitted to keep the request valid"
            ));
        } else {
            tracing::warn!(
                dropped_chains,
                "Responses replay omitted historical tool calls and outputs because their reasoning or output layout could not be replayed"
            );
        }
    }

    if !is_deepseek {
        // A `reasoning` item needs the item it produced to follow it (its
        // function_call, or the assistant message for text output) — the
        // pairing validator rejects a reasoning item whose following item is
        // missing ("was provided without its required following item"). An
        // orphaned reasoning item — in practice a turn that was interrupted
        // before producing any output — is dropped here rather than shipped
        // to fail the whole request.
        let mut keep = vec![true; items.len()];
        let mut dropped_orphans: usize = 0;
        for (index, item) in items.iter().enumerate() {
            if item.get("type").and_then(Value::as_str) != Some("reasoning") {
                continue;
            }
            let followed_by_produced_item = items.get(index + 1).is_some_and(|next| {
                next.get("type").and_then(Value::as_str) == Some("function_call")
                    || (next.get("type").and_then(Value::as_str) == Some("message")
                        && next.get("role").and_then(Value::as_str) == Some("assistant"))
            });
            if !followed_by_produced_item {
                keep[index] = false;
                dropped_orphans += 1;
            }
        }
        let mut paired = Vec::with_capacity(items.len());
        for (index, item) in items.into_iter().enumerate() {
            if keep[index] {
                paired.push(item);
            }
        }
        if dropped_orphans > 0 {
            if logging::is_verbose() {
                logging::warn(format!(
                    "Responses replay dropped {dropped_orphans} orphaned reasoning item(s) with no following output item"
                ));
            } else {
                tracing::warn!(
                    dropped_orphans,
                    "Responses replay omitted orphaned reasoning items with no following output item"
                );
            }
        }
        items = paired;
    }

    (items, extra_mixed_replay_tokens, legacy_images_omitted)
}

/// Convert a CodeWhale tool definition to a Responses API function tool.
/// The explicit non-strict clone only happens when normalization actually
/// applies and the schema is within the shared depth limit (review
/// 4689524222); otherwise the borrowed tool is used verbatim.
fn tool_to_responses_function(tool: &Tool) -> Value {
    let normalized = super::normalized_explicit_non_strict_tool(tool);
    let tool = normalized.as_ref().unwrap_or(tool);
    let mut parameters = tool.input_schema.clone();
    let constraint_note = schema_sanitize::sanitize_for_responses(&mut parameters);
    let description = match constraint_note {
        Some(note) if tool.description.trim().is_empty() => note,
        Some(note) => format!("{}\n\n{}", tool.description.trim(), note),
        None => tool.description.clone(),
    };
    json!({
        "type": "function",
        "name": to_api_tool_name(&tool.name),
        "description": description,
        "parameters": parameters,
        "strict": false,
    })
}

fn codex_responses_reasoning_effort(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" | "false" => Some("low"),
        "minimal" => Some("low"),
        "low" => Some("low"),
        "high" => Some("high"),
        "xhigh" | "max" | "maximum" | "ultra" | "ultracode" => Some("xhigh"),
        _ => Some("medium"),
    }
}

/// DeepSeek's Responses wire spelling of the shared tier table
/// (`client::deepseek_effort`), which is the single annotated source for the
/// tier ladder — including the documented `"none"` off tier, so the picker's
/// Off entry stays off instead of collapsing into a still-thinking low.
///
/// Unlike the Chat wire, this endpoint must send *some* documented label once
/// an effort is requested at all, so unknown/automatic tiers normalize to the
/// table's default tier rather than writing nothing.
pub(super) fn responses_reasoning_effort(raw: &str, is_deepseek: bool) -> Option<&'static str> {
    if !is_deepseek {
        return codex_responses_reasoning_effort(raw);
    }
    Some(super::deepseek_effort::deepseek_effort_tier_or_default(raw).responses_effort())
}

fn responses_event_error_details(event: &Value) -> (String, String) {
    let event_type = string_at(event, "/type").unwrap_or("error");
    let code = first_string_at(
        event,
        &[
            "/code",
            "/error/code",
            "/response/error/code",
            "/response/incomplete_details/reason",
            "/response/status",
        ],
    )
    .unwrap_or("unknown");
    let message = first_string_at(
        event,
        &[
            "/message",
            "/error/message",
            "/response/error/message",
            "/response/incomplete_details/reason",
        ],
    )
    .map_or_else(
        || format!("{event_type} event received"),
        |message| {
            if message == code && event_type == "response.incomplete" {
                format!("response incomplete: {message}")
            } else {
                message.to_string()
            }
        },
    );
    (code.to_string(), message)
}

fn responses_stop_reason(response: &Value, saw_tool_call: bool) -> String {
    match string_at(response, "/status").unwrap_or("completed") {
        "completed" if saw_tool_call => "tool_use".to_string(),
        "completed" => "end_turn".to_string(),
        "incomplete" => format!(
            "incomplete:{}",
            string_at(response, "/incomplete_details/reason").unwrap_or("max_tokens")
        ),
        _ => "end_turn".to_string(),
    }
}

fn first_string_at<'a>(value: &'a Value, paths: &[&str]) -> Option<&'a str> {
    paths.iter().find_map(|path| string_at(value, path))
}

fn string_at<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    value.pointer(path).and_then(Value::as_str).and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    })
}

/// Parse a composite tool_use_id back to (call_id, item_id).
/// Composite format: "call_id|item_id"
fn parse_tool_use_id(id: &str) -> (String, String) {
    if let Some(pipe_pos) = id.find('|') {
        (id[..pipe_pos].to_string(), id[pipe_pos + 1..].to_string())
    } else {
        (id.to_string(), String::new())
    }
}

/// Parse usage from a Responses API usage object.
fn parse_responses_usage(val: &Value) -> Usage {
    let input = val
        .get("input_tokens")
        .and_then(|v| v.as_u64())
        .map_or(0, super::saturating_u32);
    let output = val
        .get("output_tokens")
        .and_then(|v| v.as_u64())
        .map_or(0, super::saturating_u32);
    // Cache telemetry arrives in two dialects. DeepSeek's Responses payload
    // uses the same top-level `prompt_cache_hit_tokens` /
    // `prompt_cache_miss_tokens` fields as its Chat-Completions endpoint,
    // while OpenAI-style payloads nest `cached_tokens` under
    // `input_tokens_details`. Prefer the top-level hit, falling back to the
    // nested form when the payload only reports that.
    let nested_cached_tokens = val
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64());
    let prompt_cache_hit_tokens = val
        .get("prompt_cache_hit_tokens")
        .and_then(|v| v.as_u64())
        .or(nested_cached_tokens)
        .map(super::saturating_u32);
    // DeepSeek reports the miss explicitly; otherwise mirror the
    // Chat-Completions parser: derive the miss as input minus the cached hit
    // when the payload reported cached input tokens. Responses nests
    // reasoning under `output_tokens_details` (not `completion_tokens_details`).
    let prompt_cache_miss_tokens = val
        .get("prompt_cache_miss_tokens")
        .and_then(|v| v.as_u64())
        .map(super::saturating_u32)
        .or_else(|| prompt_cache_hit_tokens.map(|hit| input.saturating_sub(hit)));
    // Cache-creation tokens, kept as their own class so pricing can apply the
    // write rate where the provider publishes one. DeepSeek-style payloads
    // nest these under `input_tokens_details`; accept a top-level spelling
    // too for providers that flatten the object.
    let prompt_cache_write_tokens = val
        .get("prompt_cache_write_tokens")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            val.get("input_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .and_then(|v| v.as_u64())
        })
        .map(super::saturating_u32);
    // `output_tokens` is already the total billable completion count, with
    // reasoning a subset of it. A payload reporting more reasoning than output
    // violates that, so the value is rejected as invalid telemetry rather than
    // being trusted or turned into extra billable output (#4318).
    let reasoning_tokens = val
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .map(super::saturating_u32)
        .filter(|reasoning| *reasoning <= output);
    // `input_tokens` stays the provider-reported *total* (cache-hit + miss +
    // write + uncategorized): `token_usage_for_pricing` partitions it into
    // billable classes and the context budget measures the window with it.
    // Reducing it here to miss-only would double-subtract at those surfaces.
    Usage {
        input_tokens: input,
        output_tokens: output,
        prompt_cache_hit_tokens,
        prompt_cache_miss_tokens,
        prompt_cache_write_tokens,
        reasoning_tokens,
        reasoning_replay_tokens: None,
        server_tool_use: None,
    }
}

#[cfg(test)]
mod tests;
