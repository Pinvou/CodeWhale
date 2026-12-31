//! Native Anthropic Messages API adapter (#3014).
//!
//! CodeWhale's internal wire types are already Anthropic-shaped (the harness
//! speaks Messages internally and translates *out* to OpenAI dialects), so
//! this adapter is mostly native serialization plus an SSE pass-through:
//! `StreamEvent` deserializes Anthropic's `message_start` /
//! `content_block_*` / `message_delta` / `message_stop` / `ping` events
//! directly. What the adapter adds on top:
//!
//! - request shaping: adaptive thinking + `output_config.effort` from
//!   CodeWhale's `reasoning_effort` tiers, sampling-parameter rules for
//!   models that reject them, and `cache_control` breakpoint placement
//!   aligned with the prefix-zone model in `prefix_cache.rs`;
//! - usage normalization (#2961 / #4318): `prompt_cache_hit_tokens` comes from
//!   `cache_read_input_tokens`, `prompt_cache_write_tokens` from
//!   `cache_creation_input_tokens`, `prompt_cache_miss_tokens` is the raw
//!   non-cached `input_tokens`, and the normalized `input_tokens` is the sum
//!   of all three (total prompt, the DeepSeek convention);
//! - signed-thinking handling: `signature_delta` is captured into
//!   [`crate::models::Delta::SignatureDelta`] and assistant thinking blocks
//!   replay verbatim (signature included); unsigned thinking blocks are
//!   dropped from replay because the API rejects them.
//!
//! Modeled on `client/responses.rs` (separate file per dialect, no protocol
//! hacks in the shared paths).

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::config::{ApiProvider, wire_model_for_provider_route};
use crate::llm_client::StreamEventBox;
use crate::logging;
use crate::models::{ContentBlock, MessageRequest, MessageResponse, StreamEvent, Usage};
use crate::tools::schema_sanitize;

use super::prepared::WireDialect;
use super::role_placement::{RolePlacement, role_placement};
use super::wire::{extract_sse_data_value, next_sse_line};
use super::{DeepSeekClient, LlmRetryConfig, non_streaming_request_envelope};

/// Maximum `cache_control` breakpoints Anthropic accepts per request.
const MAX_CACHE_BREAKPOINTS: usize = 4;

impl DeepSeekClient {
    /// Build the native Messages API request body from a [`MessageRequest`].
    pub(super) fn build_anthropic_body(&self, request: &MessageRequest, stream: bool) -> Value {
        let model =
            wire_model_for_provider_route(self.api_provider, &self.base_url, &request.model);
        let mut body = json!({
            "model": model,
            "max_tokens": request.max_tokens,
            "stream": stream,
        });

        if let Some(system) = request.system.as_ref() {
            body["system"] = match system {
                crate::models::SystemPrompt::Text(text) => json!(text),
                crate::models::SystemPrompt::Blocks(blocks) => json!(
                    blocks
                        .iter()
                        .map(|block| {
                            let mut value = json!({
                                "type": "text",
                                "text": block.text,
                            });
                            if let Some(cache) = block.cache_control.as_ref() {
                                value["cache_control"] = json!({ "type": cache.cache_type });
                            }
                            value
                        })
                        .collect::<Vec<_>>()
                ),
            };
        }

        let mut messages: Vec<Value> = request
            .messages
            .iter()
            .filter_map(message_to_anthropic)
            .collect();
        repair_dangling_tool_uses(&mut messages);
        body["messages"] = Value::Array(messages);

        if let Some(tools) = request.tools.as_ref()
            && !tools.is_empty()
        {
            // Explicit strict:false tools first repeat the generic registry
            // sanitize + canonicalize baseline. Every lane otherwise starts
            // from the declared input_schema, with one recorded provider
            // exception: the genuine Anthropic endpoint has returned HTTP 400
            // "input_schema does not support
            // oneOf, allOf, or anyOf at the top level" since at least
            // 2025-07 (f8e757322 quotes a live failure; CHANGELOG 0.9.0;
            // anthropics/claude-code#4886/#30212), so the first-party lane —
            // ApiProvider::Anthropic or a base URL on api.anthropic.com, the
            // same endpoint predicate the thinking gates below use — narrows
            // just those three root keywords, merging branch properties and
            // noting the dropped constraint (a generic note when the branches
            // carry no properties); the object type is restored whenever a
            // stripped composition leaves a typeless root, a
            // root that is not a JSON object at all is replaced by an empty
            // object (the API defines input_schema as a JSON Schema object),
            // and root enum/not, dependent keywords, and the declared root
            // type stay verbatim, with the shared registry normalization
            // (nullable-union collapse, bare-object properties injection,
            // dangling-required pruning) still applied there. Provider
            // identity stays in the gate beside the endpoint because
            // ANTHROPIC_BASE_URL overrides commonly front the genuine
            // validator through a proxy. Without the explicit non-strict
            // baseline above, the other lanes ship verbatim: DeepSeek's
            // Anthropic-compatible line marks input_schema "Fully Supported"
            // (api-docs.deepseek.com/guides/anthropic_api, fetched
            // 2026-11-05), the Anthropic tool-use guide and its
            // structured-outputs restrictions list name no root-composition
            // ban, and MiniMax / Model Studio document none. Strict/default
            // MCP tool schemas carry no registry sanitization upstream of this
            // adapter, so on the narrowing lane the provider pass is their
            // only normalization; the native-registry sanitizer is unchanged.
            let narrow_root_compositions = matches!(self.api_provider, ApiProvider::Anthropic)
                || is_native_anthropic_base_url(&self.base_url);
            body["tools"] = json!(
                tools
                    .iter()
                    .map(|tool| {
                        // The explicit non-strict clone only happens when
                        // normalization actually applies and the schema is
                        // within the shared depth limit (review 4689524222);
                        // otherwise the borrowed tool is used verbatim.
                        let normalized = super::normalized_explicit_non_strict_tool(tool);
                        let tool = normalized.as_ref().unwrap_or(tool);
                        // A schema-less MCP tool (no `inputSchema` in the
                        // server manifest) deserializes to JSON null and
                        // `McpTool::to_api_tools` forwards it verbatim; null
                        // is not "A JSON Schema object", so no lane can ship
                        // it as declared. The narrowing lane already replaces
                        // non-object roots with `{}`; restore the same empty
                        // object here so every lane keeps the pre-#146
                        // baseline while real schemas stay byte-verbatim
                        // (#177, rebased under the round-7 normalization).
                        let input_schema = if tool.input_schema.is_null() {
                            json!({})
                        } else {
                            tool.input_schema.clone()
                        };
                        let (description, schema) = if narrow_root_compositions {
                            let mut schema = input_schema;
                            let constraint_note =
                                schema_sanitize::sanitize_for_anthropic_messages(&mut schema);
                            let description = match constraint_note {
                                Some(note) if tool.description.trim().is_empty() => note,
                                Some(note) => {
                                    format!("{}\n\n{}", tool.description.trim(), note)
                                }
                                None => tool.description.clone(),
                            };
                            (description, schema)
                        } else {
                            (tool.description.clone(), input_schema)
                        };
                        let mut value = json!({
                            "name": tool.name,
                            "description": description,
                            "input_schema": schema,
                        });
                        if tool.strict == Some(true) {
                            value["strict"] = json!(true);
                        }
                        if let Some(cache) = tool.cache_control.as_ref() {
                            value["cache_control"] = json!({ "type": cache.cache_type });
                        }
                        value
                    })
                    .collect::<Vec<_>>()
            );
        }

        // Thinking + effort shaping. MiniMax supports adaptive/disabled but
        // not Anthropic's output_config effort field; native Anthropic routes
        // keep the existing effort mapping. Other Messages-compatible
        // gateways (#4978, e.g. Sensenova) only accept the documented
        // enabled/disabled/auto thinking types, so non-native routes get the
        // portable `{"type":"enabled","budget_tokens":N}` shape instead.
        let thinking_capable = crate::models::model_supports_reasoning(&model);
        let is_minimax_provider = self.api_provider == ApiProvider::MinimaxAnthropic;
        let is_minimax = crate::config::is_exact_minimax_anthropic_m3_route(
            self.api_provider,
            &self.base_url,
            &model,
        );
        let is_deepseek = self.api_provider == ApiProvider::DeepseekAnthropic;
        // Model Studio's Anthropic-compatible endpoint documents the portable
        // `{"type":"enabled","budget_tokens":N}` shape AND `{"type":"disabled"}`
        // (alibabacloud.com/help/en/model-studio/anthropic-api-messages), so
        // an explicit "off" can be honored on the wire instead of silently
        // falling through to the server default (which is thinking-ON for the
        // qwen3.x families).
        let is_modelstudio = matches!(
            self.api_provider,
            ApiProvider::ModelstudioTokenPlan
                | ApiProvider::ModelstudioTokenPlanAnthropic
                | ApiProvider::ModelstudioCodingPlan
                | ApiProvider::ModelstudioCodingPlanAnthropic
        );
        // MiniMax's exact M3 route and DeepSeek's Messages dialect both
        // document adaptive support; everything else needs the native host.
        let supports_adaptive =
            is_native_anthropic_base_url(&self.base_url) || is_minimax || is_deepseek;
        let effort = request
            .reasoning_effort
            .as_deref()
            .map(|raw| raw.trim().to_ascii_lowercase());
        // True when the wire carries thinking disabled (explicit
        // `{"type":"disabled"}`, or omitted on a model that treats omission
        // as off). The first-party API degrades that conflict gracefully —
        // it silently strips the current turn's thinking and keeps thinking
        // off for the request, without an error — so stripping below mirrors
        // the documented server-side behavior, keeps the older prefix
        // byte-stable for cache, and defends gateways that may reject the
        // conflict outright instead of degrading.
        let mut thinking_disabled_on_wire = false;
        match effort.as_deref() {
            _ if is_minimax_provider && !is_minimax => {}
            Some("off" | "disabled" | "none" | "false")
                if (is_minimax || is_deepseek || is_modelstudio) && thinking_capable =>
            {
                // Deliberately includes thinking-only Model Studio models
                // (qwen3.8-max family): unlike the chat dialect's
                // enable_thinking switch, the Messages endpoint documents the
                // portable {"type":"disabled"} shape for them
                // (alibabacloud.com/help/en/model-studio/anthropic-api-messages)
                // — pinned by modelstudio_messages_body_requests_thinking_
                // with_budget. Re-checked 2026-08-04.
                body["thinking"] = json!({ "type": "disabled" });
                thinking_disabled_on_wire = true;
            }
            Some("off" | "disabled" | "none" | "false") => {}
            Some(level) if thinking_capable && supports_adaptive => {
                body["thinking"] = json!({ "type": "adaptive" });
                if !is_minimax {
                    let mapped = match level {
                        "low" | "minimal" => "low",
                        "medium" | "mid" => "medium",
                        "max" | "xhigh" | "highest" => "max",
                        _ => "high",
                    };
                    body["output_config"] = json!({ "effort": mapped });
                }
            }
            None if thinking_capable && supports_adaptive => {
                body["thinking"] = json!({ "type": "adaptive" });
            }
            _ if thinking_capable => {
                if let Some(budget) = compat_thinking_budget(effort.as_deref(), request.max_tokens)
                {
                    body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
                }
            }
            _ => {}
        }
        // Every arm that leaves the request without a `thinking` field means
        // thinking is off on the wire — explicit off above, a budget that
        // could not be formed (max_tokens too small), or a non-thinking
        // model. On models where omission means adaptive-on the blocks stay;
        // everywhere else the current tool turn is stripped so the wire
        // matches what a request that never carried thinking would look
        // like: the API strips that thinking server-side anyway, and strict
        // gateways may reject it instead of degrading.
        if body.get("thinking").is_none()
            && !anthropic_omitted_thinking_defaults_to_adaptive(&model)
        {
            thinking_disabled_on_wire = true;
        }
        if thinking_disabled_on_wire
            && let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
        {
            strip_thinking_from_final_tool_turn(messages);
        }
        // DeepSeek's Anthropic-API docs reject forced `any`/`tool` choices beside
        // thinking while `auto` and `none` stay supported. Mirror Chat's
        // `should_send_tool_choice_for_chat`: omit forced (and `auto`, whose
        // server default is already `auto`) choices when thinking is on the
        // wire, but always keep `none` — dropping `none` would turn an explicit
        // tool prohibition into server-default `auto` (cache warmup with tools
        // sends `none` with thinking disabled). Thinking-off requests ship the
        // mapped value; non-DeepSeek Messages lanes are unchanged. The rule is
        // server-dialect-scoped: first-class `deepseek-anthropic` routes and
        // any Anthropic-wire route whose endpoint is on an official DeepSeek
        // host (e.g. a Custom table with `wire = "anthropic"` at
        // `https://api.deepseek.com/anthropic`) speak the DeepSeek Messages
        // contract; relays/gateways on other hosts keep their mapped choice.
        // Written after thinking shaping so the on-wire thinking state is final.
        if let Some(tool_choice) = request.tool_choice.as_ref() {
            let mapped = anthropic_tool_choice(tool_choice);
            let is_none = mapped.get("type").and_then(Value::as_str) == Some("none");
            let thinking_on_wire = body
                .get("thinking")
                .and_then(|thinking| thinking.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "disabled");
            let deepseek_messages_dialect =
                is_deepseek || crate::config::url_is_official_deepseek_host(&self.base_url);
            if !(deepseek_messages_dialect && thinking_on_wire) || is_none {
                body["tool_choice"] = mapped;
            } else {
                tracing::debug!(
                    tool_choice = %mapped,
                    "thinking on the wire: omitting non-none tool_choice on the DeepSeek Messages dialect; the server default applies"
                );
            }
        }
        // Anthropic documents `redacted_thinking.data` as opaque encrypted
        // content to pass back unchanged and says nothing about third-party
        // gateways understanding the block type, and we cannot tell a
        // terminating gateway from a forwarding proxy to the first-party
        // API (which would handle the block). Withholding on every
        // non-native host is the conservative call: a strict terminating
        // gateway would reject the unknown block type outright, while a
        // forwarding proxy only loses the block's continuity (a
        // redacted-only current tool turn can still 400 there). Native
        // `*.anthropic.com` routes keep the payload byte-exact.
        if !is_native_anthropic_base_url(&self.base_url)
            && let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
        {
            messages.retain_mut(|message| {
                let is_assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
                let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
                    return true;
                };
                blocks.retain(|block| {
                    block.get("type").and_then(Value::as_str) != Some("redacted_thinking")
                });
                // A message that only carried redacted blocks would
                // otherwise go out with an empty `content: []`, which
                // Messages-compatible endpoints reject — the same
                // every-retry 400 this withhold exists to prevent. Dropping
                // the message is safe: a redacted-only assistant turn
                // carries no `tool_use`, so no `tool_result` can dangle.
                // Reachable only from foreign/imported sessions; the live
                // engine never persists a reasoning-only turn.
                !(is_assistant && blocks.is_empty())
            });
        }

        // Sampling parameters: Claude 4.7+ rejects temperature/top_p
        // entirely; earlier models reject the two together. Send at most one
        // (temperature wins), or neither for models that forbid them.
        if !anthropic_model_rejects_sampling(&request.model) {
            if let Some(temperature) = request.temperature {
                body["temperature"] = json!(temperature);
            } else if let Some(top_p) = request.top_p {
                body["top_p"] = json!(top_p);
            }
        }

        apply_anthropic_cache_breakpoints(&mut body);
        body
    }

    async fn send_anthropic_request(&self, url: &str, body: &Value) -> Result<reqwest::Response> {
        let url = self.messages_transport_url(url);
        self.send_with_retry_policy(
            || {
                self.http_client
                    .post(&url)
                    .header("Accept", "text/event-stream")
                    .json(body)
            },
            Some(non_streaming_request_envelope()),
            self.anthropic_retry_policy(),
        )
        .await
    }

    fn anthropic_retry_policy(&self) -> LlmRetryConfig {
        // Keep Messages' existing transport attempt policy. Rate-limit
        // recovery has its own budget and does not consume these retries.
        LlmRetryConfig::from(self.retry.clone()).with_max_retries(0)
    }

    /// Open the streaming Messages request through the shared stream-entry
    /// transport policy: bounded header wait, dual-client selection, and at
    /// most one HTTP/1.1 fallback retry on a classified H2 header stall.
    /// Wire-specific request construction (headers, endpoint, body) stays
    /// here at the adapter edge.
    async fn open_anthropic_stream_response(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<reqwest::Response> {
        let url = self.messages_transport_url(url);
        let open_req = super::stream_entry::StreamOpenRequest::new(
            super::stream_entry::stream_open_timeout(),
            self.stream_idle_timeout,
        );
        let opened = super::stream_entry::open_sse_response(&open_req, |policy| {
            let url = url.clone();
            async move {
                let client = super::stream_entry::client_for_policy(
                    &self.http_client,
                    self.http1_fallback_client(),
                    policy,
                );
                self.send_with_retry_policy(
                    || {
                        client
                            .post(&url)
                            .header("Accept", "text/event-stream")
                            .json(body)
                    },
                    None,
                    self.anthropic_retry_policy(),
                )
                .await
            }
        })
        .await;
        // The shared deadline can cancel a send before it returns an error
        // to the sender's health accounting. Other errors were handled there.
        if let Err(error) = &opened
            && !self.isolated_request_state
            && error.is::<super::stream_entry::HeaderDeadline>()
        {
            self.mark_request_failure(&format!("anthropic stream open: {error}"))
                .await;
        }
        opened
    }

    /// Handle a streaming Messages API request.
    pub(super) async fn handle_anthropic_stream(
        &self,
        prepared: &super::PreparedOutboundRequest,
    ) -> Result<StreamEventBox> {
        // Body and endpoint come from the shared prepared-request seam
        // (`prepare_outbound_request`), never from a second builder.
        let body = &prepared.body;
        let response = self
            .open_anthropic_stream_response(&prepared.endpoint.url, body)
            .await?;

        let stream_idle_timeout = self.stream_idle_timeout;
        let byte_stream = response.bytes_stream();

        let stream = async_stream::stream! {
            use futures_util::StreamExt;

            // Raw byte buffer: decode only COMPLETE lines (or the stream-end
            // tail) via the shared take_sse_line / flush_sse_line helpers so a
            // multi-byte UTF-8 char (CJK/emoji) split across HTTP/2 DATA is
            // never corrupted to U+FFFD. Genuine invalid bytes fail closed.
            let mut buffer: Vec<u8> = Vec::new();
            let stream_start = std::time::Instant::now();
            let mut last_chunk_at = std::time::Instant::now();
            let mut bytes_received: usize = 0;
            let mut ended = false;
            tokio::pin!(byte_stream);

            loop {
                if !ended {
                    match tokio::time::timeout(stream_idle_timeout, byte_stream.next()).await {
                        Ok(Some(Ok(chunk))) => {
                            bytes_received += chunk.len();
                            last_chunk_at = std::time::Instant::now();
                            buffer.extend_from_slice(&chunk);
                        }
                        Ok(Some(Err(e))) => {
                            yield Err(anyhow::anyhow!("Stream read error: {e}"));
                            return;
                        }
                        Ok(None) => ended = true,
                        Err(_) => {
                            yield Err(anyhow::anyhow!(super::stream_entry::idle_timeout_message(
                                stream_idle_timeout,
                                bytes_received,
                                stream_start.elapsed(),
                                last_chunk_at.elapsed(),
                            )));
                            return;
                        }
                    }
                }

                loop {
                    let line = match next_sse_line(&mut buffer, ended) {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(err) => {
                            yield Err(anyhow::anyhow!("{err}"));
                            return;
                        }
                    };

                    // `event:` lines are redundant (the data payload carries
                    // `type`) and comment/heartbeat lines are ignorable.
                    let Some(data) = extract_sse_data_value(&line) else {
                        continue;
                    };

                    match convert_anthropic_sse_data(data) {
                        Some(Ok(StreamEvent::Error { error })) => {
                            let (error_type, message) = anthropic_error_fields(&error);
                            let detail = format!("Anthropic stream error ({error_type}): {message}");
                            yield Err(crate::error_taxonomy::provider_stream_error(&error_type, detail));
                            return;
                        }
                        Some(Ok(event)) => {
                            let is_stop = matches!(event, StreamEvent::MessageStop);
                            yield Ok(event);
                            if is_stop {
                                return;
                            }
                        }
                        Some(Err(e)) => {
                            logging::warn(format!("Failed to parse Anthropic SSE event: {e}"));
                        }
                        None => {}
                    }
                }

                if ended {
                    break;
                }
            }
        };

        Ok(Box::pin(stream))
    }

    /// Handle a non-streaming Messages API request.
    pub(super) async fn handle_anthropic_message(
        &self,
        prepared: &super::PreparedOutboundRequest,
    ) -> Result<MessageResponse> {
        let response = self
            .send_anthropic_request(&prepared.endpoint.url, &prepared.body)
            .await?;
        let mut value: Value = response
            .json()
            .await
            .context("Failed to parse Anthropic Messages response")?;
        if let Some(usage) = value.get_mut("usage") {
            *usage = json!(parse_anthropic_usage(usage));
        }
        normalize_redacted_thinking_blocks(&mut value);
        serde_json::from_value(value).context("Failed to decode Anthropic Messages response")
    }
}

/// Rewrite non-stream `redacted_thinking` content blocks into the
/// provider-neutral shape (`Thinking` with `redacted_data`) before decoding.
///
/// The provider-neutral content model has no `redacted_thinking` tag, so an
/// unknown block type would fail the whole response decode and lose the turn
/// — including the tool calls. Streaming responses carry the same blocks as
/// typed `ContentBlockStart::RedactedThinking` events and need no shim.
/// A block whose `data` is missing or not a string violates the contract;
/// it is still rewritten (with an empty payload) so the turn decodes and the
/// failure surfaces at replay with a diagnosable shape instead of as a
/// whole-response decode error.
fn normalize_redacted_thinking_blocks(value: &mut Value) {
    let Some(content) = value.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in content.iter_mut() {
        if block.get("type").and_then(Value::as_str) == Some("redacted_thinking") {
            let data = block.get("data").and_then(Value::as_str).unwrap_or("");
            if data.is_empty() {
                logging::warn(
                    "Response carried a redacted thinking block with a missing or non-string payload; capturing it with an empty payload",
                );
            }
            *block = json!({
                "type": "thinking",
                "thinking": "",
                "redacted_data": data,
            });
        }
    }
}

/// Models that run adaptive thinking when the `thinking` field is omitted.
///
/// The docs are explicit that adaptive thinking is on by default only for the
/// Claude 5 generation ("Adaptive thinking is on by default on Claude Sonnet 5
/// and Claude Opus 5" — AWS Bedrock adaptive-thinking page; same page:
/// "Claude Haiku 5.5 uses adaptive thinking by default", so the Haiku 5.x
/// line belongs here too) and that the Fable/Mythos lines are adaptive-only
/// (explicit disabled thinking 400s there), so omitting `thinking` is NOT
/// "disabled" there and replayed signed thinking blocks stay valid. Older
/// models treat omission as thinking off — the migration guide states
/// "Adaptive thinking is off by default on Claude Opus 4.7: requests with no
/// thinking field run without thinking, matching Opus 4.6 behavior" and, for
/// the successor, "like Opus 4.7, a request with no `thinking` field runs
/// without thinking" — and on those turns replayed thinking in the current
/// tool-use turn is thinking-after-disable: the first-party API strips it
/// server-side without an error, and strict gateways may reject it instead,
/// so those turns (Opus 4.7/4.8 included) shed the blocks here and the wire
/// stays byte-identical to a request that never carried them.
fn anthropic_omitted_thinking_defaults_to_adaptive(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("fable")
        || model.contains("mythos")
        || ["opus-5", "sonnet-5", "haiku-5"]
            .iter()
            .any(|family| model.contains(family))
}

/// Remove thinking blocks from the final assistant message of a tool turn.
///
/// With thinking disabled on the wire, thinking content in the current
/// tool-use turn is a conflict: the first-party API silently strips it and
/// keeps thinking off (documented graceful degradation, no error), while
/// strict gateways may reject the request outright. Stripping here yields
/// the same wire as the server-side strip would, before a gateway can see
/// it. In every other position replayed thinking content is simply ignored,
/// so only the tool turn is rewritten and cache-relevant history bytes stay
/// untouched.
fn strip_thinking_from_final_tool_turn(messages: &mut [Value]) {
    let Some(last_assistant) = messages
        .iter_mut()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
    else {
        return;
    };
    let Some(blocks) = last_assistant
        .get_mut("content")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let has_tool_use = blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
    if !has_tool_use {
        return;
    }
    blocks.retain(|block| {
        !matches!(
            block.get("type").and_then(Value::as_str),
            Some("thinking") | Some("redacted_thinking")
        )
    });
}

/// Build the `/v1/messages` endpoint URL, tolerating base URLs that already
/// carry a `/v1` suffix.
pub(super) fn anthropic_messages_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

/// Whether the route targets first-party Anthropic (`api.anthropic.com`),
/// where the `{"type":"adaptive"}` thinking control is valid. Strict
/// Anthropic-compatible gateways reject it (#4978).
fn is_native_anthropic_base_url(base_url: &str) -> bool {
    let rest = base_url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = rest
        .split(['/', ':', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "api.anthropic.com" || host.ends_with(".anthropic.com")
}

/// Minimum `budget_tokens` the Messages API accepts for extended thinking.
const MIN_THINKING_BUDGET_TOKENS: u32 = 1024;

/// Effort-tier `budget_tokens` for gateways that only accept the documented
/// `{"type":"enabled","budget_tokens":N}` thinking shape (#4978). The wire
/// contract requires `budget_tokens >= 1024` and `< max_tokens`, so requests
/// too small to fit the minimum budget send no thinking block at all.
fn compat_thinking_budget(effort: Option<&str>, max_tokens: u32) -> Option<u32> {
    let tier: u32 = match effort {
        Some("low" | "minimal") => 4_096,
        Some("medium" | "mid") => 8_192,
        Some("max" | "xhigh" | "highest") => 32_768,
        // "high" and unspecified effort share the adaptive default tier.
        _ => 16_384,
    };
    let budget = tier.min(max_tokens.checked_sub(1)?);
    (budget >= MIN_THINKING_BUDGET_TOKENS).then_some(budget)
}

/// Placeholder body for a `tool_use` that never produced a `tool_result`.
const UNEXECUTED_TOOL_RESULT: &str = "tool call was not executed";

/// Defensive wire repair (#5002): every assistant `tool_use` must be answered
/// by a `tool_result` in the immediately following user message, or the API
/// rejects the whole conversation with a 400 on every retry. Pre-dispatch
/// failure paths (e.g. the model calling an unavailable tool) can strand an
/// orphaned `tool_use` in history, so missing results get an explicit
/// error placeholder instead of poisoning the session.
fn repair_dangling_tool_uses(messages: &mut Vec<Value>) {
    let mut index = 0;
    while index < messages.len() {
        let ids = assistant_tool_use_ids(&messages[index]);
        if ids.is_empty() {
            index += 1;
            continue;
        }
        let next_is_user = messages
            .get(index + 1)
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            == Some("user");
        if !next_is_user {
            messages.insert(index + 1, json!({ "role": "user", "content": [] }));
        }
        if let Some(blocks) = messages[index + 1]
            .get_mut("content")
            .and_then(Value::as_array_mut)
        {
            let answered: std::collections::HashSet<String> = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
                .filter_map(|block| block.get("tool_use_id").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            // tool_result blocks must lead the user turn, so placeholders are
            // prepended in tool_use order.
            for (offset, id) in ids
                .iter()
                .filter(|id| !answered.contains(id.as_str()))
                .enumerate()
            {
                blocks.insert(
                    offset,
                    json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": UNEXECUTED_TOOL_RESULT,
                        "is_error": true,
                    }),
                );
            }
        }
        index += 1;
    }
}

fn assistant_tool_use_ids(message: &Value) -> Vec<String> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    message
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                .filter_map(|block| block.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Models that reject non-default `temperature` / `top_p` outright (every
/// model released after Opus 4.6). The Messages API reference states those
/// models "do not support" setting `temperature` / `top_p` beyond their
/// backwards-compatible defaults (`temperature: 1.0`, `top_p >= 0.99`), and
/// the migration guides restate it per family: "Setting `temperature`,
/// `top_p`, or `top_k` to any non-default value on Claude Opus 4.7 and
/// later models, including Claude Opus 5.5, returns a 400 error". That
/// covers the Claude 5 generation (`claude-opus-5(-5)`, `claude-sonnet-5(-5)`)
/// and Haiku 5.5 (which admits only its defaults — `temperature: 1`, a lone
/// `top_p: 0.99`; `top_p: 1`, any `top_k`, or both params together 400),
/// besides the Fable/Mythos lines. Dropping the params entirely is always
/// safe; sending a forbidden one bricks the request. Re-checked 2026-10-08.
fn anthropic_model_rejects_sampling(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("opus-4-7")
        || lower.contains("opus-4-8")
        || ["opus-5", "sonnet-5", "haiku-5"]
            .iter()
            .any(|family| lower.contains(family))
        || lower.contains("fable")
        || lower.contains("mythos")
}

/// Convert the engine's `tool_choice` value (OpenAI-style string or object)
/// to the Anthropic object form.
fn anthropic_tool_choice(tool_choice: &Value) -> Value {
    match tool_choice.as_str() {
        Some("auto") => json!({ "type": "auto" }),
        Some("none") => json!({ "type": "none" }),
        Some("any" | "required") => json!({ "type": "any" }),
        Some(name) => json!({ "type": "tool", "name": name }),
        None => tool_choice.clone(),
    }
}

/// Convert one internal message to the Anthropic wire shape. Returns `None`
/// when no blocks survive conversion (Anthropic rejects empty content) or
/// when the role has no Anthropic channel.
///
/// The wire role used to be `message.role` forwarded verbatim, which is how a
/// `system` message ended up on the wire for the provider to 400 on. It now
/// comes from the shared placement table, and pairs the table rejects are
/// refused at the outbound seam before this function ever runs.
pub(super) fn message_to_anthropic(message: &crate::models::Message) -> Option<Value> {
    let placement = role_placement(&message.role, WireDialect::AnthropicMessages);
    let wire_role = match placement {
        RolePlacement::User | RolePlacement::Developer => "user",
        RolePlacement::Assistant | RolePlacement::InterruptedAssistant => "assistant",
        // Unreachable in production: `reject_unsupported_roles` refuses these
        // pairs at the seam. Failing closed here keeps a future caller that
        // skips the seam from putting an unrepresentable role on the wire.
        RolePlacement::System | RolePlacement::Omitted | RolePlacement::Rejected => return None,
    };
    let mut blocks: Vec<Value> = message
        .content
        .iter()
        .filter_map(content_block_to_anthropic)
        .collect();
    if blocks.is_empty() {
        return None;
    }
    if placement == RolePlacement::InterruptedAssistant
        && let Some(text) = blocks
            .iter_mut()
            .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
    {
        let existing = text
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        text["text"] = json!(format!(
            "{}{}",
            crate::models::INTERRUPTED_ASSISTANT_CONTEXT_PREFIX,
            existing
        ));
    }
    Some(json!({ "role": wire_role, "content": blocks }))
}

/// Project the shared `ImageUrl` block onto Anthropic's tagged image source.
///
/// The OpenAI dialects carry an image as a single URL string, so that is what
/// [`ContentBlock::ImageUrl`] stores. Anthropic instead models the source as a
/// tagged union, and — this is the part that used to be wrong here — it does
/// **not** accept a `data:` URL under `{"type":"url"}`. Sending a local
/// screenshot that way earns an opaque provider-side 400, which is exactly the
/// confusing failure this whole path exists to avoid, so the data URL is taken
/// back apart into `{"type":"base64", media_type, data}`.
fn anthropic_image_block(url: &str) -> Value {
    if let Some((media_type, data)) = crate::image_attach::parse_data_url(url) {
        return json!({
            "type": "image",
            "source": { "type": "base64", "media_type": media_type, "data": data },
        });
    }
    if crate::image_attach::is_remote_image_url(url) {
        return json!({
            "type": "image",
            "source": { "type": "url", "url": url },
        });
    }
    // Anything else (a bare path, a `file://`, a truncated data URL) has no
    // Anthropic representation. Degrade to visible text rather than emitting a
    // source the API will reject: the turn survives and the model can see that
    // something was meant to be here.
    json!({
        "type": "text",
        "text": format!("[unsupported image reference: {url}]"),
    })
}

pub(super) fn anthropic_tool_result_content(
    content: &str,
    content_blocks: Option<&[Value]>,
) -> Value {
    let (image, omitted) = crate::image_attach::provider_tool_result_image_refs(content_blocks);
    let content = crate::image_attach::tool_result_text_with_omission(content, omitted);
    let Some((mime_type, data)) = image else {
        return json!(content);
    };
    let mut blocks = Vec::with_capacity(2);
    if !content.is_empty() {
        blocks.push(json!({ "type": "text", "text": content }));
    }
    blocks.push(json!({
        "type": "image",
        "source": { "type": "base64", "media_type": mime_type, "data": data },
    }));
    json!(blocks)
}

fn content_block_to_anthropic(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text {
            text,
            cache_control,
        } => {
            let mut value = json!({ "type": "text", "text": text });
            if let Some(cache) = cache_control {
                value["cache_control"] = json!({ "type": cache.cache_type });
            }
            Some(value)
        }
        ContentBlock::Thinking {
            thinking,
            signature,
            redacted_data,
            ..
        } => {
            // A redacted thinking block is provider-encrypted content with no
            // readable text: replay it byte-exact so the API can decrypt it,
            // exactly like a signed block. Anthropic requires the complete
            // unmodified block in tool loops and decrypts it to restore the
            // turn's reasoning.
            if let Some(data) = redacted_data {
                return Some(json!({
                    "type": "redacted_thinking",
                    "data": data,
                }));
            }
            // Anthropic rejects unsigned thinking blocks on replay (and the
            // DeepSeek-era "(reasoning omitted)" placeholders mean nothing to
            // it), so only signed blocks are replayed — verbatim, signature
            // included. An empty text with a signature is real content:
            // newer Claude models ship `display: "omitted"` thinking, where
            // the signature carries the encrypted full thinking.
            signature.as_ref().map(|signature| {
                json!({
                    "type": "thinking",
                    "thinking": thinking,
                    "signature": signature,
                })
            })
        }
        ContentBlock::ToolUse {
            id, name, input, ..
        } => Some(json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": input,
        })),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            content_blocks,
        } => {
            let mut value = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": anthropic_tool_result_content(content, content_blocks.as_deref()),
            });
            if let Some(is_error) = is_error {
                value["is_error"] = json!(is_error);
            }
            Some(value)
        }
        ContentBlock::ImageUrl { image_url } => Some(anthropic_image_block(&image_url.url)),
        // Server-tool block types are DeepSeek/internal concepts with no
        // Anthropic client-side wire equivalent.
        ContentBlock::ServerToolUse { .. }
        | ContentBlock::ToolSearchToolResult { .. }
        | ContentBlock::CodeExecutionToolResult { .. } => None,
    }
}

/// Enforce the prefix-zone breakpoint policy (#3014):
/// 1. the last tool in the catalog (or, with no tools, the last system
///    block) — caches the immutable prefix;
/// 2. the last content block of the most recent user turn — caches the
///    append-only history.
///
/// Caller-provided breakpoints are preserved, but the total is capped at
/// [`MAX_CACHE_BREAKPOINTS`] by dropping the earliest markers first (the
/// latest markers cover the longest prefixes).
fn apply_anthropic_cache_breakpoints(body: &mut Value) {
    // Place breakpoint 1: prefer the last tool; otherwise last system block.
    let mut placed_prefix = false;
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut)
        && let Some(last) = tools.last_mut()
    {
        last["cache_control"] = json!({ "type": "ephemeral" });
        placed_prefix = true;
    }
    if !placed_prefix
        && let Some(system) = body.get_mut("system").and_then(Value::as_array_mut)
        && let Some(last) = system.last_mut()
    {
        last["cache_control"] = json!({ "type": "ephemeral" });
    }

    // Place breakpoint 2: last content block of the latest user message.
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
        && let Some(last_user) = messages
            .iter_mut()
            .rev()
            .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        && let Some(last_block) = last_user
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .and_then(|blocks| blocks.last_mut())
    {
        last_block["cache_control"] = json!({ "type": "ephemeral" });
    }

    // Cap at MAX_CACHE_BREAKPOINTS in render order (tools → system →
    // messages), dropping the earliest extras.
    let mut marked: Vec<*mut Value> = Vec::new();
    let collect = |value: Option<&mut Value>| {
        let Some(array) = value.and_then(Value::as_array_mut) else {
            return Vec::new();
        };
        array
            .iter_mut()
            .filter(|item| item.get("cache_control").is_some())
            .map(|item| item as *mut Value)
            .collect::<Vec<_>>()
    };
    marked.extend(collect(body.get_mut("tools")));
    marked.extend(collect(body.get_mut("system")));
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages.iter_mut() {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                marked.extend(
                    blocks
                        .iter_mut()
                        .filter(|block| block.get("cache_control").is_some())
                        .map(|block| block as *mut Value),
                );
            }
        }
    }
    if marked.len() > MAX_CACHE_BREAKPOINTS {
        let excess = marked.len() - MAX_CACHE_BREAKPOINTS;
        for pointer in marked.into_iter().take(excess) {
            // SAFETY: the pointers were collected from `body`, which is
            // exclusively borrowed for the duration of this function, and
            // each pointer targets a distinct JSON node.
            unsafe {
                if let Some(map) = (*pointer).as_object_mut() {
                    map.remove("cache_control");
                }
            }
        }
    }
}

/// Convert one SSE `data:` payload into a [`StreamEvent`], normalizing usage
/// objects to the #2961 convention. Returns `None` for ignorable payloads.
fn convert_anthropic_sse_data(data: &str) -> Option<Result<StreamEvent>> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(e) => return Some(Err(anyhow::anyhow!("invalid SSE JSON: {e}"))),
    };

    match value.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            if let Some(usage) = value
                .get_mut("message")
                .and_then(|message| message.get_mut("usage"))
            {
                *usage = json!(parse_anthropic_usage(usage));
            }
        }
        Some("message_delta") => {
            if let Some(usage) = value.get_mut("usage") {
                *usage = json!(parse_anthropic_usage(usage));
            }
        }
        // Tolerate unknown event types (e.g. future additions) silently.
        Some(known)
            if !matches!(
                known,
                "message_start"
                    | "content_block_start"
                    | "content_block_delta"
                    | "content_block_stop"
                    | "message_delta"
                    | "message_stop"
                    | "ping"
                    | "error"
            ) =>
        {
            return None;
        }
        _ => {}
    }

    Some(serde_json::from_value(value).map_err(|e| anyhow::anyhow!("unrecognized SSE event: {e}")))
}

/// Map Anthropic's usage payload onto the normalized [`Usage`] convention
/// (#2961 / #4318): hit = cache reads, write = cache creation, miss = raw
/// uncached input, `input_tokens` = the total prompt across all three.
fn parse_anthropic_usage(usage: &Value) -> Usage {
    let field = |name: &str| {
        usage
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0)
    };
    let input_raw = field("input_tokens");
    let cache_creation = field("cache_creation_input_tokens");
    let cache_read = field("cache_read_input_tokens");
    let output = field("output_tokens");

    Usage {
        input_tokens: input_raw
            .saturating_add(cache_creation)
            .saturating_add(cache_read),
        output_tokens: output,
        prompt_cache_hit_tokens: Some(cache_read),
        prompt_cache_miss_tokens: Some(input_raw),
        prompt_cache_write_tokens: Some(cache_creation),
        reasoning_tokens: None,
        reasoning_replay_tokens: None,
        server_tool_use: None,
    }
}

/// Extract `error.type` / `error.message` from an Anthropic error envelope
/// (`{"type":"error","error":{"type":...,"message":...}}`), falling back to
/// the raw body so nothing is swallowed.
pub(super) fn parse_anthropic_error_envelope(raw: &str) -> (String, String) {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return ("unknown".to_string(), raw.to_string());
    };
    let error = value.get("error").unwrap_or(&value);
    anthropic_error_fields(error)
}

fn anthropic_error_fields(error: &Value) -> (String, String) {
    let error_type = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    (error_type, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Role;
    use crate::models::{CacheControl, Message, SystemBlock, SystemPrompt, Tool};

    fn request_with(
        model: &str,
        reasoning_effort: Option<&str>,
        temperature: Option<f32>,
        top_p: Option<f32>,
    ) -> MessageRequest {
        MessageRequest {
            model: model.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "hello".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 1024,
            system: Some(SystemPrompt::Blocks(vec![SystemBlock {
                block_type: "text".to_string(),
                text: "be helpful".to_string(),
                cache_control: Some(CacheControl {
                    cache_type: "ephemeral".to_string(),
                }),
            }])),
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: reasoning_effort.map(str::to_string),
            stream: Some(true),
            temperature,
            top_p,
        }
    }

    fn test_client() -> DeepSeekClient {
        anthropic_test_client(None)
    }

    fn anthropic_test_client(base_url: Option<&str>) -> DeepSeekClient {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = crate::config::Config {
            provider: Some("anthropic".to_string()),
            providers: Some(crate::config::ProvidersConfig {
                anthropic: crate::config::ProviderConfig {
                    api_key: Some("test-key".to_string()),
                    base_url: base_url.map(str::to_string),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        DeepSeekClient::new(&config).expect("anthropic client constructs")
    }

    fn minimax_test_client() -> DeepSeekClient {
        minimax_test_client_for(crate::config::DEFAULT_MINIMAX_ANTHROPIC_BASE_URL)
    }

    fn minimax_test_client_for(base_url: &str) -> DeepSeekClient {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = crate::config::Config {
            provider: Some("minimax-anthropic".to_string()),
            providers: Some(crate::config::ProvidersConfig {
                minimax_anthropic: crate::config::ProviderConfig {
                    api_key: Some("test-key".to_string()),
                    base_url: Some(base_url.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        DeepSeekClient::new(&config).expect("MiniMax Messages client constructs")
    }

    fn deepseek_test_client(base_url: &str) -> DeepSeekClient {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = crate::config::Config {
            provider: Some("deepseek-anthropic".to_string()),
            providers: Some(crate::config::ProvidersConfig {
                deepseek_anthropic: crate::config::ProviderConfig {
                    api_key: Some("test-key".to_string()),
                    base_url: Some(base_url.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        DeepSeekClient::new(&config).expect("DeepSeek Messages client constructs")
    }

    fn modelstudio_test_client(base_url: &str) -> DeepSeekClient {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = crate::config::Config {
            provider: Some("modelstudio-token-plan-anthropic".to_string()),
            providers: Some(crate::config::ProvidersConfig {
                // Durable secret-store keys share a family slot, but a literal
                // config key belongs to the selected route's own table.
                modelstudio_token_plan_anthropic: crate::config::ProviderConfig {
                    api_key: Some("test-key".to_string()),
                    base_url: Some(base_url.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        DeepSeekClient::new(&config).expect("Model Studio Messages client constructs")
    }

    fn openmodel_test_client() -> DeepSeekClient {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = crate::config::Config {
            provider: Some("openmodel".to_string()),
            providers: Some(crate::config::ProvidersConfig {
                openmodel: crate::config::ProviderConfig {
                    api_key: Some("test-key".to_string()),
                    base_url: Some("https://api.openmodel.ai".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        DeepSeekClient::new(&config).expect("Openmodel Messages client constructs")
    }

    #[test]
    fn explicit_non_strict_uses_generic_baseline_but_true_is_preserved() {
        // Discrimination note (round-17 review): the genuine-Anthropic lane
        // re-sanitizes every tool unconditionally, so this lane cannot
        // distinguish the explicit relaxed pass from the baseline pass —
        // deleting `normalized_explicit_non_strict_tool` keeps this test
        // green by construction. The teeth for the explicit pass live on
        // the verbatim lanes below
        // (`explicit_non_strict_is_normalized_on_every_verbatim_lane`).
        let mut tool = root_union_tool("apply_patch", "Patch files");
        tool.strict = Some(false);
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![tool.clone()]);
        let body = test_client().build_anthropic_body(&request, true);
        assert!(body["tools"][0].get("strict").is_none());
        let mut expected = tool.input_schema.clone();
        crate::tools::schema_sanitize::sanitize(&mut expected);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut expected);
        crate::tools::schema_sanitize::sanitize_for_anthropic_messages(&mut expected);
        assert_eq!(body["tools"][0]["input_schema"], expected);
        assert_ne!(body["tools"][0]["input_schema"], tool.input_schema);

        tool.strict = Some(true);
        request.tools = Some(vec![tool]);
        let body = test_client().build_anthropic_body(&request, true);
        assert_eq!(body["tools"][0]["strict"], json!(true));
    }

    #[test]
    fn explicit_non_strict_is_normalized_on_every_verbatim_lane() {
        // The genuine-Anthropic lane re-sanitizes every tool, so the test
        // above cannot tell the explicit relaxed pass from that pass
        // (round-9 review P2-8). On the verbatim lanes the relaxed
        // normalization is the ONLY pass: without it the declared schema
        // would ship raw.
        let tool = Tool {
            tool_type: None,
            name: "relaxed".to_string(),
            description: "Relaxed fixture".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "mode": {"anyOf": [{"type": "string"}, {"type": "null"}]}
                },
                "required": ["path", "ghost"]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(false),
            cache_control: None,
        };
        let mut expected = tool.input_schema.clone();
        crate::tools::schema_sanitize::sanitize(&mut expected);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut expected);
        assert_ne!(
            expected, tool.input_schema,
            "the fixture must be rewritten by the generic baseline"
        );
        for client in [
            deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL),
            minimax_test_client(),
            modelstudio_test_client(crate::config::MODELSTUDIO_TOKEN_PLAN_ANTHROPIC_BASE_URL),
            openmodel_test_client(),
        ] {
            let mut request = request_with("claude-sonnet-4-6", None, None, None);
            request.tools = Some(vec![tool.clone()]);

            let body = client.build_anthropic_body(&request, true);

            assert!(body["tools"][0].get("strict").is_none());
            assert_eq!(
                body["tools"][0]["input_schema"], expected,
                "an explicit relaxed tool ships the generic baseline, not the raw schema"
            );
        }
    }

    fn root_union_tool(name: &str, description: &str) -> Tool {
        Tool {
            tool_type: None,
            name: name.to_string(),
            description: description.to_string(),
            input_schema: json!({
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"patch": {"type": "string"}},
                        "required": ["patch"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "changes": {"type": "array", "items": {"type": "string"}}
                        },
                        "required": ["changes"]
                    }
                ]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }
    }

    #[test]
    fn over_depth_relaxed_tool_ships_verbatim_on_every_lane() {
        // The shared per-request normalizer declines past the structural
        // depth limit because `sanitize` already no-ops past that limit, so
        // canonicalizing past it would reorder a schema the sanitizer left
        // alone. `canonicalize_schema` needs no guard of its own here: it
        // walks an explicit work stack plus a result stack, so an over-deep
        // schema consumes heap, never call-stack frames. The fixture is
        // over-deep ONLY on a visited path (the depth guard counts reserved
        // property names as schemas since the round-16 position-aware fix),
        // and the tool declares strict:false so the normalizer is reached
        // at all.
        let mut deep = json!({"type": "string"});
        for _ in 0..80 {
            deep = json!({"type": "object", "properties": {"n": deep}});
        }
        let tool = Tool {
            tool_type: None,
            name: "deep_relaxed".to_string(),
            description: "over depth".to_string(),
            input_schema: deep,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(false),
            cache_control: None,
        };
        assert!(
            crate::client::normalized_explicit_non_strict_tool(&tool).is_none(),
            "the over-depth schema must decline normalization (and so ship \
             byte-identical on every lane), never normalize"
        );
        // Wire-level half of the claim: the relaxed over-depth tool ships
        // its declared schema byte-identically (both passes decline past
        // the depth guard), with no strict key on the wire.
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![tool.clone()]);
        let body = test_client().build_anthropic_body(&request, true);
        assert_eq!(
            body["tools"][0]["input_schema"], tool.input_schema,
            "the over-depth relaxed schema ships byte-identical on the wire"
        );
        assert!(
            body["tools"][0].get("strict").is_none(),
            "strict:false never reaches the Messages wire: {body}"
        );
    }

    fn request_with_declared_tools(model: &str, effort: Option<&str>) -> MessageRequest {
        let mut request = request_with(model, effort, None, None);
        request.tools = Some(vec![Tool {
            tool_type: None,
            name: "read".to_string(),
            description: "Read a file".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }]);
        request
    }

    #[test]
    fn deepseek_anthropic_omits_forced_and_auto_tool_choice_while_thinking_on() {
        // DeepSeek's Anthropic docs reject forced `any`/`tool` choices beside
        // thinking; `auto` omission is behavior-neutral server-default
        // mirroring of Chat. Thinking-off requests keep the mapped choice.
        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);

        for choice in [
            serde_json::json!("required"),
            serde_json::json!("any"),
            serde_json::json!("my_tool"),
            serde_json::json!({"type": "tool", "name": "my_tool"}),
            serde_json::json!("auto"),
        ] {
            for effort in [Some("high"), None] {
                let mut on = request_with_declared_tools("deepseek-v4-pro", effort);
                on.tool_choice = Some(choice.clone());
                let body = client.build_anthropic_body(&on, true);
                assert_eq!(
                    body.pointer("/thinking/type").and_then(Value::as_str),
                    Some("adaptive"),
                    "the fixture must carry thinking on the wire (effort {effort:?}): {body}"
                );
                assert!(
                    body.get("tool_choice").is_none(),
                    "thinking on wire must omit {choice} (effort {effort:?}): {body}"
                );
            }

            for effort in ["off", "disabled", "none", "false"] {
                let mut off = request_with_declared_tools("deepseek-v4-pro", Some(effort));
                off.tool_choice = Some(choice.clone());
                let off_body = client.build_anthropic_body(&off, true);
                assert_eq!(
                    off_body.pointer("/thinking/type").and_then(Value::as_str),
                    Some("disabled"),
                    "thinking-off fixture must disable thinking ({effort}): {off_body}"
                );
                assert_eq!(
                    off_body.get("tool_choice"),
                    Some(&anthropic_tool_choice(&choice)),
                    "thinking-off ({effort}) keeps mapped {choice}: {off_body}"
                );
            }
        }
    }

    #[test]
    fn deepseek_anthropic_keeps_none_tool_choice_while_thinking_on() {
        // `none` is supported beside DeepSeek thinking and is an explicit tool
        // prohibition: omitting it would silently enable tool calls under the
        // server default `auto` (same rule as Chat's `should_send_tool_choice_for_chat`).
        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);

        for effort in [Some("high"), None] {
            for choice in [
                serde_json::json!("none"),
                serde_json::json!({"type": "none"}),
            ] {
                let mut on = request_with_declared_tools("deepseek-v4-pro", effort);
                on.tool_choice = Some(choice);
                let body = client.build_anthropic_body(&on, true);
                assert_eq!(
                    body.pointer("/thinking/type").and_then(Value::as_str),
                    Some("adaptive"),
                    "thinking on wire (effort {effort:?}): {body}"
                );
                assert_eq!(
                    body.get("tool_choice"),
                    Some(&serde_json::json!({"type": "none"})),
                    "none must survive beside thinking (effort {effort:?}): {body}"
                );
            }
        }

        // Non-DeepSeek Messages lanes keep the pre-existing pairing untouched.
        let other_lane = minimax_test_client();
        for choice in ["required", "none"] {
            let mut other = request_with_declared_tools("MiniMax-M3", Some("high"));
            other.tool_choice = Some(serde_json::json!(choice));
            let body = other_lane.build_anthropic_body(&other, true);
            assert!(
                body.get("thinking").is_some(),
                "MiniMax thinking on wire: {body}"
            );
            assert_eq!(
                body.get("tool_choice"),
                Some(&anthropic_tool_choice(&serde_json::json!(choice))),
                "non-DeepSeek lane keeps mapped {choice}: {body}"
            );
        }
    }

    #[test]
    fn custom_official_host_messages_route_follows_deepseek_tool_choice_rule() {
        // A named Custom provider with `wire = "anthropic"` posting to the
        // official DeepSeek Messages endpoint speaks the DeepSeek dialect even
        // though `api_provider == Custom`; non-official Anthropic-relay hosts
        // keep their mapped choice unchanged.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let custom_client = |name: &str, base_url: &str| {
            let config = crate::config::Config {
                provider: Some(name.to_string()),
                providers: Some(crate::config::ProvidersConfig {
                    custom: [(
                        name.to_string(),
                        crate::config::ProviderConfig {
                            api_key: Some("test-key".to_string()),
                            base_url: Some(base_url.to_string()),
                            model: Some("deepseek-v4-pro".to_string()),
                            wire: Some("anthropic".to_string()),
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            DeepSeekClient::new(&config).expect("custom Messages client constructs")
        };

        for (label, base_url, expects_deepseek_dialect) in [
            (
                "official DeepSeek Messages host",
                "https://api.deepseek.com/anthropic",
                true,
            ),
            (
                "non-official Anthropic relay",
                "https://gateway.example/anthropic",
                false,
            ),
        ] {
            let client = custom_client("deepseek-messages", base_url);
            assert_eq!(
                client.wire_format(),
                codewhale_config::provider::WireFormat::AnthropicMessages,
                "{label}: fixture must bind the Messages dialect"
            );

            let mut request = request_with_declared_tools("deepseek-v4-pro", Some("high"));
            request.max_tokens = 8192;
            request.tool_choice = Some(serde_json::json!("required"));
            let body = client.build_anthropic_body(&request, true);
            assert_eq!(
                body.pointer("/thinking/type").and_then(Value::as_str),
                Some("enabled"),
                "{label}: custom Messages lane carries thinking on the wire: {body}"
            );
            if expects_deepseek_dialect {
                assert!(
                    body.get("tool_choice").is_none(),
                    "{label}: forced choice must be omitted beside thinking: {body}"
                );
                for choice in [
                    serde_json::json!("none"),
                    serde_json::json!({"type": "none"}),
                ] {
                    request.tool_choice = Some(choice);
                    let body = client.build_anthropic_body(&request, true);
                    assert_eq!(
                        body.get("tool_choice"),
                        Some(&serde_json::json!({"type": "none"})),
                        "{label}: none must survive beside thinking: {body}"
                    );
                }
            } else {
                assert_eq!(
                    body.get("tool_choice"),
                    Some(&serde_json::json!({"type": "any"})),
                    "{label}: non-official relay keeps mapped forced choice: {body}"
                );
            }
        }
    }

    #[test]
    fn deepseek_anthropic_cache_warmup_keeps_none_tool_choice_with_thinking_disabled() {
        // `build_cache_warmup_request` forces `reasoning_effort = "off"` so the
        // tiny warmup answer cannot spend its budget on hidden reasoning. The
        // thinking-on `none` guard is pinned separately by
        // `deepseek_anthropic_keeps_none_tool_choice_while_thinking_on`.
        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);
        let mut request = request_with_declared_tools("deepseek-v4-pro", None);
        request.reasoning_effort = None;
        let warmup = crate::client::build_cache_warmup_request(&request);
        assert_eq!(
            warmup.reasoning_effort.as_deref(),
            Some("off"),
            "cache warmup builder forces reasoning off"
        );
        assert_eq!(
            warmup.tool_choice,
            Some(serde_json::json!("none")),
            "warmup fixture must request no tool calls"
        );
        let prepared = client
            .prepare_outbound_request(warmup, false)
            .expect("DeepSeek Messages warmup prepares");
        assert_eq!(
            prepared.body["thinking"]["type"], "disabled",
            "warmup must put thinking disabled on the wire: {}",
            prepared.body
        );
        assert_eq!(
            prepared.body.get("tool_choice"),
            Some(&serde_json::json!({"type": "none"})),
            "cache warmup must not enable tools via server-default auto: {}",
            prepared.body
        );
    }

    #[test]
    fn non_anthropic_messages_lanes_ship_input_schema_verbatim_without_root_flattening() {
        // The tool-use documents define input_schema simply as "A JSON Schema
        // object defining the expected parameters for the tool"
        // (platform.claude.com/docs/en/agents-and-tools/tool-use/
        // implement-tool-use, fetched 2026-11-05) with no root-composition
        // restriction; the structured-outputs strict-restrictions list names
        // none either, and DeepSeek's Anthropic-compatible line documents
        // input_schema as fully supported. No record rejects root-level
        // enum/not anywhere. The recorded Anthropic 400 (f8e757322;
        // CHANGELOG 0.9.0; anthropics/claude-code#4886/#30212) is specific
        // to the genuine Anthropic validator, so every other Messages lane
        // ships the schema exactly as declared — one shared builder serves
        // DeepSeek, MiniMax, Model Studio, and Openmodel, and this pins all
        // four.
        for client in [
            deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL),
            minimax_test_client(),
            modelstudio_test_client(crate::config::MODELSTUDIO_TOKEN_PLAN_ANTHROPIC_BASE_URL),
            openmodel_test_client(),
        ] {
            let mut request = request_with("claude-sonnet-4-6", None, None, None);
            request.tools = Some(vec![root_union_tool("apply_patch", "Patch files")]);

            let body = client.build_anthropic_body(&request, true);

            let schema = &body["tools"][0]["input_schema"];
            assert!(
                schema.get("oneOf").is_some(),
                "a root union no record forbids must reach the wire verbatim: {schema}"
            );
            assert_eq!(
                schema["oneOf"][0]["required"],
                json!(["patch"]),
                "branches keep their own required groups: {schema}"
            );
            assert_eq!(
                body["tools"][0]["description"], "Patch files",
                "no constraint note is synthesized for a schema that ships as declared: {body}"
            );
        }
    }

    #[test]
    fn schemaless_mcp_tools_ship_an_empty_object_on_every_messages_lane() {
        // A schema-less MCP tool (`inputSchema` absent from the server
        // manifest) deserializes to JSON null via `#[serde(default)]` and
        // reaches this adapter unfiltered through `McpTool::to_api_tools`.
        // Pre-#146 every lane replaced a non-object root with `{}`; the
        // verbatim rewrite restored real schemas but left this edge shipping
        // `"input_schema": null`, which no Anthropic-compatible endpoint
        // accepts as a schema — and which the narrowing lane still refuses
        // to send, so the lanes disagreed. Pin the empty-object baseline on
        // every lane: real schemas stay verbatim, null becomes `{}`.
        for client in [
            deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL),
            minimax_test_client(),
            modelstudio_test_client(crate::config::MODELSTUDIO_TOKEN_PLAN_ANTHROPIC_BASE_URL),
            openmodel_test_client(),
            anthropic_test_client(None),
        ] {
            let mut request = request_with("claude-sonnet-4-6", None, None, None);
            request.tools = Some(vec![Tool {
                tool_type: None,
                name: "no_schema".to_string(),
                description: String::new(),
                input_schema: serde_json::Value::Null,
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: None,
                cache_control: None,
            }]);

            let body = client.build_anthropic_body(&request, true);

            assert_eq!(
                body["tools"][0]["input_schema"],
                json!({}),
                "a schema-less tool must not ship JSON null as its input_schema: {body}"
            );
            assert_eq!(
                body["tools"][0]["description"], "",
                "an empty-object schema synthesizes no constraint note: {body}"
            );

            // The relaxed variant of the same shape: an explicit
            // `strict: false` schema-less tool must land on the same `{}` —
            // a future sanitize pass that objectified null roots would
            // otherwise silently change which branch produces the empty
            // object (round-17 review).
            let mut request = request_with("claude-sonnet-4-6", None, None, None);
            request.tools = Some(vec![Tool {
                tool_type: None,
                name: "no_schema_relaxed".to_string(),
                description: String::new(),
                input_schema: serde_json::Value::Null,
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: Some(false),
                cache_control: None,
            }]);
            let body = client.build_anthropic_body(&request, true);
            assert_eq!(
                body["tools"][0]["input_schema"],
                json!({}),
                "a relaxed schema-less tool must still ship the empty object: {body}"
            );
        }
    }

    #[test]
    fn non_anthropic_messages_lane_ships_a_schema_the_registry_would_normalize() {
        // "Verbatim" means exactly as declared, not merely un-flattened: a
        // bare object is a shape the shared sanitize() normalization would
        // mutate (bare-object properties injection), so byte identity here
        // proves the verbatim branch runs no normalization at all.
        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);
        let mut tool = root_union_tool("mcp_bare", "MCP tool");
        tool.input_schema = json!({"type": "object"});
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![tool]);

        let body = client.build_anthropic_body(&request, true);

        assert_eq!(
            body["tools"][0]["input_schema"],
            json!({"type": "object"}),
            "the bare object must ship without the properties injection: {body}"
        );
    }

    #[test]
    fn registry_produced_patch_tool_ships_a_valid_union_on_the_verbatim_lane() {
        // The damage this PR's regression guards against starts upstream of
        // the adapter: the real registry pipeline (sanitize +
        // canonicalize_schema) pruned the builtin apply_patch schema's
        // required-only oneOf branches into `[{}, {}, {}]`, and the
        // verbatim Messages lanes forwarded it — a contract no argument can
        // satisfy, since every object matches all three empty branches
        // (review 5885719142). The end-to-end pin runs the ACTUAL
        // registry-produced tool through a non-native Messages lane: the
        // union reaches the wire with every branch group intact, so a
        // replacement-only call conforms to the advertised builtin
        // contract.
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = crate::tools::spec::ToolContext::new(tmp.path().to_path_buf());
        let registry = crate::tools::ToolRegistryBuilder::new()
            .with_patch_tools()
            .build(context);
        let patch_tool = registry
            .to_api_tools()
            .into_iter()
            .find(|tool| tool.name == "apply_patch")
            .expect("apply_patch registered");

        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);
        let mut request = request_with("deepseek-chat", None, None, None);
        request.tools = Some(vec![patch_tool.clone()]);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert_eq!(
            schema["oneOf"],
            json!([
                {"required": ["patch"]},
                {"required": ["replace"]},
                {"required": ["changes"]}
            ]),
            "the registry-produced union must reach the wire intact: {schema}"
        );

        // The shipped contract is satisfiable for every supported call
        // shape: a compiled validator accepts a replacement-only argument
        // — the exact case the pruned `oneOf: [{}, {}, {}]` shape rejected.
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(schema)
            .expect("the shipped builtin contract must compile");
        assert!(
            validator.is_valid(&json!({"replace": [{"path": "a.txt", "content": "hi"}]})),
            "a replacement-only call must conform to the shipped union: {schema}"
        );
        assert!(
            validator.is_valid(&json!({"patch": "--- a/x\n+++ b/x\n"})),
            "a patch-only call must conform to the shipped union: {schema}"
        );
    }

    struct TypedRequiredOnlyUnionFixture;

    #[async_trait::async_trait]
    impl crate::tools::spec::ToolSpec for TypedRequiredOnlyUnionFixture {
        fn name(&self) -> &str {
            "typed_union_probe"
        }

        fn description(&self) -> &str {
            "typed required-only union fixture"
        }

        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "a": {"type": "string"},
                    "b": {"type": "string"}
                },
                "oneOf": [
                    {"type": "object", "required": ["a"]},
                    {"type": "object", "required": ["b"]}
                ]
            })
        }

        fn capabilities(&self) -> Vec<crate::tools::spec::ToolCapability> {
            vec![crate::tools::spec::ToolCapability::ReadOnly]
        }

        async fn execute(
            &self,
            _input: Value,
            _context: &crate::tools::spec::ToolContext,
        ) -> Result<crate::tools::spec::ToolResult, crate::tools::spec::ToolError> {
            Ok(crate::tools::spec::ToolResult::success("ok"))
        }
    }

    #[test]
    fn registry_produced_typed_required_only_union_ships_a_valid_contract_on_the_compatible_lane() {
        // The untyped builtin pin above exercises the registry-produced
        // patch tool, whose branches carry no `type` — the TYPED variant
        // (`{type: "object", required: [...]}` per branch) reached the
        // compatible-Messages lane with both branches collapsed into
        // identical all-accepting `{type: "object"}` schemas: the bare-
        // object injection added a synthetic empty `properties` map that
        // the pruner read as the branch's own declaration (review
        // 5910284697). The end-to-end pin runs the ACTUAL registry-
        // produced typed union through the same non-native Messages lane:
        // every required group must reach the wire intact, and an a-only
        // argument must conform while an a-and-b argument stays rejected.
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = crate::tools::spec::ToolContext::new(tmp.path().to_path_buf());
        let registry = crate::tools::ToolRegistryBuilder::new()
            .with_tool(std::sync::Arc::new(TypedRequiredOnlyUnionFixture))
            .build(context);
        let union_tool = registry
            .to_api_tools()
            .into_iter()
            .find(|tool| tool.name == "typed_union_probe")
            .expect("typed union tool registered");

        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);
        let mut request = request_with("deepseek-chat", None, None, None);
        request.tools = Some(vec![union_tool.clone()]);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert_eq!(
            schema["oneOf"],
            json!([
                {"type": "object", "required": ["a"]},
                {"type": "object", "required": ["b"]}
            ]),
            "the registry-produced typed union must reach the wire intact: {schema}"
        );

        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(schema)
            .expect("the shipped typed contract must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "an a-only call must conform to the shipped union: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({"a": "x", "b": "y"})),
            "an argument satisfying both branches must stay rejected: {schema}"
        );
    }

    #[test]
    fn keyword_named_property_reaches_the_native_lane_verbatim() {
        // Review 5986025535: a property literally named `dependentSchemas`
        // is a name in the properties map, not the keyword. The generic
        // walk dispatched the name as the keyword, treated the property's
        // schema as a dependency map, and pruned the enum literal's
        // `required` into `{}` — the advertised enum changed and the
        // original argument stopped validating. The literal must reach the
        // native Messages wire byte-for-byte.
        let mcp_like_tool = crate::models::Tool {
            tool_type: None,
            name: "mcp__inspector__deps".to_string(),
            description: "deps probe".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "dependentSchemas": {"enum": [{"required": ["x"]}]}
                }
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };

        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![mcp_like_tool]);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert_eq!(
            schema["properties"]["dependentSchemas"]["enum"],
            json!([{"required": ["x"]}]),
            "the enum literal under a keyword-shaped property name must ship verbatim: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(schema)
            .expect("the shipped schema must compile");
        assert!(
            validator.is_valid(&json!({"dependentSchemas": {"required": ["x"]}})),
            "the original enum-admitted argument must validate against the shipped schema: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({"dependentSchemas": {}})),
            "the corruption-admitted value must stay rejected: {schema}"
        );
    }

    #[test]
    fn object_valued_root_enum_reaches_the_native_lane_verbatim() {
        // Review 5911391551: discovered live MCP tools clone their
        // inputSchema into the catalog WITHOUT registry preprocessing, so
        // the native-identity Messages branch's sanitizer is the only pass
        // that sees this schema — and its generic recursion used to
        // normalize a schema-shaped enum ENTRY (instance data, not a
        // subschema), pruning the literal object's `required` into `{}`.
        // The original permitted argument would be excluded and a
        // different value advertised. The enum must reach the wire
        // byte-for-byte.
        let mcp_like_tool = crate::models::Tool {
            tool_type: None,
            name: "mcp__inspector__pick".to_string(),
            description: "pick a literal".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "required": {"type": "array", "items": {"type": "string"}}
                },
                "enum": [{"required": ["x"]}]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };

        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![mcp_like_tool]);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert_eq!(
            schema["enum"],
            json!([{"required": ["x"]}]),
            "the object-valued enum entry is instance data and must ship verbatim: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(schema)
            .expect("the shipped schema must compile");
        assert!(
            validator.is_valid(&json!({"required": ["x"]})),
            "the original enum-admitted argument must conform to the shipped contract: {schema}"
        );
    }

    #[test]
    fn anthropic_identity_narrows_even_on_a_proxy_base_url() {
        // Provider identity stays in the gate because ANTHROPIC_BASE_URL-style
        // overrides commonly front the genuine validator through a proxy: a
        // native-identity client at a non-anthropic.com base URL must still
        // narrow, which is the only behavior that distinguishes the identity
        // disjunct from the endpoint clause.
        let client = anthropic_test_client(Some("https://proxy.example.org"));
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![root_union_tool("apply_patch", "Patch files")]);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert!(
            schema.get("oneOf").is_none(),
            "the Anthropic identity alone must narrow on a proxy base URL: {schema}"
        );
        assert_eq!(
            body["tools"][0]["description"],
            "Patch files\n\nExactly one of these parameter groups must be provided: `changes` | `patch`.",
            "the dropped constraint is still surfaced through the proxy: {}",
            body["tools"][0]["description"]
        );
    }

    #[test]
    fn anthropic_lane_narrows_the_recorded_root_composition_keywords() {
        // The genuine Anthropic endpoint is recorded rejecting root-level
        // oneOf/anyOf/allOf with HTTP 400 "input_schema does not support
        // oneOf, allOf, or anyOf at the top level" (f8e757322, 2026-07-11;
        // CHANGELOG 0.9.0; anthropics/claude-code#4886/#30212), so this lane
        // strips exactly those keywords, merges branch properties into the
        // root, and surfaces the dropped constraint as a description note.
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![
            root_union_tool("apply_patch", "Patch files"),
            root_union_tool("apply_changes", ""),
        ]);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert!(
            schema.get("oneOf").is_none(),
            "the recorded rejection bars a root oneOf on this lane: {schema}"
        );
        assert!(
            schema["properties"].get("patch").is_some()
                && schema["properties"].get("changes").is_some(),
            "branch properties are merged into the root so the model keeps its vocabulary: {schema}"
        );
        assert!(
            body["tools"][0]["description"]
                .as_str()
                .unwrap()
                .starts_with("Patch files\n\nExactly one of these parameter groups"),
            "the dropped exactly-one constraint is surfaced as a note: {}",
            body["tools"][0]["description"]
        );
        assert_eq!(
            body["tools"][1]["description"],
            "Exactly one of these parameter groups must be provided: `changes` | `patch`.",
            "an empty description is replaced by the note alone: {body}"
        );
    }

    #[test]
    fn anthropic_lane_keeps_unrecorded_keywords_verbatim() {
        // The recorded 400 names only top-level oneOf/allOf/anyOf. The old
        // Responses-style flatten also stripped root enum/not, dependent
        // keywords, and non-object roots with no record behind them; this
        // pins that the narrowed pass preserves all of them.
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![Tool {
            tool_type: None,
            name: "pick_mode".to_string(),
            description: "Pick a mode".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"mode": {"type": "string"}},
                "not": {"type": "integer"},
                "dependentRequired": {"mode": ["confirm"]},
                "dependentSchemas": {
                    "mode": {
                        "properties": {"confirm": {"type": "boolean"}},
                        "required": ["confirm"]
                    }
                }
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }]);
        let enum_root = Tool {
            tool_type: None,
            name: "style".to_string(),
            description: "Style".to_string(),
            input_schema: json!({
                "type": "string",
                "enum": ["compact", "full"]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };
        request.tools.as_mut().unwrap().push(enum_root);

        let body = client.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert_eq!(schema["type"], "object", "root type stays as declared");
        assert_eq!(
            schema["dependentRequired"],
            json!({"mode": ["confirm"]}),
            "dependent keywords are not in any record and stay verbatim: {schema}"
        );
        assert_eq!(
            schema["dependentSchemas"],
            json!({
                "mode": {
                    "properties": {"confirm": {"type": "boolean"}},
                    "required": ["confirm"]
                }
            }),
            "a well-formed dependent schema ships byte-identically: {schema}"
        );
        assert_eq!(
            schema["not"],
            json!({"type": "integer"}),
            "root not is not in any record and stays verbatim: {schema}"
        );
        assert_eq!(
            body["tools"][0]["description"], "Pick a mode",
            "no note is synthesized without a dropped root composition: {body}"
        );
        let enum_schema = &body["tools"][1]["input_schema"];
        assert_eq!(
            enum_schema,
            &json!({
                "type": "string",
                "enum": ["compact", "full"]
            }),
            "a non-object root with enum ships byte-identically: {enum_schema}"
        );
    }

    fn custom_wire_test_client(name: &str, base_url: &str) -> DeepSeekClient {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut providers = crate::config::ProvidersConfig::default();
        providers.custom.insert(
            name.to_string(),
            crate::config::ProviderConfig {
                api_key: Some("test-key".to_string()),
                base_url: Some(base_url.to_string()),
                wire: Some("anthropic".to_string()),
                ..Default::default()
            },
        );
        let config = crate::config::Config {
            provider: Some(name.to_string()),
            providers: Some(providers),
            ..Default::default()
        };
        DeepSeekClient::new(&config).expect("custom anthropic-wire client constructs")
    }

    #[test]
    fn custom_anthropic_wire_clients_narrow_by_first_party_endpoint() {
        // The recorded 400 comes from the api.anthropic.com validator, not
        // from a provider identity: a custom `wire = "anthropic"` provider
        // pointed at a first-party base URL gets the same narrowing the
        // thinking gates apply (is_native_anthropic_base_url), while one
        // pointed at a third-party gateway ships the schema verbatim.
        let native = custom_wire_test_client("byok-native", "https://api.anthropic.com");
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![root_union_tool("apply_patch", "Patch files")]);

        let body = native.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert!(
            schema.get("oneOf").is_none(),
            "a first-party base URL must narrow the recorded rejection: {schema}"
        );
        assert_eq!(
            body["tools"][0]["description"],
            "Patch files\n\nExactly one of these parameter groups must be provided: `changes` | `patch`.",
            "the dropped constraint is surfaced on the first-party lane: {body}"
        );

        let gateway = custom_wire_test_client("byok-gateway", "https://relay.example.com/v1");
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(vec![root_union_tool("apply_patch", "Patch files")]);

        let body = gateway.build_anthropic_body(&request, true);

        let schema = &body["tools"][0]["input_schema"];
        assert!(
            schema.get("oneOf").is_some(),
            "a third-party gateway with no record must ship the union verbatim: {schema}"
        );
        assert_eq!(
            body["tools"][0]["description"], "Patch files",
            "no note is synthesized on a verbatim lane: {body}"
        );
    }

    #[test]
    fn sampling_params_dropped_for_every_model_from_opus_4_7_on() {
        // The sampling restriction blankets every model released after
        // Opus 4.6; sending temperature/top_p to any of these would brick
        // the request, so the body must omit them. The datestamped spelling
        // pins the substring match against snapshot suffixes.
        for model in [
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-opus-5-20260101",
            "claude-sonnet-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5",
            "claude-mythos-5",
        ] {
            let client = test_client();
            let request = request_with(model, None, Some(0.7), Some(0.9));
            let body = client.build_anthropic_body(&request, true);
            assert!(
                body.get("temperature").is_none() && body.get("top_p").is_none(),
                "{model} must not receive sampling params: {body}"
            );
        }

        // Older models keep their sampling params (temperature wins when
        // both are set). The pre-4.7 generations stay ungated, so a future
        // over-broad arm like `contains("opus-4-")` cannot slip through.
        for model in ["claude-sonnet-4-6", "claude-opus-4-6", "claude-haiku-4-5"] {
            let client = test_client();
            let request = request_with(model, None, Some(0.7), Some(0.9));
            let body = client.build_anthropic_body(&request, true);
            let sent = body["temperature"].as_f64().expect("temperature kept");
            assert!(
                (sent - 0.7).abs() < 1e-3,
                "older models keep temperature: {body}"
            );
        }
        let client = test_client();
        let request = request_with("claude-sonnet-4-6", None, None, Some(0.9));
        let body = client.build_anthropic_body(&request, true);
        let sent = body["top_p"].as_f64().expect("top_p kept");
        assert!((sent - 0.9).abs() < 1e-3, "older models keep top_p: {body}");
    }

    #[test]
    fn body_keeps_native_cache_control_on_system_and_tools() {
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", Some("high"), None, None);
        request.tools = Some(vec![Tool {
            tool_type: None,
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            input_schema: json!({"type": "object", "additionalProperties": false}),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(true),
            cache_control: None,
        }]);

        let body = client.build_anthropic_body(&request, true);

        assert_eq!(
            body.pointer("/system/0/cache_control/type")
                .and_then(Value::as_str),
            Some("ephemeral"),
            "system cache_control must survive natively: {body}"
        );
        assert_eq!(
            body.pointer("/tools/0/strict").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            body.pointer("/tools/0/cache_control/type")
                .and_then(Value::as_str),
            Some("ephemeral"),
            "breakpoint 1 lands on the last tool: {body}"
        );
        // Breakpoint 2 lands on the latest user turn's last block.
        assert_eq!(
            body.pointer("/messages/0/content/0/cache_control/type")
                .and_then(Value::as_str),
            Some("ephemeral")
        );
    }

    #[test]
    fn body_maps_reasoning_effort_to_adaptive_thinking_and_effort() {
        let client = test_client();

        let body = client.build_anthropic_body(
            &request_with("claude-sonnet-4-6", Some("high"), None, None),
            true,
        );
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("adaptive")
        );
        assert_eq!(
            body.pointer("/output_config/effort")
                .and_then(Value::as_str),
            Some("high")
        );

        let body = client.build_anthropic_body(
            &request_with("claude-opus-4-8", Some("xhigh"), None, None),
            true,
        );
        assert_eq!(
            body.pointer("/output_config/effort")
                .and_then(Value::as_str),
            Some("max")
        );

        let body = client.build_anthropic_body(
            &request_with("claude-sonnet-4-6", Some("off"), None, None),
            true,
        );
        assert!(body.get("thinking").is_none(), "off omits thinking: {body}");
        assert!(body.get("output_config").is_none());

        // Haiku is not thinking-capable: no thinking, no effort.
        let body = client.build_anthropic_body(
            &request_with("claude-haiku-4-5", Some("high"), None, None),
            true,
        );
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
    }

    #[test]
    fn compat_gateway_sends_enabled_budget_thinking_instead_of_adaptive() {
        // #4978: strict Anthropic-compatible gateways (e.g. Sensenova) reject
        // {"type":"adaptive"} with a 400; non-native routes must send the
        // documented enabled+budget shape and no output_config.
        let client = anthropic_test_client(Some("https://api.sensenova.example/v1"));

        let mut request = request_with("claude-sonnet-4-6", Some("high"), None, None);
        request.max_tokens = 64_000;
        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("enabled"),
            "{body}"
        );
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(Value::as_u64),
            Some(16_384)
        );
        assert!(body.get("output_config").is_none(), "{body}");

        // Effort tiers map onto budgets, capped below max_tokens.
        let mut request = request_with("claude-sonnet-4-6", Some("max"), None, None);
        request.max_tokens = 64_000;
        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(Value::as_u64),
            Some(32_768)
        );
        let mut request = request_with("claude-sonnet-4-6", Some("max"), None, None);
        request.max_tokens = 8_000;
        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(Value::as_u64),
            Some(7_999),
            "budget stays below max_tokens: {body}"
        );

        // Unspecified effort defaults to the "high" tier.
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.max_tokens = 64_000;
        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("enabled")
        );
        assert_eq!(
            body.pointer("/thinking/budget_tokens")
                .and_then(Value::as_u64),
            Some(16_384)
        );

        // "off" and requests too small for the 1024-token minimum budget
        // omit thinking entirely.
        let mut request = request_with("claude-sonnet-4-6", Some("off"), None, None);
        request.max_tokens = 64_000;
        let body = client.build_anthropic_body(&request, true);
        assert!(body.get("thinking").is_none(), "{body}");
        let body = client.build_anthropic_body(
            &request_with("claude-sonnet-4-6", Some("high"), None, None),
            true,
        );
        assert!(
            body.get("thinking").is_none(),
            "max_tokens=1024 cannot fit the minimum budget: {body}"
        );

        // The native route keeps adaptive; the compat shape is only for
        // non-anthropic.com hosts.
        let native = test_client().build_anthropic_body(
            &request_with("claude-sonnet-4-6", Some("high"), None, None),
            true,
        );
        assert_eq!(
            native.pointer("/thinking/type").and_then(Value::as_str),
            Some("adaptive")
        );
    }

    #[test]
    fn dangling_tool_use_gets_placeholder_tool_result() {
        // #5002: an orphaned tool_use with no matching tool_result poisons
        // the conversation with repeated 400s; request preparation must
        // repair it with an explicit placeholder result.
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "run both tools".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "toolu_ok".to_string(),
                        name: "read_file".to_string(),
                        input: json!({"path": "a.txt"}),
                        caller: None,
                        thought_signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_orphan".to_string(),
                        name: "task".to_string(),
                        input: json!({}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            // Pre-dispatch failure left only one tool_result behind.
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_ok".to_string(),
                    content: "contents".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
            // Trailing assistant tool_use with no user turn at all.
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "toolu_tail".to_string(),
                    name: "task".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                }],
            },
        ];

        let body = client.build_anthropic_body(&request, true);
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 5, "a repair turn is appended: {body}");

        // The orphaned id gets a leading placeholder; the answered one is
        // untouched (no duplicate result).
        let repaired = messages[2]["content"].as_array().expect("user content");
        assert_eq!(repaired.len(), 2, "{body}");
        assert_eq!(repaired[0]["type"].as_str(), Some("tool_result"));
        assert_eq!(repaired[0]["tool_use_id"].as_str(), Some("toolu_orphan"));
        assert_eq!(
            repaired[0]["content"].as_str(),
            Some(UNEXECUTED_TOOL_RESULT)
        );
        assert_eq!(repaired[0]["is_error"].as_bool(), Some(true));
        assert_eq!(repaired[1]["tool_use_id"].as_str(), Some("toolu_ok"));
        assert_eq!(repaired[1]["content"].as_str(), Some("contents"));

        // The trailing tool_use gains a synthesized user turn.
        assert_eq!(messages[4]["role"].as_str(), Some("user"));
        let tail = messages[4]["content"].as_array().expect("tail content");
        assert_eq!(tail.len(), 1, "{body}");
        assert_eq!(tail[0]["type"].as_str(), Some("tool_result"));
        assert_eq!(tail[0]["tool_use_id"].as_str(), Some("toolu_tail"));
        assert_eq!(tail[0]["content"].as_str(), Some(UNEXECUTED_TOOL_RESULT));

        // A fully answered history is left alone.
        request.messages.truncate(3);
        request.messages[1].content.retain(
            |block| !matches!(block, ContentBlock::ToolUse { id, ..} if id == "toolu_orphan"),
        );
        let body = client.build_anthropic_body(&request, true);
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3, "no repair turn appended: {body}");
        let untouched = messages[2]["content"].as_array().expect("user content");
        assert_eq!(untouched.len(), 1, "{body}");
        assert_eq!(untouched[0]["tool_use_id"].as_str(), Some("toolu_ok"));
    }

    #[test]
    fn modelstudio_messages_body_requests_thinking_with_budget() {
        // Model Studio's Anthropic-compatible endpoint documents the portable
        // {"type":"enabled","budget_tokens":N} shape plus {"type":"disabled"}
        // (alibabacloud.com/help/en/model-studio/anthropic-api-messages).
        let client = modelstudio_test_client(
            "https://token-plan.ap-southeast-1.maas.aliyuncs.com/apps/anthropic",
        );

        let mut request = request_with("qwen3.8-max", Some("high"), None, None);
        request.max_tokens = 64_000;
        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("enabled"),
            "{body}"
        );
        assert!(
            body.pointer("/thinking/budget_tokens")
                .and_then(Value::as_u64)
                .is_some(),
            "{body}"
        );
        assert!(body.get("output_config").is_none(), "{body}");
        assert_eq!(
            body.get("model").and_then(Value::as_str),
            Some("qwen3.8-max"),
            "{body}"
        );

        // An explicit "off" is honored on the wire instead of silently
        // falling through to the server default (thinking-ON for qwen3.x).
        let mut request = request_with("qwen3.8-max", Some("off"), None, None);
        request.max_tokens = 64_000;
        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("disabled"),
            "{body}"
        );
    }

    #[test]
    fn deepseek_messages_body_retires_aliases_and_keeps_thinking_control() {
        let client = deepseek_test_client(crate::config::DEFAULT_DEEPSEEK_ANTHROPIC_BASE_URL);

        let chat = client.build_anthropic_body(
            &request_with("deepseek-chat", Some("off"), None, None),
            true,
        );
        assert_eq!(
            chat.get("model").and_then(Value::as_str),
            Some(crate::config::DEEPSEEK_ALIAS_REPLACEMENT)
        );
        assert_eq!(
            chat.pointer("/thinking/type").and_then(Value::as_str),
            Some("disabled")
        );

        let reasoner = client.build_anthropic_body(
            &request_with("deepseek-reasoner", Some("high"), None, None),
            true,
        );
        assert_eq!(
            reasoner.get("model").and_then(Value::as_str),
            Some(crate::config::DEEPSEEK_ALIAS_REPLACEMENT)
        );
        assert_eq!(
            reasoner.pointer("/thinking/type").and_then(Value::as_str),
            Some("adaptive")
        );
        assert_eq!(
            reasoner
                .pointer("/output_config/effort")
                .and_then(Value::as_str),
            Some("high")
        );

        let custom = deepseek_test_client("https://messages.example/v1");
        let custom_body = custom.build_anthropic_body(
            &request_with("deepseek-reasoner", Some("high"), None, None),
            true,
        );
        assert_eq!(
            custom_body.get("model").and_then(Value::as_str),
            Some("deepseek-reasoner")
        );
    }

    #[test]
    fn omitted_alias_effort_is_migrated_into_deepseek_messages_body() {
        for (alias, expected_effort, expected_thinking) in [
            ("deepseek-chat", "off", "disabled"),
            ("deepseek-reasoner", "high", "adaptive"),
        ] {
            let mut config = crate::config::Config {
                provider: Some("deepseek-anthropic".to_string()),
                providers: Some(crate::config::ProvidersConfig {
                    deepseek_anthropic: crate::config::ProviderConfig {
                        api_key: Some("test-key".to_string()),
                        model: Some(alias.to_string()),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert!(
                config.reasoning_effort().is_none(),
                "fixture must omit effort"
            );

            crate::config::normalize_model_config_for_test(&mut config);
            let client = DeepSeekClient::new(&config).expect("DeepSeek Messages client");
            let model = config.default_model();
            let body = client.build_anthropic_body(
                &request_with(&model, config.reasoning_effort(), None, None),
                true,
            );

            assert_eq!(
                body.get("model").and_then(Value::as_str),
                Some(crate::config::DEEPSEEK_ALIAS_REPLACEMENT),
                "{alias}: {body}"
            );
            assert_eq!(config.reasoning_effort(), Some(expected_effort));
            assert_eq!(
                body.pointer("/thinking/type").and_then(Value::as_str),
                Some(expected_thinking),
                "{alias}: {body}"
            );
            if alias == "deepseek-reasoner" {
                assert_eq!(
                    body.pointer("/output_config/effort")
                        .and_then(Value::as_str),
                    Some("high"),
                    "{body}"
                );
            } else {
                assert!(body.get("output_config").is_none(), "{body}");
            }
        }
    }

    #[test]
    fn minimax_body_uses_supported_thinking_controls() {
        let client = minimax_test_client();
        let body =
            client.build_anthropic_body(&request_with("MiniMax-M3", Some("off"), None, None), true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("disabled")
        );
        assert!(body.get("output_config").is_none(), "{body}");

        let mut enabled_bodies = Vec::new();
        for effort in ["high", "max"] {
            let body = client
                .build_anthropic_body(&request_with("MiniMax-M3", Some(effort), None, None), true);
            assert_eq!(
                body.pointer("/thinking/type").and_then(Value::as_str),
                Some("adaptive"),
                "{effort}: {body}"
            );
            assert!(body.get("output_config").is_none(), "{effort}: {body}");
            enabled_bodies.push(body);
        }
        assert_eq!(
            enabled_bodies[0].get("thinking"),
            enabled_bodies[1].get("thinking"),
            "MiniMax high/max select the same untiered adaptive wire control"
        );
    }

    #[test]
    fn minimax_messages_reasoning_controls_require_exact_first_party_m3_route() {
        for (base_url, model) in [
            (
                "https://gateway.example/anthropic",
                crate::config::DEFAULT_MINIMAX_MODEL,
            ),
            (
                crate::config::DEFAULT_MINIMAX_ANTHROPIC_BASE_URL,
                "MiniMax-M2",
            ),
        ] {
            let client = minimax_test_client_for(base_url);
            for effort in ["off", "high", "max"] {
                let body = client
                    .build_anthropic_body(&request_with(model, Some(effort), None, None), true);
                assert!(
                    body.get("thinking").is_none(),
                    "{base_url} {model} {effort}: {body}"
                );
                assert!(
                    body.get("output_config").is_none(),
                    "{base_url} {model} {effort}: {body}"
                );
            }
        }
    }

    #[test]
    fn body_drops_sampling_params_for_models_that_reject_them() {
        let client = test_client();

        let body = client.build_anthropic_body(
            &request_with("claude-opus-4-8", None, Some(0.7), Some(0.9)),
            true,
        );
        assert!(body.get("temperature").is_none(), "{body}");
        assert!(body.get("top_p").is_none(), "{body}");

        // Older models accept ONE of temperature / top_p (temperature wins).
        let body = client.build_anthropic_body(
            &request_with("claude-sonnet-4-6", None, Some(0.7), Some(0.9)),
            true,
        );
        assert_eq!(
            body.get("temperature").and_then(Value::as_f64),
            Some(f64::from(0.7f32))
        );
        assert!(body.get("top_p").is_none(), "never send both: {body}");
    }

    #[test]
    fn body_replays_signed_thinking_and_drops_unsigned_placeholders() {
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "do the thing".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "signed reasoning".to_string(),
                        signature: Some("sig-abc".to_string()),
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::Thinking {
                        thinking: "(reasoning omitted)".to_string(),
                        signature: None,
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({"path": "a.txt"}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: "contents".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];

        let body = client.build_anthropic_body(&request, true);
        let assistant = &body["messages"][1]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(2));
        assert_eq!(
            assistant[0]["signature"].as_str(),
            Some("sig-abc"),
            "signed thinking replays verbatim: {assistant}"
        );
        assert_eq!(assistant[1]["type"].as_str(), Some("tool_use"));
        assert!(
            assistant[1].get("caller").is_none(),
            "internal caller metadata must not reach the wire"
        );
        assert_eq!(
            body["messages"][2]["content"][0]["type"].as_str(),
            Some("tool_result")
        );
    }

    #[test]
    fn body_replays_redacted_thinking_blocks_byte_exact() {
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "do the thing".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: None,
                        state: None,
                        redacted_data: Some("ENC_REDACTED_PAYLOAD".to_string()),
                        reasoning_details: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({"path": "a.txt"}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: "contents".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];

        let body = client.build_anthropic_body(&request, true);
        let assistant = &body["messages"][1]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(2));
        assert_eq!(assistant[0]["type"].as_str(), Some("redacted_thinking"));
        assert_eq!(assistant[0]["data"].as_str(), Some("ENC_REDACTED_PAYLOAD"));
        assert_eq!(assistant[1]["type"].as_str(), Some("tool_use"));
    }

    #[test]
    fn body_replays_signature_only_omitted_display_thinking() {
        // Claude 4.6+ ships `display: "omitted"` thinking: empty text with
        // the encrypted signature. Dropping it would strip the block
        // Anthropic requires back in tool loops.
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "do the thing".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: Some("sig-omitted".to_string()),
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: "contents".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];

        let body = client.build_anthropic_body(&request, true);
        let assistant = &body["messages"][1]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(2));
        assert_eq!(assistant[0]["type"].as_str(), Some("thinking"));
        assert_eq!(assistant[0]["thinking"].as_str(), Some(""));
        assert_eq!(assistant[0]["signature"].as_str(), Some("sig-omitted"));
    }

    #[test]
    fn body_preserves_multi_block_thinking_sequence_in_wire_order() {
        // Adaptive/interleaved thinking emits several thinking blocks per
        // assistant turn; the API requires the entire sequence replayed
        // unmodified and in order.
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "first block".to_string(),
                    signature: Some("sig-1".to_string()),
                    state: None,
                    redacted_data: None,
                    reasoning_details: None,
                },
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                    state: None,
                    redacted_data: Some("ENC_SECOND".to_string()),
                    reasoning_details: None,
                },
                ContentBlock::Thinking {
                    thinking: "third block".to_string(),
                    signature: Some("sig-3".to_string()),
                    state: None,
                    redacted_data: None,
                    reasoning_details: None,
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        }];

        let body = client.build_anthropic_body(&request, true);
        let assistant = &body["messages"][0]["content"];
        let types: Vec<&str> = assistant
            .as_array()
            .expect("content array")
            .iter()
            .map(|block| block["type"].as_str().expect("block type"))
            .collect();
        assert_eq!(
            types,
            vec!["thinking", "redacted_thinking", "thinking", "tool_use"],
            "wire order must match the captured sequence: {assistant}"
        );
        assert_eq!(assistant[0]["signature"].as_str(), Some("sig-1"));
        assert_eq!(assistant[1]["data"].as_str(), Some("ENC_SECOND"));
        assert_eq!(assistant[2]["signature"].as_str(), Some("sig-3"));
    }

    #[test]
    fn disabled_thinking_strips_thinking_from_the_final_tool_turn() {
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-5", Some("off"), None, None);
        request.messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "older turn reasoning".to_string(),
                        signature: Some("sig-old".to_string()),
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::Text {
                        text: "older answer".to_string(),
                        cache_control: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "continue with tools".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "current tool turn reasoning".to_string(),
                        signature: Some("sig-current".to_string()),
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: "contents".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];

        let body = client.build_anthropic_body(&request, true);
        // Thinking is disabled on the wire (omitted param on a pre-5 model):
        // the current tool-use turn must lose its thinking block, older
        // positions are server-ignored and stay untouched.
        assert!(body.get("thinking").is_none(), "{body}");
        let older = &body["messages"][0]["content"];
        assert_eq!(older[0]["type"].as_str(), Some("thinking"));
        let current = &body["messages"][2]["content"];
        assert_eq!(current.as_array().map(Vec::len), Some(1));
        assert_eq!(current[0]["type"].as_str(), Some("tool_use"));
    }

    #[test]
    fn disabled_thinking_keeps_blocks_on_adaptive_by_default_models() {
        // Claude 5 generation runs adaptive thinking when the `thinking`
        // field is omitted, so replayed thinking stays valid and must not be
        // stripped from the final tool turn.
        let client = test_client();
        let mut request = request_with("claude-sonnet-5", Some("off"), None, None);
        request.messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "current tool turn reasoning".to_string(),
                    signature: Some("sig-current".to_string()),
                    state: None,
                    redacted_data: None,
                    reasoning_details: None,
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        }];

        let body = client.build_anthropic_body(&request, true);
        let assistant = &body["messages"][0]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(2));
        assert_eq!(assistant[0]["type"].as_str(), Some("thinking"));
    }

    #[test]
    fn enabled_thinking_never_strips_the_final_tool_turn() {
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", Some("high"), None, None);
        request.max_tokens = 8_192;
        request.messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "current tool turn reasoning".to_string(),
                    signature: Some("sig-current".to_string()),
                    state: None,
                    redacted_data: None,
                    reasoning_details: None,
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        }];

        let body = client.build_anthropic_body(&request, true);
        assert_eq!(
            body.pointer("/thinking/type").and_then(Value::as_str),
            Some("adaptive"),
            "native routes run thinking on for a real effort tier: {body}"
        );
        let assistant = &body["messages"][0]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(2));
        assert_eq!(assistant[0]["type"].as_str(), Some("thinking"));
    }

    #[test]
    fn unformable_thinking_budget_counts_as_disabled_and_strips() {
        // On a gateway without adaptive support, a max_tokens too small for
        // the minimum budget leaves the request without a `thinking` field —
        // thinking is off on the wire, so the current tool turn must lose
        // its thinking block exactly like an explicit off.
        let client = anthropic_test_client(Some("https://gateway.example.com/anthropic"));
        let mut request = request_with("claude-sonnet-4-6", Some("high"), None, None);
        request.max_tokens = 1_024;
        request.messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "current tool turn reasoning".to_string(),
                    signature: Some("sig-current".to_string()),
                    state: None,
                    redacted_data: None,
                    reasoning_details: None,
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        }];

        let body = client.build_anthropic_body(&request, true);
        assert!(body.get("thinking").is_none(), "{body}");
        let assistant = &body["messages"][0]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(1));
        assert_eq!(assistant[0]["type"].as_str(), Some("tool_use"));
    }

    #[test]
    fn disabled_thinking_strips_on_opus_4_7_and_4_8() {
        // Adaptive thinking is off by default on Opus 4.7/4.8 ("requests with
        // no thinking field run without thinking, matching Opus 4.6
        // behavior" — model migration guide), so omission there must strip
        // the current tool turn exactly like an explicit off. These models
        // previously sat on the adaptive-on-omission list and the strip
        // never fired, so replayed signed thinking rode into a request whose
        // wire runs without thinking — the first-party API silently strips
        // it (thinking-after-disable degrades gracefully), but strict
        // gateways may reject the conflict outright.
        for model in ["claude-opus-4-7", "claude-opus-4-8"] {
            let client = test_client();
            let mut request = request_with(model, Some("off"), None, None);
            request.messages = vec![Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "current tool turn reasoning".to_string(),
                        signature: Some("sig-current".to_string()),
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            }];

            let body = client.build_anthropic_body(&request, true);
            let assistant = &body["messages"][0]["content"];
            assert_eq!(
                assistant.as_array().map(Vec::len),
                Some(1),
                "{model}: thinking must be stripped from the final tool turn: {body}"
            );
            assert_eq!(assistant[0]["type"].as_str(), Some("tool_use"));
        }
    }

    #[test]
    fn sse_redacted_content_block_start_decodes_through_the_stream_decoder() {
        // The exact event whose decode used to drop the turn's block: a
        // `redacted_thinking` content_block_start through the SSE decoder.
        // The contract-violating no-data form must still decode (empty
        // payload + capture warn) instead of failing the event and silently
        // losing the block.
        use crate::models::ContentBlockStart;

        let decode = |line: &str| {
            convert_anthropic_sse_data(line)
                .expect("content_block_start must be recognized")
                .expect("decode must succeed")
        };

        let event = decode(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"ENC"}}"#,
        );
        match event {
            StreamEvent::ContentBlockStart {
                index,
                content_block: ContentBlockStart::RedactedThinking { data },
            } => {
                assert_eq!(index, 1);
                assert_eq!(data, "ENC");
            }
            other => panic!("unexpected event for redacted start: {other:?}"),
        }

        let malformed = decode(
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking"}}"#,
        );
        match malformed {
            StreamEvent::ContentBlockStart {
                content_block: ContentBlockStart::RedactedThinking { data },
                ..
            } => assert_eq!(data, "", "missing data must default to an empty payload"),
            other => panic!("unexpected event for malformed redacted start: {other:?}"),
        }
    }

    #[test]
    fn non_native_gateways_never_receive_redacted_thinking_blocks() {
        // Conservative withholding: the docs promise nothing about
        // third-party gateways understanding `redacted_thinking`, and a
        // strict Messages-compatible gateway would reject the unknown type.
        let client = anthropic_test_client(Some("https://gateway.example.com/anthropic"));
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                    state: None,
                    redacted_data: Some("ENC_REDACTED".to_string()),
                    reasoning_details: None,
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
        }];

        let body = client.build_anthropic_body(&request, true);
        let wire = body.to_string();
        assert!(
            !wire.contains("redacted_thinking") && !wire.contains("ENC_REDACTED"),
            "non-native gateway must not receive redacted blocks: {body}"
        );
        let assistant = &body["messages"][0]["content"];
        assert_eq!(assistant.as_array().map(Vec::len), Some(1));

        // First-party Anthropic keeps the block: it can decrypt it.
        let native = test_client().build_anthropic_body(&request, true);
        assert!(
            native.to_string().contains("ENC_REDACTED"),
            "first-party route must replay redacted blocks: {native}"
        );
    }

    #[test]
    fn gateway_withhold_drops_messages_that_only_carried_redacted_blocks() {
        // A redacted-only assistant message (reachable from foreign or
        // imported sessions; the live engine never persists a reasoning-only
        // turn) must not go out as `content: []` after the withhold — that
        // is exactly the every-retry 400 this withhold exists to prevent.
        // Dropping the message is safe: no `tool_use` means no dangling
        // `tool_result`.
        let client = anthropic_test_client(Some("https://gateway.example.com/anthropic"));
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "do the thing".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                    state: None,
                    redacted_data: Some("ENC_REDACTED_ONLY".to_string()),
                    reasoning_details: None,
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

        let body = client.build_anthropic_body(&request, true);
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(
            messages.len(),
            2,
            "the redacted-only assistant message must be dropped, not emptied: {body}"
        );
        assert_eq!(messages[0]["role"].as_str(), Some("user"));
        assert_eq!(messages[1]["role"].as_str(), Some("user"));
        assert!(
            !body.to_string().contains("ENC_REDACTED_ONLY"),
            "the payload must stay withheld: {body}"
        );

        // First-party Anthropic keeps the message and its block.
        let native = test_client().build_anthropic_body(&request, true);
        assert_eq!(
            native["messages"].as_array().map(Vec::len),
            Some(3),
            "native routes keep the redacted-only turn: {native}"
        );
    }

    #[test]
    fn non_stream_redacted_thinking_blocks_decode_into_redacted_data() {
        let payload = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [
                { "type": "redacted_thinking", "data": "ENC_FROM_API" },
                { "type": "text", "text": "answer" }
            ],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1
            }
        });

        // An unknown block tag used to fail the whole response decode; the
        // shim must rewrite it into the provider-neutral shape instead.
        let mut value = payload;
        if let Some(usage) = value.get_mut("usage") {
            *usage = json!(parse_anthropic_usage(usage));
        }
        normalize_redacted_thinking_blocks(&mut value);
        let response: MessageResponse = serde_json::from_value(value)
            .expect("redacted_thinking must not fail the response decode");
        assert_eq!(response.content.len(), 2);
        match &response.content[0] {
            ContentBlock::Thinking {
                thinking,
                redacted_data,
                ..
            } => {
                assert_eq!(redacted_data.as_deref(), Some("ENC_FROM_API"));
                assert!(thinking.is_empty());
            }
            other => panic!("expected thinking block, got {other:?}"),
        }
    }

    #[test]
    fn breakpoints_are_capped_at_four_dropping_earliest() {
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        // Five caller-marked user turns + the two placed breakpoints.
        request.messages = (0..5)
            .map(|i| Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: format!("turn {i}"),
                    cache_control: Some(CacheControl {
                        cache_type: "ephemeral".to_string(),
                    }),
                }],
            })
            .collect();

        let body = client.build_anthropic_body(&request, true);
        let mut count = 0;
        if body.pointer("/system/0/cache_control").is_some() {
            count += 1;
        }
        for message in body["messages"].as_array().unwrap() {
            for block in message["content"].as_array().unwrap() {
                if block.get("cache_control").is_some() {
                    count += 1;
                }
            }
        }
        assert!(
            count <= MAX_CACHE_BREAKPOINTS,
            "breakpoints must be capped at {MAX_CACHE_BREAKPOINTS}, got {count}: {body}"
        );
        // The latest user turn keeps its marker (longest prefix coverage).
        assert!(
            body.pointer("/messages/4/content/0/cache_control")
                .is_some(),
            "{body}"
        );
    }

    #[test]
    fn sse_fixture_decodes_text_thinking_signature_and_tool_use() {
        use crate::models::{ContentBlockStart, Delta};

        let events = [
            r#"{"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-6","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"cache_creation_input_tokens":2045,"cache_read_input_tokens":18000,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me check"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-xyz"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading the file."}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_9","name":"read_file","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"ping"}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}"#,
            r#"{"type":"message_stop"}"#,
        ];

        let decoded: Vec<StreamEvent> = events
            .iter()
            .map(|data| {
                convert_anthropic_sse_data(data)
                    .expect("known event")
                    .expect("decodes")
            })
            .collect();

        // message_start usage normalized to the #2961 convention.
        let StreamEvent::MessageStart { message } = &decoded[0] else {
            panic!("expected MessageStart, got {:?}", decoded[0]);
        };
        assert_eq!(message.usage.input_tokens, 3 + 2045 + 18000);
        assert_eq!(message.usage.prompt_cache_hit_tokens, Some(18000));
        assert_eq!(message.usage.prompt_cache_miss_tokens, Some(3));
        assert_eq!(message.usage.prompt_cache_write_tokens, Some(2045));

        assert!(matches!(
            &decoded[1],
            StreamEvent::ContentBlockStart {
                content_block: ContentBlockStart::Thinking { .. },
                ..
            }
        ));
        assert!(matches!(
            &decoded[3],
            StreamEvent::ContentBlockDelta {
                delta: Delta::SignatureDelta { signature },
                ..
            } if signature == "sig-xyz"
        ));
        assert!(matches!(
            &decoded[6],
            StreamEvent::ContentBlockDelta {
                delta: Delta::TextDelta { text },
                ..
            } if text == "Reading the file."
        ));
        let mut tool_json = String::new();
        for event in &decoded {
            if let StreamEvent::ContentBlockDelta {
                delta: Delta::InputJsonDelta { partial_json },
                ..
            } = event
            {
                tool_json.push_str(partial_json);
            }
        }
        assert_eq!(
            serde_json::from_str::<Value>(&tool_json).expect("accumulated tool args parse"),
            json!({"path": "a.txt"})
        );
        assert!(matches!(&decoded[12], StreamEvent::Ping));
        let StreamEvent::MessageDelta { delta, usage } = &decoded[13] else {
            panic!("expected MessageDelta");
        };
        assert_eq!(delta.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(usage.as_ref().map(|u| u.output_tokens), Some(42));
        assert!(matches!(&decoded[14], StreamEvent::MessageStop));
    }

    #[test]
    fn sse_error_event_and_unknown_events_are_handled() {
        let error = convert_anthropic_sse_data(
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        )
        .expect("error event decodes")
        .expect("error event is a StreamEvent");
        let StreamEvent::Error { error } = error else {
            panic!("expected StreamEvent::Error");
        };
        let (error_type, message) = anthropic_error_fields(&error);
        assert_eq!(error_type, "overloaded_error");
        assert_eq!(message, "Overloaded");

        assert!(
            convert_anthropic_sse_data(r#"{"type":"content_block_started_v2","index":0}"#)
                .is_none(),
            "unknown event types are tolerated"
        );
        assert!(convert_anthropic_sse_data("   ").is_none());
    }

    #[test]
    fn usage_mapping_handles_missing_cache_fields() {
        let usage = parse_anthropic_usage(&json!({"input_tokens": 10, "output_tokens": 5}));
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.prompt_cache_hit_tokens, Some(0));
        assert_eq!(usage.prompt_cache_miss_tokens, Some(10));
        assert_eq!(usage.prompt_cache_write_tokens, Some(0));
    }

    #[test]
    fn error_envelope_parses_type_and_message() {
        let (error_type, message) = parse_anthropic_error_envelope(
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Too many requests"},"request_id":"req_1"}"#,
        );
        assert_eq!(error_type, "rate_limit_error");
        assert_eq!(message, "Too many requests");

        let (error_type, message) = parse_anthropic_error_envelope("upstream blew up");
        assert_eq!(error_type, "unknown");
        assert_eq!(message, "upstream blew up");
    }

    #[test]
    fn data_url_image_becomes_a_base64_source_not_a_url_source() {
        // Anthropic rejects a `data:` URL under `{"type":"url"}`. This is the
        // whole reason the projection exists; if it regresses, every locally
        // attached screenshot 400s on the native route.
        let block = content_block_to_anthropic(&ContentBlock::ImageUrl {
            image_url: crate::models::ImageUrlContent {
                url: "data:image/png;base64,QUJD".to_string(),
            },
        })
        .expect("image block");

        assert_eq!(block["type"], "image");
        assert_eq!(block["source"]["type"], "base64");
        assert_eq!(block["source"]["media_type"], "image/png");
        assert_eq!(block["source"]["data"], "QUJD");
        assert!(
            block["source"].get("url").is_none(),
            "base64 sources must not carry a url field: {block}"
        );
    }

    #[test]
    fn tool_result_image_stays_inside_the_native_tool_result_block() {
        let content = anthropic_tool_result_content(
            "screenshot captured",
            Some(&[json!({
                "type": "image",
                "mime_type": "image/png",
                "data": "QUJD",
            })]),
        );
        let blocks = content.as_array().expect("rich tool_result content");

        assert_eq!(
            blocks[0],
            json!({"type": "text", "text": "screenshot captured"})
        );
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["type"], "base64");
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(blocks[1]["source"]["data"], "QUJD");
    }

    #[test]
    fn remote_image_url_stays_a_url_source() {
        let block = content_block_to_anthropic(&ContentBlock::ImageUrl {
            image_url: crate::models::ImageUrlContent {
                url: "https://example.com/shot.png".to_string(),
            },
        })
        .expect("image block");

        assert_eq!(block["type"], "image");
        assert_eq!(block["source"]["type"], "url");
        assert_eq!(block["source"]["url"], "https://example.com/shot.png");
    }

    #[test]
    fn unrepresentable_image_reference_degrades_to_visible_text() {
        for url in [
            "file:///tmp/shot.png",
            "/tmp/shot.png",
            "data:image/png,QUJD",
        ] {
            let block = content_block_to_anthropic(&ContentBlock::ImageUrl {
                image_url: crate::models::ImageUrlContent {
                    url: url.to_string(),
                },
            })
            .expect("block");

            assert_eq!(block["type"], "text", "{url} should degrade: {block}");
            assert!(
                block["text"].as_str().expect("text").contains(url),
                "the degraded text should name the reference: {block}"
            );
        }
    }

    #[test]
    fn messages_url_tolerates_v1_suffix() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://gateway.example/v1"),
            "https://gateway.example/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.deepseek.com/anthropic"),
            "https://api.deepseek.com/anthropic/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.minimax.io/anthropic"),
            "https://api.minimax.io/anthropic/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.minimaxi.com/anthropic"),
            "https://api.minimaxi.com/anthropic/v1/messages"
        );
    }

    #[test]
    fn anthropic_body_serializes_the_child_catalog_without_duplication() {
        // The real child catalog fixture (not a hand-built tool list) must
        // survive Messages serialization with exactly one canonical `read`
        // entry — no dedup, filter, or sanitizer may drop or duplicate it.
        // Skills are discoverable through tool_search, so the child wire
        // catalog carries no load_skill at all.
        let tools = crate::tools::subagent::kimi_general_child_request_tools_fixture();
        assert_eq!(
            tools.iter().filter(|tool| tool.name == "read").count(),
            1,
            "catalog fixture carries one canonical read"
        );
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool.name == "load_skill")
                .count(),
            0,
            "load_skill is not part of the child wire catalog"
        );
        let client = test_client();
        let mut request = request_with("claude-sonnet-4-6", None, None, None);
        request.tools = Some(tools);
        let body = client.build_anthropic_body(&request, true);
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
            "exactly one canonical read definition reaches the Messages wire"
        );
        assert!(
            reads[0]["input_schema"]["properties"].is_object(),
            "read keeps a valid object schema: {}",
            reads[0]
        );
        assert!(
            serialized.iter().all(|tool| tool["name"] != "load_skill"),
            "load_skill must not appear on the child Messages wire"
        );
    }

    #[tokio::test]
    async fn anthropic_stream_opens_through_shared_seam_preserving_headers() {
        use futures_util::StreamExt;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // The wire-specific Accept header must survive the shared stream-entry
        // open path; the mock only answers when it is present.
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("Accept", "text/event-stream"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string("data: {\"type\":\"message_stop\"}\n\n"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = deepseek_test_client(&server.uri());
        let mut stream = client
            .handle_anthropic_stream(
                &client
                    .prepare_outbound_request(request_with("deepseek-v4", None, None, None), true)
                    .expect("anthropic request prepares"),
            )
            .await
            .expect("stream opens through the shared seam");

        let mut saw_stop = false;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                if matches!(event.expect("stream event"), StreamEvent::MessageStop) {
                    saw_stop = true;
                }
            }
        })
        .await
        .expect("stream finishes after message_stop");
        assert!(saw_stop, "message_stop should arrive through the seam");
    }

    #[tokio::test]
    async fn anthropic_stream_open_error_is_not_retried() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // A definitive provider error before any stream body must fail fast:
        // one request per call, no H1 fallback or probe, envelope preserved.
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(401).set_body_string(
                "{\"error\":{\"type\":\"authentication_error\",\"message\":\"bad key\"}}",
            ))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let client = anthropic_test_client(Some(&server.uri()));
        for _ in 0..2 {
            let prepared = client
                .prepare_outbound_request(request_with("claude-opus-4-6", None, None, None), true)
                .expect("anthropic request prepares");
            let err = match client.handle_anthropic_stream(&prepared).await {
                Ok(_) => panic!("auth errors must fail fast"),
                Err(err) => err,
            };
            let text = err.to_string();
            assert!(
                text.contains("HTTP 401") && text.contains("authentication_error"),
                "error envelope should be preserved: {text}"
            );
        }
        server.verify().await;
    }

    /// A `system`-role history message — what a compaction summary, a branch
    /// summary, or an imported journal `system` entry becomes once it reaches
    /// `MessageRequest::messages` — must not be emitted verbatim: the Messages
    /// API accepts only `user` and `assistant` in `messages[].role` and 400s
    /// the whole conversation otherwise, on every retry.
    #[test]
    fn system_role_history_message_is_not_emitted_verbatim_on_the_messages_wire() {
        let mut request = request_with("claude-opus-4-6", None, None, None);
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

        let body = test_client().build_anthropic_body(&request, false);
        let messages = body["messages"].as_array().expect("messages array");

        for message in messages {
            let role = message["role"].as_str().expect("role is a string");
            assert!(
                role == "user" || role == "assistant",
                "Messages API rejects role {role:?}"
            );
        }
        let carried = messages.iter().any(|message| {
            message["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block["text"].as_str()
                        == Some("[compaction summary] the user is porting the parser")
                })
            })
        });
        assert!(carried, "the summary text must survive: {messages:?}");
    }
}
