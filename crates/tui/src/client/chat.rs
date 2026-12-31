//! Chat Completions API helpers for DeepSeek's OpenAI-compatible endpoint.
//!
//! This is the production code path. Streaming (`create_message_stream`),
//! request building (`build_chat_messages*`), and SSE parsing
//! (`parse_sse_data_frame_counted`) all live here.

use std::collections::HashMap;
use std::io::Write;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout as tokio_timeout;

use crate::config::{
    TOGETHER_INKLING_MODEL, is_exact_direct_moonshot_k3_route,
    is_exact_direct_moonshot_supported_route, is_exact_kimi_code_k3_route,
    is_exact_kimi_code_supported_route, is_exact_xai_grok_4_6_route, is_exact_zai_chat_route,
    is_exact_zai_forced_thinking_route, is_exact_zai_tiered_effort_route, is_kimi_code_k31_route,
    is_kimi_code_membership_model, is_kimi_k31_on_direct_platform_route,
    minimax_m3_route_uses_max_completion_tokens, moonshot_base_url_is_exact_direct_platform,
    moonshot_base_url_is_exact_kimi_code, wire_model_for_provider_route,
};

// The bounded response-header wait (`stream_open_timeout`) and its env
// override live in the shared stream-entry seam; every streaming adapter
// (Chat Completions / Anthropic Messages / Responses) uses the same policy.
use super::stream_entry::stream_open_timeout;

fn stream_idle_timeout_message(
    idle: Duration,
    bytes_received: usize,
    stream_age: Duration,
    since_last_chunk: Duration,
) -> String {
    // Shared seam: Chat Completions / Anthropic / Responses keep one message shape.
    super::stream_entry::idle_timeout_message(idle, bytes_received, stream_age, since_last_chunk)
}

use crate::config::ApiProvider;
use crate::llm_client::StreamEventBox;
use crate::llm_client::sanitize_http_error_body;
use crate::logging;
use crate::models::{
    ContentBlock, ContentBlockStart, Delta, Message, MessageDelta, MessageRequest, MessageResponse,
    StreamEvent, SystemPrompt, Tool, ToolCaller, Usage, is_openai_gpt_56_api_model,
    model_is_openai_reasoning_family, model_supports_reasoning,
};

use super::prepared::WireDialect;
use super::role_placement::{RolePlacement, role_placement};
use super::wire::{extract_sse_data_value, flush_sse_line, take_sse_line};
use super::{
    DeepSeekClient, ERROR_BODY_MAX_BYTES, SSE_BACKPRESSURE_HIGH_WATERMARK,
    SSE_BACKPRESSURE_SLEEP_MS, SSE_MAX_LINES_PER_CHUNK, acquire_stream_buffer,
    apply_reasoning_effort, bounded_error_text, from_api_tool_name, parse_usage,
    release_stream_buffer, system_to_instructions, to_api_tool_name, try_from_api_tool_name,
};
use crate::models::Role;

fn apply_provider_token_limit(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    max_tokens: u32,
) {
    let use_max_completion_tokens = provider == ApiProvider::XiaomiMimo
        || (provider == ApiProvider::Openai && model_is_openai_reasoning_family(model))
        || minimax_m3_route_uses_max_completion_tokens(provider, base_url, model)
        // Every currently supported direct Kimi model accepts the modern
        // field. Membership keeps its separately documented legacy contract.
        || is_exact_direct_moonshot_supported_route(provider, base_url, model);
    if !use_max_completion_tokens {
        return;
    }

    if let Some(object) = body.as_object_mut() {
        object.remove("max_tokens");
    }
    body["max_completion_tokens"] = json!(max_tokens);
}

fn apply_openai_reasoning_effort(
    body: &mut Value,
    provider: ApiProvider,
    model: &str,
    effort: Option<&str>,
) {
    let model_lower = model.trim().to_ascii_lowercase();
    let is_gpt_56 =
        provider == ApiProvider::Openai && is_openai_gpt_56_api_model(model_lower.as_str());
    let is_openai_reasoning =
        provider == ApiProvider::Openai && model_is_openai_reasoning_family(model);
    let is_muse_spark = provider == ApiProvider::Meta
        && (model_lower == "muse-spark" || model_lower.starts_with("muse-spark-"));
    if !is_openai_reasoning && !is_muse_spark {
        return;
    }
    let Some(effort) =
        effort.and_then(|value| openai_compatible_reasoning_effort(value, is_gpt_56, !is_gpt_56))
    else {
        return;
    };
    body["reasoning_effort"] = json!(effort);
}

fn apply_xai_grok_4_6_reasoning_effort(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if !(is_exact_xai_grok_4_6_route(provider, base_url, model)
        || (provider == ApiProvider::Xai
            && codewhale_config::provider::is_exact_xai_platform_route(
                codewhale_config::ProviderKind::Xai,
                base_url,
            )
            && model
                .trim()
                .eq_ignore_ascii_case(crate::config::XAI_GROK_4_5_MODEL)))
    {
        return;
    }
    let Some(effort) = effort else {
        return;
    };
    let model = model.trim().to_ascii_lowercase();
    let supports_xhigh = model == crate::config::XAI_GROK_4_6_MODEL;
    let supports_effort = supports_xhigh || model == crate::config::XAI_GROK_4_5_MODEL;
    if !supports_effort {
        return;
    }
    let wire_effort = match effort.trim().to_ascii_lowercase().as_str() {
        "auto" | "automatic" | "" => return,
        "off" | "disabled" | "none" | "false" | "high" => "high",
        "minimal" | "minimum" | "low" | "light" => "low",
        "medium" | "mid" => "medium",
        "xhigh" | "max" | "maximum" | "highest" | "ultra" | "ultracode" => {
            if supports_xhigh {
                "xhigh"
            } else {
                "high"
            }
        }
        _ => return,
    };
    body["reasoning_effort"] = json!(wire_effort);
}

fn apply_inkling_reasoning_effort(
    body: &mut Value,
    provider: ApiProvider,
    model: &str,
    effort: Option<&str>,
) {
    if provider != ApiProvider::Together
        || !model.trim().eq_ignore_ascii_case(TOGETHER_INKLING_MODEL)
    {
        return;
    }

    // Inkling's official chat template accepts OpenAI's top-level
    // `reasoning_effort` field with this exact vocabulary. It does not use
    // Together's generic `thinking` extension or the `xhigh` wire value.
    if let Some(object) = body.as_object_mut() {
        object.remove("thinking");
    }
    let Some(effort) = effort else {
        return;
    };
    let wire_effort = match effort.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" | "false" => "none",
        "minimal" => "minimal",
        "low" => "low",
        "medium" | "mid" | "" => "medium",
        "high" => "high",
        "max" | "xhigh" | "highest" | "ultra" | "ultracode" => "max",
        _ => return,
    };
    body["reasoning_effort"] = json!(wire_effort);
}

/// Apply Kimi Code K3's route-specific nested thinking effort after the
/// generic Moonshot shaping. Other Moonshot and Kimi-compatible routes accept
/// only the generic enabled/disabled form, so the exact endpoint and bare
/// model identifier are both part of this guard.
///
/// The nested `thinking.effort` dialect predates the current Kimi Code docs,
/// which now document top-level `reasoning_effort` for the coding endpoint;
/// the nested form is what the shipped membership models demonstrably accept
/// in production, so do not switch shapes without a live round-trip.
///
/// The K3.1 membership spellings share this dialect: the family is
/// always-reasoning like K3, so a stale raw `off` maps to the lowest tier
/// instead of the generic disabled payload the API rejects (the K3.1 docs
/// confirm `off`/`none`/`disabled` are refused with HTTP 400 for this
/// family, making the defensive mapping load-bearing rather than cosmetic).
///
/// The membership K3 series (`k3`, `k3-256k`) does NOT share that
/// restriction: the Kimi Code model table states that the K3 series is
/// "routed to K2.8 Preview without thinking when thinking is disabled"
/// (kimi.com/code/docs/en/kimi-code/models.html, "Before you switch -> Check
/// thinking behavior", fetched 2026-12-07). An explicit `off` there must
/// therefore reach the wire as the generic disabled payload this endpoint
/// already uses for the disableable membership ids (see
/// [`apply_moonshot_legacy_reasoning_controls`]), not be silently upgraded
/// to `enabled`/`low`.
fn apply_kimi_code_k3_reasoning_effort(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    let membership_k3 = is_exact_kimi_code_k3_route(provider, base_url, model);
    let membership_k31 = is_kimi_code_k31_route(provider, base_url, model);
    if !membership_k3 && !membership_k31 {
        return;
    }
    let Some(effort) = effort else {
        return;
    };

    let thinking = match effort.trim().to_ascii_lowercase().as_str() {
        // Membership K3 honours an explicit off: the vendor routes the
        // request to K2.8 Preview without thinking. Only the K3.1 family
        // refuses a disabled payload, so the defensive mapping below stays
        // scoped to it.
        "off" | "none" | "disabled" | "false" if membership_k3 => {
            json!({ "type": "disabled" })
        }
        "off" | "none" | "disabled" | "false" | "low" | "minimum" | "minimal" | "light" => {
            json!({ "type": "enabled", "effort": "low" })
        }
        "medium" | "high" => json!({ "type": "enabled", "effort": "high" }),
        "xhigh" | "ultra" | "max" => json!({ "type": "enabled", "effort": "max" }),
        _ => return,
    };

    // K3 uses the nested `thinking.effort` dialect. Do not leave an
    // OpenAI-style effort value behind if another shaping layer was added
    // before this route-specific override.
    if let Some(object) = body.as_object_mut() {
        object.remove("reasoning_effort");
    }
    body["thinking"] = thinking;
}

/// Apply Moonshot's direct K3 reasoning dialect.
///
/// The pay-as-you-go K3 endpoint is always-thinking and accepts only the
/// top-level `reasoning_effort` values low/high/max. In particular, a generic
/// Moonshot `thinking: {type: disabled}` payload is not truthful for this
/// route. Treat a legacy raw `off` as the lowest supported tier defensively;
/// route-aware callers normalize it before it reaches this layer.
///
/// The K3.1 direct-platform spellings (`kimi-k3.1-pro[-highspeed]`) inherit
/// the K3 parameter constraints verbatim and share this dialect.
fn apply_direct_moonshot_k3_reasoning_effort(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if !is_exact_direct_moonshot_k3_route(provider, base_url, model)
        && !is_kimi_k31_on_direct_platform_route(provider, base_url, model)
    {
        return;
    }

    if let Some(object) = body.as_object_mut() {
        object.remove("thinking");
        object.remove("reasoning_effort");
    }
    let Some(effort) = effort else {
        return;
    };
    let wire_effort = match effort.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" | "false" | "low" | "minimum" | "minimal" | "light" => "low",
        "medium" | "mid" | "high" | "" => "high",
        "xhigh" | "ultra" | "max" | "highest" | "ultracode" => "max",
        // `auto` and unknown legacy values leave the field omitted so the
        // direct API owns its documented default (`max`).
        _ => return,
    };
    body["reasoning_effort"] = json!(wire_effort);
}

/// Keep Z.ai controls on exact first-party routes only. The tiered-effort GLM
/// models (5.2, and the forced-thinking 5.3 family) receive the documented
/// top-level effort, GLM-5.1 and GLM-5-Turbo keep only the generic thinking
/// toggle, and compatible gateways receive neither field because their
/// request dialect is not known from provider/model selection alone.
fn apply_zai_route_reasoning_controls(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if provider != ApiProvider::Zai {
        return;
    }

    if let Some(object) = body.as_object_mut() {
        object.remove("reasoning_effort");
        if !is_exact_zai_chat_route(provider, base_url) {
            // A compatible gateway owns its own request dialect. Provider/model
            // selection alone is not evidence that Z.ai's `thinking` object is
            // supported there, so fail closed instead of leaking it.
            object.remove("thinking");
            return;
        }
    }
    if !crate::config::is_exact_known_zai_reasoning_route(provider, base_url, model) {
        if let Some(object) = body.as_object_mut() {
            object.remove("thinking");
        }
        return;
    }
    if !is_exact_zai_tiered_effort_route(provider, base_url, model) {
        // Exact first-party GLM-5-Turbo and GLM-5.1 keep only the generic
        // enabled/disabled thinking control.
        return;
    }
    if is_exact_zai_forced_thinking_route(provider, base_url, model) {
        apply_zai_forced_thinking_effort(body, effort);
        return;
    }
    match effort
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("high") => body["reasoning_effort"] = json!("high"),
        Some("xhigh") | Some("max") | Some("highest") | Some("ultra") | Some("ultracode") => {
            body["reasoning_effort"] = json!("max");
        }
        // Off, lower tiers, omitted effort, and unknown legacy values retain
        // only the generic Z.ai thinking control.
        _ => {}
    }
}

/// GLM-5.3 and GLM-5.3-Flash are forced-thinking on the exact first-party
/// Z.ai route: `thinking.type: "disabled"` is rejected with an error and
/// `reasoning_effort` accepts only low/high/max. The generic Z.ai layer emits
/// `disabled` for `off`, so a request that was valid for GLM-5.2 fails on
/// 5.3. Rewrite that payload the way the vendor migration note prescribes —
/// keep thinking enabled and send the lowest tier — and map the remaining
/// aliases onto the three documented values, leaving unknown legacy values
/// omitted so the API owns its documented default (`max`).
fn apply_zai_forced_thinking_effort(body: &mut Value, effort: Option<&str>) {
    let thinking_disabled = body
        .get("thinking")
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        == Some("disabled");
    if thinking_disabled {
        body["thinking"] = json!({
            "type": "enabled",
            "clear_thinking": false,
        });
    }
    let Some(effort) = effort else {
        return;
    };
    let wire_effort = match effort.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" | "false" | "low" | "minimum" | "minimal" | "light" => "low",
        "medium" | "mid" | "high" => "high",
        "xhigh" | "max" | "highest" | "ultra" | "ultracode" => "max",
        _ => return,
    };
    body["reasoning_effort"] = json!(wire_effort);
}

/// Add MiniMax's Chat-only reasoning controls only when endpoint and model
/// prove the exact first-party M3 route. A provider label alone is not enough
/// to send MiniMax-specific fields to a compatible gateway or unknown model.
fn apply_minimax_route_reasoning_controls(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if provider != ApiProvider::Minimax {
        return;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("reasoning_split");
        object.remove("thinking");
    }
    if !crate::config::is_exact_minimax_m3_route(provider, base_url, model) {
        return;
    }

    body["reasoning_split"] = json!(true);
    match effort
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("off" | "disabled" | "none" | "false") => {
            body["thinking"] = json!({ "type": "disabled" });
        }
        Some(
            "low" | "minimal" | "medium" | "mid" | "high" | "xhigh" | "max" | "highest" | "ultra"
            | "ultracode" | "",
        ) => {
            body["thinking"] = json!({ "type": "adaptive" });
        }
        _ => {}
    }
}

/// Model Studio's OpenAI-compatible API uses its own top-level reasoning
/// controls. Keep them on verified Alibaba Chat Completions routes: a custom
/// `base_url` points the same provider identity at an arbitrary gateway, and
/// that gateway must not be handed Alibaba's dialect.
///
/// This is the *sole* writer of Model Studio reasoning fields —
/// `apply_reasoning_effort` deliberately writes nothing for the `Modelstudio*`
/// identities — so the strip below runs for all four variants, including the
/// two Anthropic-dialect ones. Those normally reach the Messages adapter
/// instead, but `wire = "openai"` can route them here, and an unmatched
/// `enable_thinking` left in the body would then go out unguarded.
fn apply_modelstudio_route_reasoning_controls(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if !matches!(
        provider,
        ApiProvider::ModelstudioTokenPlan
            | ApiProvider::ModelstudioTokenPlanAnthropic
            | ApiProvider::ModelstudioCodingPlan
            | ApiProvider::ModelstudioCodingPlanAnthropic
    ) {
        return;
    }

    if let Some(object) = body.as_object_mut() {
        object.remove("thinking");
        object.remove("enable_thinking");
        object.remove("preserve_thinking");
        object.remove("reasoning_effort");
    }
    if !is_exact_modelstudio_chat_route(provider, base_url) {
        return;
    }

    let thinking_only = modelstudio_model_is_thinking_only(model);
    if !thinking_only && !modelstudio_model_is_hybrid(model) {
        return;
    }

    let thinking_enabled = !modelstudio_effort_disables_thinking(effort);
    // Thinking-only models emit `reasoning_content` but reject an
    // enable/disable control. Hybrid models use `enable_thinking`.
    if !thinking_only {
        body["enable_thinking"] = json!(thinking_enabled);
    }
    if modelstudio_model_supports_preserve_thinking(model) {
        // Model Studio otherwise drops assistant `reasoning_content` from the
        // next turn's context. This applies even when the provider default
        // leaves thinking enabled and no explicit UI effort was selected.
        body["preserve_thinking"] = json!(thinking_only || thinking_enabled);
    }
    if !thinking_only
        && thinking_enabled
        && let Some(effort) = effort.and_then(modelstudio_reasoning_effort_for_model)
        && modelstudio_model_supports_reasoning_effort(model)
    {
        body["reasoning_effort"] = json!(effort);
    }
}

/// Fail-closed host guard: only Alibaba's own OpenAI-compatible Chat
/// Completions URL shapes count. Anything else (a proxy, a self-hosted
/// gateway, a typo) gets the Model Studio fields stripped and nothing added.
fn is_exact_modelstudio_chat_route(provider: ApiProvider, base_url: &str) -> bool {
    let trimmed = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    let Some((host, path)) = trimmed
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };

    // Includes Token Plan's default and workspace-scoped
    // `{workspace}.<region>.maas.aliyuncs.com/compatible-mode/v1` hosts.
    let token_plan_chat = host.ends_with(".maas.aliyuncs.com") && path == "compatible-mode/v1";
    let coding_plan_chat = host == "coding-intl.dashscope.aliyuncs.com" && path == "v1";
    // Alibaba's classic pay-as-you-go DashScope endpoints serve the same
    // models and the same dialect; leaving them off the allowlist silently
    // stripped every reasoning control on a genuine Alibaba host
    // (2026-08-04 review). The intl spelling matches the repo's own
    // provider defaults.
    let classic_dashscope_chat = matches!(
        host,
        "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com"
    ) && path == "compatible-mode/v1";

    match provider {
        // The primary Model Studio provider selects Coding Plan through
        // `mode = "coding-plan"`, which resolves this base URL without
        // changing the provider enum. Legacy Coding Plan identities remain
        // supported as well, so recognize either official Chat route for the
        // complete Model Studio OpenAI family. The `*Anthropic` identities
        // speak the Messages dialect and are never verified here.
        ApiProvider::ModelstudioTokenPlan | ApiProvider::ModelstudioCodingPlan => {
            token_plan_chat || coding_plan_chat || classic_dashscope_chat
        }
        _ => false,
    }
}

fn is_exact_modelstudio_thinking_only_route(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
) -> bool {
    is_exact_modelstudio_chat_route(provider, base_url) && modelstudio_model_is_thinking_only(model)
}

fn modelstudio_effort_disables_thinking(effort: Option<&str>) -> bool {
    effort.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "disabled" | "none" | "false"
        )
    })
}

/// Models with no enable/disable control at all. `models_dev.bundled.json`
/// lists `qwen3.8-max` as `thinking: always_on` and gives `qwen3.8-max-preview`
/// effort/budget options with no `toggle`, so sending `enable_thinking` to
/// either is at best ignored and at worst a 400.
fn modelstudio_model_is_thinking_only(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    matches!(
        model.as_str(),
        "qwen3.8-max"
            | "qwen3.8-max-preview"
            // Kimi K2.7 Code is always-thinking. Keep both Alibaba-hosted and
            // Moonshot-supplied exact IDs separate from hybrid Kimi variants
            // so we never send the unsupported enable_thinking switch.
            | "kimi-k2.7-code"
            | "kimi/kimi-k2.7-code"
            | "kimi/kimi-k2.7-code-highspeed"
    )
}

fn modelstudio_model_is_hybrid(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("qwen3.7-")
        || model.starts_with("qwen3.6-")
        || model.starts_with("qwen3.5-")
        || model.starts_with("qwen3-")
        || model.starts_with("deepseek-v4")
        || model.starts_with("deepseek-v3.2")
        || model.starts_with("deepseek-v3.1")
        || model.starts_with("kimi-k2.6")
        || matches!(model.as_str(), "kimi/kimi-k2.6")
        || model.starts_with("kimi-k2.5")
        || model.starts_with("glm-")
}

fn modelstudio_model_supports_preserve_thinking(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    matches!(
        model.as_str(),
        "qwen3.7-max"
            | "qwen3.7-max-us"
            | "qwen3.7-max-2026-05-17"
            | "qwen3.7-max-2026-05-20"
            | "qwen3.7-max-2026-06-08"
            | "qwen3.7-max-preview"
            | "qwen3.7-plus"
            | "qwen3.7-plus-us"
            | "qwen3.7-plus-2026-05-26"
            | "qwen3.6-max-preview"
            | "qwen3.6-plus"
            | "qwen3.6-plus-2026-04-02"
            | "qwen3.6-flash"
            | "qwen3.6-flash-2026-04-16"
            | "kimi-k2.6"
            | "kimi-k2.7-code"
            | "kimi/kimi-k2.6"
            | "kimi/kimi-k2.7-code"
            | "kimi/kimi-k2.7-code-highspeed"
    )
}

fn modelstudio_model_supports_reasoning_effort(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("deepseek-v4") || matches!(model.as_str(), "glm-5.2" | "glm-5.1" | "glm-5")
}

fn modelstudio_reasoning_effort_for_model(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        // Model Studio documents low and medium as aliases for high.
        "minimal" | "low" | "medium" | "mid" | "high" | "" => Some("high"),
        "xhigh" | "max" | "highest" | "ultra" | "ultracode" => Some("max"),
        _ => None,
    }
}

/// The legacy K2 routes: direct `kimi-k2.6` / `kimi-k2.7-code[-highspeed]`
/// and the membership `kimi-for-coding[-highspeed]` ids. `reasoning_effort`
/// is removed on every one of them. An explicit `off` is then spelled per
/// route — see [`is_moonshot_legacy_disableable_thinking_route`] for the
/// routes that can actually turn thinking off.
fn is_moonshot_legacy_reasoning_route(provider: ApiProvider, base_url: &str, model: &str) -> bool {
    let direct_legacy = provider == ApiProvider::Moonshot
        && moonshot_base_url_is_exact_direct_platform(base_url)
        && [
            crate::config::MOONSHOT_KIMI_K2_6_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_HIGHSPEED_MODEL,
        ]
        .iter()
        .any(|id| model.trim().eq_ignore_ascii_case(id));
    let membership_legacy = provider == ApiProvider::Moonshot
        && moonshot_base_url_is_exact_kimi_code(base_url)
        && [
            crate::config::DEFAULT_KIMI_CODE_MODEL,
            crate::config::KIMI_CODE_HIGHSPEED_MODEL,
        ]
        .iter()
        .any(|id| model.trim().eq_ignore_ascii_case(id));
    direct_legacy || membership_legacy
}

fn apply_moonshot_legacy_reasoning_controls(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if !is_moonshot_legacy_reasoning_route(provider, base_url, model) {
        return;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("reasoning_effort");
    }
    if !effort.is_some_and(|effort| !reasoning_effort_enables_thinking(Some(effort))) {
        return;
    }
    if is_moonshot_legacy_disableable_thinking_route(provider, base_url, model) {
        // Direct `kimi-k2.6` documents `thinking.type: "disabled"`. The
        // membership `kimi-for-coding` (K2.8 Preview) and
        // `kimi-for-coding-highspeed` (K2.7 Code Highspeed) ids serve
        // disabled-thinking requests without thinking — the Kimi Code model
        // table routes them to K2.8 Preview: an explicit off must disable
        // thinking, not silently do the opposite (review 4689524097; the
        // highspeed id was wrongly grouped with the direct fixed-thinking
        // ids, round-9 review P2-5).
        body["thinking"] = json!({ "type": "disabled" });
        return;
    }
    // The remaining legacy ids are the DIRECT fixed-thinking K2.7 family:
    // the platform documents `thinking.type: "enabled"` as its only value,
    // so an explicit off keeps the only representable spelling.
    body["thinking"] = json!({ "type": "enabled" });
}

/// Final reasoning-control pass shared by streaming and non-streaming Chat
/// Completions requests. Route-specific shapers run after the generic provider
/// layer so they can remove fields that are invalid for their exact endpoint.
pub(super) fn apply_route_reasoning_controls(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    apply_reasoning_effort(body, effort, provider);
    apply_modelstudio_route_reasoning_controls(body, provider, base_url, model, effort);
    apply_minimax_route_reasoning_controls(body, provider, base_url, model, effort);
    apply_inkling_reasoning_effort(body, provider, model, effort);
    apply_openai_reasoning_effort(body, provider, model, effort);
    apply_xai_grok_4_6_reasoning_effort(body, provider, base_url, model, effort);
    apply_direct_moonshot_k3_reasoning_effort(body, provider, base_url, model, effort);
    apply_kimi_code_k3_reasoning_effort(body, provider, base_url, model, effort);
    apply_moonshot_legacy_reasoning_controls(body, provider, base_url, model, effort);
    apply_zai_route_reasoning_controls(body, provider, base_url, model, effort);
    apply_mistral_route_reasoning_controls(body, provider, base_url, model, effort);
    apply_google_thinking_level(body, provider, base_url, model, effort);
}

/// Mistral's polymorphic reasoning-content contract is only proven on its
/// first-party Chat Completions endpoints. A configured `mistral` provider may
/// point at an arbitrary OpenAI-compatible gateway, so provider identity alone
/// is not enough to opt that route into Mistral's request or response dialect.
fn is_exact_mistral_chat_route(provider: ApiProvider, base_url: &str) -> bool {
    if provider != ApiProvider::Mistral {
        return false;
    }
    let trimmed = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    let Some((host, path)) = trimmed
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    matches!(
        host,
        "api.mistral.ai" | "api.eu.mistral.ai" | "api.us.mistral.ai"
    ) && path == "v1"
}

/// Google's OpenAI-compatibility route. Thought signatures are captured
/// from tool-call `extra_content.google.thought_signature` and replayed on
/// the assistant tool-call messages of later turns; thinking models fail
/// closed when a replayed call has no signature.
fn is_exact_google_chat_route(provider: ApiProvider, base_url: &str) -> bool {
    if provider != ApiProvider::Google {
        return false;
    }
    let trimmed = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    let Some((host, path)) = trimmed
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    host == "generativelanguage.googleapis.com" && path == "v1beta/openai"
}

/// Gemini models whose thinking makes thought signatures load-bearing on
/// the OpenAI-compat route. Gemini 2.5 Flash-Lite ships with thinking off
/// by default, so a missing signature there degrades with a warning
/// instead of failing the turn.
fn google_model_requires_thought_signatures(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    if model.starts_with("gemini-3") {
        // Image-output variants stay gated. Vertex's thought-signatures page
        // relaxes Gemini 3 Pro Image ("doesn't return a 400 error if a
        // thought signature isn't returned"), but Vertex is a different
        // product: this route is the Gemini API, whose Gemini 3 guide keeps
        // image generation/editing under strict validation — "Missing
        // signatures will result in a 400 error", the same tier as function
        // calling. Re-checked 2026-10-12.
        return true;
    }
    if model.starts_with("gemini-2.5-pro") {
        return true;
    }
    model.starts_with("gemini-2.5-flash") && !model.starts_with("gemini-2.5-flash-lite")
}

/// Thinking level for the OpenAI-compat route rides the documented
/// `google.thinking_config.thinking_level` body field (low/high; Gemini 3
/// cannot disable thinking).
fn apply_google_thinking_level(
    body: &mut serde_json::Value,
    provider: ApiProvider,
    base_url: &str,
    _model: &str,
    effort: Option<&str>,
) {
    if !is_exact_google_chat_route(provider, base_url) || effort.is_none() {
        return;
    }
    let level = match effort
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "off" | "disabled" | "none" | "false" | "" | "low" | "minimal" | "medium" | "mid" => "low",
        _ => "high",
    };
    body["google"]["thinking_config"]["thinking_level"] = json!(level);
}

/// Fail closed before transport when the exact Google route would replay
/// tool calls without the thought signatures Google's thinking models
/// require. The error names the model and tells the operator how to
/// recover instead of letting Google reject or corrupt the tool loop.
///
/// Scope mirrors Google's own validation: only the current turn (messages
/// after the last user message) is checked, and within it only the first
/// tool call of each assistant step must carry a signature — Gemini 3 signs
/// only the first function-call part of a step, so demanding signatures on
/// parallel calls 2..n would block valid turns. Older turns are not
/// validated: Google accepts them without signatures, and compaction or
/// pre-capture sessions must not brick new requests.
fn validate_google_thought_signature_replay(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    messages: &[Value],
) -> Result<()> {
    if !is_exact_google_chat_route(provider, base_url)
        || !google_model_requires_thought_signatures(model)
    {
        return Ok(());
    }
    let current_turn_start = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .map_or(0, |index| index + 1);
    for message in &messages[current_turn_start..] {
        let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        let Some(first_call) = tool_calls.first() else {
            continue;
        };
        // An empty string is no signature: capture filters it since this
        // series, but sessions saved by older builds can still carry
        // `Some("")` — treat it as missing so the replay fails here with
        // the diagnostic instead of at Google with a raw 400.
        let missing = first_call
            .pointer("/extra_content/google/thought_signature")
            .and_then(Value::as_str)
            .filter(|signature| !signature.is_empty())
            .is_none();
        if missing {
            let id = first_call.get("id").and_then(Value::as_str).unwrap_or("?");
            anyhow::bail!(
                "Gemini model `{model}` requires a thought signature to replay tool call \
                 `{id}`, but none was captured (the turn predates signature capture, or \
                 the provider omitted it). Start a new session before using tools on \
                 this route."
            );
        }
    }
    Ok(())
}

/// Captured Google signatures ride on tool calls as
/// `extra_content.google.thought_signature`. Only the exact Google route
/// may carry them on the wire; every other provider gets them stripped so
/// a route switch never leaks Google-only fields to a foreign gateway.
fn strip_google_tool_call_extra_content(messages: &mut [Value]) {
    for message in messages {
        let Some(tool_calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for call in tool_calls {
            if let Some(extra) = call.get_mut("extra_content")
                && let Some(obj) = extra.as_object_mut()
            {
                obj.remove("google");
                if obj.is_empty() {
                    call.as_object_mut().map(|c| c.remove("extra_content"));
                }
            }
        }
    }
}

/// Thought signature for one streaming tool-call entry: the per-call
/// `tool_calls[].extra_content.google.thought_signature`, falling back to the
/// chunk-level `delta.extra_content.google.thought_signature` (the official
/// compat route signs the pre-tool text part there).
fn tool_call_thought_signature<'a>(tool_call: &'a Value, delta: &'a Value) -> Option<&'a str> {
    tool_call
        .pointer("/extra_content/google/thought_signature")
        .and_then(Value::as_str)
        .or_else(|| {
            delta
                .pointer("/extra_content/google/thought_signature")
                .and_then(Value::as_str)
        })
}

fn mistral_model_has_adjustable_reasoning(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("mistral-medium") || model.starts_with("mistral-small")
}

fn mistral_model_has_native_reasoning(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("magistral")
}

fn mistral_model_supports_reasoning(model: &str) -> bool {
    mistral_model_has_adjustable_reasoning(model) || mistral_model_has_native_reasoning(model)
}

fn mistral_reasoning_effort_wire_value(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" | "false" => Some("none"),
        "high" | "xhigh" | "max" | "highest" | "ultra" | "ultracode" => Some("high"),
        _ => None,
    }
}

/// Rewrite assistant messages that carry `reasoning_content` back into the
/// polymorphic `content: [{type: thinking, thinking: [{type: text, text: ...}],
/// closed: bool}, {type: text, text: ...}]` shape that Mistral la Plateforme
/// emits and accepts on replay. Mistral tolerates plain-string history in a
/// thinking-capable conversation, but replaying the original thinking trace
/// keeps multi-turn reasoning quality high per the official docs
/// (docs.mistral.ai/capabilities/reasoning). Non-assistant messages and
/// assistant messages without stored thinking are left untouched.
fn reshape_mistral_messages_for_reasoning_replay(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(reasoning) = object.remove("reasoning_content") else {
            continue;
        };
        let reasoning_text = reasoning
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty());
        let Some(reasoning_text) = reasoning_text else {
            continue;
        };
        let text_content = object
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut blocks = vec![json!({
            "type": "thinking",
            "thinking": [{"type": "text", "text": reasoning_text}],
            "closed": true,
        })];
        if let Some(text) = text_content.filter(|s| !s.trim().is_empty()) {
            blocks.push(json!({"type": "text", "text": text}));
        }
        object.insert("content".to_string(), Value::Array(blocks));
    }
}

/// Extract thinking and text content from a Mistral polymorphic `content`
/// value. Mistral la Plateforme returns `content` as either a plain string
/// (default) or an array of typed blocks (`{type: "thinking", thinking:
/// [{type: "text", text: "..."}], closed: bool}` and `{type: "text", text:
/// "..."}`). This helper flattens the thinking sub-array into a single
/// string and returns any inline text separately. It ignores plain-string
/// `content` (returns `(None, None)`) so the shared string fallback still
/// runs for non-reasoning responses.
fn extract_mistral_polymorphic_content(value: &Value) -> (Option<String>, Option<String>) {
    let Some(array) = value.get("content").and_then(Value::as_array) else {
        return (None, None);
    };
    let mut thinking = String::new();
    let mut text = String::new();
    for block in array {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "thinking" => {
                if let Some(inner) = block.get("thinking").and_then(Value::as_array) {
                    for sub in inner {
                        if let Some(sub_text) = sub
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            thinking.push_str(sub_text);
                        }
                    }
                } else if let Some(inline) = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    thinking.push_str(inline);
                }
            }
            "text" => {
                if let Some(sub_text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    text.push_str(sub_text);
                }
            }
            _ => {}
        }
    }
    let thinking = (!thinking.is_empty()).then_some(thinking);
    let text = (!text.is_empty()).then_some(text);
    (thinking, text)
}

fn apply_mistral_route_reasoning_controls(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) {
    if provider != ApiProvider::Mistral {
        return;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("thinking");
        object.remove("reasoning_effort");
    }
    if !is_exact_mistral_chat_route(provider, base_url)
        || !mistral_model_has_adjustable_reasoning(model)
    {
        return;
    }
    let Some(effort) = effort else {
        return;
    };
    if let Some(wire) = mistral_reasoning_effort_wire_value(effort) {
        body["reasoning_effort"] = json!(wire);
    }
}

/// Every currently supported direct Kimi model owns its sampling behavior.
/// The strict intersection therefore omits `temperature` and `top_p` for
/// K3/K3.1, legacy K2.6, and K2.7-code[-highspeed] alike. Exact route gating
/// keeps compatible gateways and retired model ids on their own contract.
fn apply_direct_moonshot_fixed_sampling(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
) {
    if !is_exact_direct_moonshot_supported_route(provider, base_url, model) {
        return;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("temperature");
        object.remove("top_p");
    }
}

/// Kimi Code's documented membership models own their sampling behavior.
/// Strip generic controls only on the exact first-party membership route;
/// custom gateways and unknown model ids retain their own wire contract.
/// Source: <https://www.kimi.com/code/docs/en/third-party-tools/codex.html>
/// (verified 2026-08-26; re-checked 2026-11-15 — that page no longer
/// documents the sampling restriction, so the standing evidence is the
/// models-overview K3-series parameter column
/// <https://platform.kimi.com/docs/api/models-overview> plus the route's
/// observed behavior).
///
/// The K3.1 membership spellings (`k3.1-pro[-highspeed]`) inherit the K3
/// parameter constraints verbatim (models-overview K3-series column), and
/// the route demonstrably rejects sampling parameters for its membership
/// models — so the family strip rides the same guard as the effort shaper
/// rather than waiting on the rosters, which stay picker/label-scoped.
fn apply_kimi_code_fixed_sampling(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
    model: &str,
) {
    if provider != ApiProvider::Moonshot
        || !moonshot_base_url_is_exact_kimi_code(base_url)
        || !(is_kimi_code_membership_model(model)
            || crate::config::is_kimi_k31_model_spelling(model))
    {
        return;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("temperature");
        object.remove("top_p");
    }
}

fn openai_compatible_reasoning_effort(
    effort: &str,
    supports_max: bool,
    supports_minimal: bool,
) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" | "false" => Some("none"),
        "minimal" if supports_minimal => Some("minimal"),
        "minimal" => Some("low"),
        "low" => Some("low"),
        "medium" | "mid" | "" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" | "highest" | "ultra" | "ultracode" if supports_max => Some("max"),
        "max" | "highest" | "ultra" | "ultracode" => Some("xhigh"),
        _ => None,
    }
}

/// OpenRouter round-trip: when an assistant message carries structured
/// `reasoning_details`, drop the parallel `reasoning_content` text field so
/// the provider receives the reasoning sequence once, verbatim.
fn suppress_reasoning_content_where_details_replay(messages: &mut [Value]) {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if message.get("reasoning_details").is_none() {
            continue;
        }
        if let Some(object) = message.as_object_mut() {
            object.remove("reasoning_content");
        }
    }
}

/// Captured `reasoning_details` are OpenRouter-owned continuity; strip the
/// field from every message before it can reach any other dialect.
fn strip_openrouter_reasoning_details(messages: &mut [Value]) {
    for message in messages {
        if let Some(object) = message.as_object_mut() {
            object.remove("reasoning_details");
        }
    }
}

fn mirror_minimax_reasoning_details_for_messages(messages: &mut [Value]) {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if message.get("reasoning_details").is_some() {
            continue;
        }
        let Some(reasoning) = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|reasoning| !reasoning.trim().is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        message["reasoning_details"] = json!([
            {
                "type": "text",
                "text": reasoning,
            }
        ]);
    }
}

/// Whether this MiniMax route still speaks the `reasoning_details`
/// continuity dialect.
///
/// MiniMax's own API reference (checked 2026-11-04) carries no
/// `reasoning_details` in the Chat Completions request schema — the
/// documented multi-turn contract is echoing `reasoning_content` (or
/// preserving `<think>` content) alongside role:tool pairing — so mirroring
/// on a first-party endpoint would only add an undocumented field.
/// The route stays user-configurable through the `[providers.minimax]`
/// `base_url` table override (or the global `CODEWHALE_BASE_URL` /
/// `--base-url` flags; `MINIMAX_BASE_URL` never reaches this chat route),
/// so gateway dialects behind a custom `base_url` (e.g. an
/// OpenRouter-compatible proxy for MiniMax M2, which still documents the
/// field) keep the mirror. Bare official hosts are classified first-party
/// because the transport appends `/v1` to a version-less base URL.
fn minimax_route_mirrors_reasoning_details(provider: ApiProvider, base_url: &str) -> bool {
    provider == ApiProvider::Minimax
        && !codewhale_config::provider::is_exact_minimax_chat_route(
            codewhale_config::ProviderKind::Minimax,
            base_url,
        )
}

fn mirror_minimax_reasoning_details_for_body(
    body: &mut Value,
    provider: ApiProvider,
    base_url: &str,
) {
    if !minimax_route_mirrors_reasoning_details(provider, base_url) {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    mirror_minimax_reasoning_details_for_messages(messages);
}

#[derive(Clone, Copy)]
enum ObjectComposition<'a> {
    AllOf(&'a [Value]),
    AnyOf(&'a [Value]),
}

enum ObjectProofTask<'a> {
    Evaluate {
        schema: &'a Value,
        references: Vec<String>,
        depth: usize,
    },
    ChooseComposition {
        // The schema node this composition walk is proving. The judgment
        // completes when the walk returns true, and that completion is what
        // the node memos record (address memo and content memo).
        subject: &'a Value,
        options: Vec<ObjectComposition<'a>>,
        next: usize,
        references: Vec<String>,
        depth: usize,
    },
    AllOf {
        branches: &'a [Value],
        next: usize,
        found_object: bool,
        references: Vec<String>,
        depth: usize,
    },
    AnyOf {
        branches: &'a [Value],
        next: usize,
        found_non_object: bool,
        references: Vec<String>,
        depth: usize,
    },
}

/// Whether a schema's `type` keyword proves an object root: the exact string
/// spelling, or an array whose sole member is `"object"`. A mixed array
/// admits non-object instances and must not prove anything (review
/// 4689524176).
fn moonshot_schema_type_is_object(schema_type: Option<&Value>) -> bool {
    match schema_type {
        Some(Value::String(spelling)) => spelling == "object",
        Some(Value::Array(members)) => members.len() == 1 && members[0].as_str() == Some("object"),
        _ => false,
    }
}

/// Whether a schema subtree carries no `$ref` key anywhere in its closure.
///
/// The content memo below may only cache judgments for reference-free
/// subtrees: a `$ref`-carrying subtree's judgment depends on the active
/// reference stack (cycle detection) and on absolute targets that live
/// outside the subtree's own content, so the same content judged in
/// different reference contexts could settle differently. With zero `$ref`
/// keys the walk resolves nothing, so identical content provably yields the
/// identical verdict. The walk is a plain iterative traversal over every
/// object member and array element — that covers `properties`, `items`,
/// `additionalProperties`, and every composition branch without enumerating
/// keywords (and taints a `"$defs"` block too, correctly: its `$ref`s would
/// resolve outside the subtree's content). Any `$ref` key marks the subtree
/// tainted, whatever its value type — conservative, never a false reuse.
fn moonshot_schema_value_is_reference_free(schema: &Value) -> bool {
    let mut pending = vec![schema];
    while let Some(current) = pending.pop() {
        match current {
            Value::Object(map) => {
                if map.contains_key("$ref") {
                    return false;
                }
                pending.extend(map.values());
            }
            Value::Array(members) => pending.extend(members.iter()),
            _ => {}
        }
    }
    true
}

pub(crate) fn moonshot_parameters_prove_object(schema: &Value) -> bool {
    const MAX_REFERENCE_DEPTH: usize = 64;
    // Each `anyOf`/`oneOf` branch costs its Evaluate plus the composition
    // continuation (~2 steps per branch), so the step budget is sized to the
    // widest union the relaxed budgets admit (MFJS_MAX_ANY_OF_ITEMS = 500):
    // 1024 ≈ 2 × 500 + slack. The original 512 cap proved true only up to
    // ~254 branches — half the advertised width — so strict:false tools with
    // 255–500-branch unions passed every budget and then silently failed the
    // object proof and dropped off the wire (round-4 review P2-2). A branch
    // that carries its own NESTED untyped union costs more than 2 steps, so
    // the per-branch model only holds when nested subtrees are not re-proved:
    // the address memo below amortizes a `$ref`-shared subtree to one proof
    // plus constant dispatch steps per reaching branch, and the content memo
    // below that amortizes identical INLINE subtrees (Pydantic-style repeats
    // with no `$ref` at all) the same way (round-5 review F1).
    const MAX_PROOF_STEPS: usize = 1024;

    // Nodes whose "admits only objects" judgment has already completed
    // successfully, keyed by node address. The serde_json tree is immutable
    // for the whole proof, so `&Value` addresses are stable keys; they are
    // only compared, never dereferenced, so no unsafe is involved. The
    // A verdict is recorded only after the node's entire closure proved true
    // with zero cycle-guard or reference-depth rejections (any such
    // rejection forces the branch false instead), and such a cycle-clean
    // proof is stack-context-free — that is the exact property that makes
    // the recorded TRUE reusable at every reaching site, even though the
    // guards themselves are path-dependent and a fresh re-proof at a deeper
    // stack could fail closed on them (round-6 review; the earlier
    // "path-independent" wording overstated it). Only the step cost is
    // saved (round-5 review P2-1).
    //
    // The address memo alone cannot help INLINE nested unions, though —
    // Pydantic-style schemas repeat the same nested union by VALUE across
    // hundreds of distinct branches with no `$ref` sharing, so every node is
    // still visited exactly once and a legal relaxed tool stayed over budget
    // (round-5 review F1). A second, content-keyed memo closes that gap:
    // `Value` is `Hash + Eq`, so a completed judgment can be reused wherever
    // the same subtree content reappears. Sound only when the cached subtree
    // is entirely `$ref`-free (the insert rule enforced by
    // [`moonshot_schema_value_is_reference_free`]): with no `$ref` anywhere
    // in the subtree, the judgment depends on nothing but the content, so
    // identical content ⇒ identical verdict; a `$ref`-carrying subtree can
    // settle differently per reference context and is never content-cached.
    // The pointer memo stays for the `$ref` path, where it is the cheap
    // short-circuit. Cost model: a query hashes the queried subtree once
    // (O(subtree)), so the memos total O(reach × subtree) ≤ O(n × depth) —
    // the same class as the other schema walks in this file.
    let mut proven: std::collections::HashSet<*const Value> = std::collections::HashSet::new();
    let mut proven_content: std::collections::HashSet<Value> = std::collections::HashSet::new();
    let root = schema;
    let mut tasks = vec![ObjectProofTask::Evaluate {
        schema,
        references: Vec::new(),
        depth: 0,
    }];
    let mut result = None;
    let mut steps = 0usize;
    while let Some(task) = tasks.pop() {
        steps += 1;
        if steps > MAX_PROOF_STEPS {
            return false;
        }
        match task {
            ObjectProofTask::Evaluate {
                schema,
                references,
                depth,
            } => {
                // Content memo hit: this very task still costs its one
                // dispatch step, but the whole sub-proof of an already-proved
                // identical subtree is skipped.
                if proven_content.contains(schema) {
                    result = Some(true);
                    continue;
                }
                if depth > MAX_REFERENCE_DEPTH {
                    return false;
                }
                let Some(object) = schema.as_object() else {
                    result = Some(false);
                    continue;
                };
                if moonshot_schema_type_is_object(object.get("type")) {
                    proven.insert(std::ptr::from_ref(schema));
                    if moonshot_schema_value_is_reference_free(schema) {
                        proven_content.insert(schema.clone());
                    }
                    result = Some(true);
                    continue;
                }
                // A node that DECLARES a `type` which cannot admit only
                // objects never proves an object root, whatever its `$ref` or
                // composition siblings say: `type` constrains the instance
                // set of the node it sits on, so a scalar spelling, the
                // scalar `"null"`, a boolean `type`, or a type array that
                // is not the sole `"object"` member leaves a non-object
                // instance admissible. Falling through to composition let
                // every such node prove an object through an `anyOf`/`allOf`
                // sibling that an intersecting `type` contradicts (round-19
                // review). An ABSENT `type` keeps the existing `$ref` and
                // composition recursion unchanged.
                if object.contains_key("type") {
                    result = Some(false);
                    continue;
                }
                if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                    if !reference.starts_with("#/")
                        || references.iter().any(|item| item == reference)
                    {
                        result = Some(false);
                        continue;
                    }
                    let Some(target) = root.pointer(&reference[1..]) else {
                        result = Some(false);
                        continue;
                    };
                    // A memoized target skips its whole sub-proof: instead of
                    // pushing an Evaluate that would only re-derive the
                    // stored verdict, complete this evaluation directly —
                    // the parent continuation reads `result` either way, and
                    // the memoized node's proof consumes no steps.
                    if proven.contains(&std::ptr::from_ref(target)) {
                        result = Some(true);
                        continue;
                    }
                    let mut references = references;
                    references.push(reference.to_string());
                    tasks.push(ObjectProofTask::Evaluate {
                        schema: target,
                        references,
                        depth: depth + 1,
                    });
                    continue;
                }
                let mut options = Vec::new();
                if let Some(branches) = object.get("allOf").and_then(Value::as_array) {
                    options.push(ObjectComposition::AllOf(branches));
                }
                if let Some(branches) = object.get("anyOf").and_then(Value::as_array) {
                    options.push(ObjectComposition::AnyOf(branches));
                }
                if let Some(branches) = object.get("oneOf").and_then(Value::as_array) {
                    options.push(ObjectComposition::AnyOf(branches));
                }
                tasks.push(ObjectProofTask::ChooseComposition {
                    subject: schema,
                    options,
                    next: 0,
                    references,
                    depth,
                });
            }
            ObjectProofTask::ChooseComposition {
                subject,
                options,
                next,
                references,
                depth,
            } => {
                if result == Some(true) {
                    // An option just proved this subject admits only objects:
                    // the judgment is complete, so record the verdict for
                    // reuse before handing it to the parent continuation —
                    // by address for the `$ref` path, by content whenever the
                    // subject subtree is entirely `$ref`-free.
                    proven.insert(std::ptr::from_ref(subject));
                    if moonshot_schema_value_is_reference_free(subject) {
                        proven_content.insert(subject.clone());
                    }
                    result = Some(true);
                    continue;
                }
                let Some(composition) = options.get(next).copied() else {
                    result = Some(false);
                    continue;
                };
                result = None;
                tasks.push(ObjectProofTask::ChooseComposition {
                    subject,
                    options,
                    next: next + 1,
                    references: references.clone(),
                    depth,
                });
                match composition {
                    ObjectComposition::AllOf(branches) => {
                        tasks.push(ObjectProofTask::AllOf {
                            branches,
                            next: 0,
                            found_object: false,
                            references,
                            depth,
                        });
                    }
                    ObjectComposition::AnyOf(branches) => {
                        tasks.push(ObjectProofTask::AnyOf {
                            branches,
                            next: 0,
                            found_non_object: false,
                            references,
                            depth,
                        });
                    }
                }
            }
            ObjectProofTask::AllOf {
                branches,
                next,
                found_object,
                references,
                depth,
            } => {
                let found_object = found_object || result.take().unwrap_or(false);
                if found_object {
                    result = Some(true);
                    continue;
                }
                if next >= branches.len() {
                    result = Some(false);
                    continue;
                }
                tasks.push(ObjectProofTask::AllOf {
                    branches,
                    next: next + 1,
                    found_object,
                    references: references.clone(),
                    depth,
                });
                if !found_object {
                    // Memoized branch: its successful verdict is delivered
                    // directly instead of pushing an Evaluate task, so the
                    // shared subtree costs no proof steps on this revisit.
                    if proven.contains(&std::ptr::from_ref(&branches[next])) {
                        result = Some(true);
                    } else {
                        result = None;
                        tasks.push(ObjectProofTask::Evaluate {
                            schema: &branches[next],
                            references,
                            depth,
                        });
                    }
                }
            }
            ObjectProofTask::AnyOf {
                branches,
                next,
                found_non_object,
                references,
                depth,
            } => {
                let found_non_object = found_non_object || !result.take().unwrap_or(true);
                if found_non_object || branches.is_empty() {
                    result = Some(false);
                    continue;
                }
                if next >= branches.len() {
                    result = Some(true);
                    continue;
                }
                tasks.push(ObjectProofTask::AnyOf {
                    branches,
                    next: next + 1,
                    found_non_object,
                    references: references.clone(),
                    depth,
                });
                if !found_non_object {
                    // Memoized branch: same direct-verdict delivery as the
                    // allOf arm above.
                    if proven.contains(&std::ptr::from_ref(&branches[next])) {
                        result = Some(true);
                    } else {
                        result = None;
                        tasks.push(ObjectProofTask::Evaluate {
                            schema: &branches[next],
                            references,
                            depth,
                        });
                    }
                }
            }
        }
    }
    result.unwrap_or(false)
}

/// Keys whose values are name→schema maps: their KEYS are property or
/// definition names, never keywords, so a property literally named `not`
/// inside `properties` is a name and must not be read as an unsupported
/// keyword. Mirrors the position-aware dispatch the shared schema walks use.
/// `dependentRequired` joins its `dependentSchemas` sibling (round-19
/// review P2): its keys are property names and its values are name lists,
/// so walking the value as a schema read the property name `mode` as an
/// unsupported keyword and dropped the tool the allowlist had just kept.
fn moonshot_schema_name_map_keyword(key: &str) -> bool {
    matches!(
        key,
        "properties"
            | "$defs"
            | "definitions"
            | "patternProperties"
            | "dependencies"
            | "dependentSchemas"
            | "dependentRequired"
    )
}

/// Keys whose values are literal instance JSON the tool can receive, never
/// schema: a `default`/`enum`/`const`/`examples` payload is data, so its
/// own keys are not schema keywords and are never walked as such.
fn moonshot_schema_instance_data_keyword(key: &str) -> bool {
    matches!(key, "default" | "enum" | "const" | "examples")
}

/// Whether every keyword in `schema`'s schema positions is inside the set the
/// relaxed lane may carry (MFJS supported ∪ reviewed relaxed extras).
///
/// Position-aware in both directions: name-map keys are names, instance-data
/// payloads are data, and every other key at a schema position is a keyword
/// that must be allowed. Never mutates and never strips — a violation drops
/// the whole tool instead, so a schema is never silently narrowed.
fn moonshot_relaxed_schema_keywords_are_supported(schema: &Value) -> bool {
    let mut pending = vec![(schema, false)];
    while let Some((value, in_name_map)) = pending.pop() {
        match value {
            Value::Object(map) => {
                if in_name_map {
                    pending.extend(map.values().map(|child| (child, false)));
                    continue;
                }
                for (key, child) in map {
                    if !crate::tools::schema_sanitize::MFJS_SUPPORTED_KEYWORDS
                        .contains(&key.as_str())
                        && !crate::tools::schema_sanitize::MOONSHOT_RELAXED_REVIEWED_KEYWORDS
                            .contains(&key.as_str())
                    {
                        return false;
                    }
                    if moonshot_schema_name_map_keyword(key) {
                        pending.push((child, true));
                    } else if !moonshot_schema_instance_data_keyword(key) {
                        pending.push((child, false));
                    }
                }
            }
            Value::Array(items) => {
                pending.extend(items.iter().map(|child| (child, false)));
            }
            _ => {}
        }
    }
    true
}

/// Sanitize every Moonshot chat tool in place, dropping only the tools whose
/// parameters cannot pass MFJS compatibility validation.
///
/// Per-tool degradation: a single incompatible tool (e.g. a third-party MCP
/// server whose schema uses keywords outside the MFJS whitelist) is excluded
/// from this request with a warning instead of failing the whole request
/// before transport. The tool name is safe to log — it is already visible in
/// the UI — while the error's `Display` deliberately carries no schema values.
///
/// One pipeline serves every Moonshot route: the wire contract is the MFJS
/// specification's supported set, uniform across the platform and Kimi Code
/// endpoints. The per-tool drop plus its projection warning stays the final
/// safety net.
///
/// Returns the names of the dropped tools, in catalog order.
fn sanitize_moonshot_chat_tools(
    chat_tools: &mut Vec<Value>,
    moonshot_strict_tool_elimination: bool,
) -> Vec<String> {
    let mut dropped = Vec::new();
    chat_tools.retain_mut(|tool| {
        let Some(function) = tool
            .as_object_mut()
            .and_then(|tool| tool.get_mut("function"))
            .and_then(Value::as_object_mut)
        else {
            return true;
        };
        // The kill switch falls through to the strict sanitizer below: the
        // tool's own `strict: false` declaration still reaches the wire on
        // survivors, but its schema is strict-clean, so nothing
        // MFJS-hostile ships.
        if !moonshot_strict_tool_elimination
            && function.get("strict").and_then(Value::as_bool) == Some(false)
        {
            if function.get("parameters").is_some_and(|parameters| {
                crate::tools::schema_sanitize::validate_kimi_relaxed_resource_budgets(parameters)
                    .is_ok()
                    && moonshot_parameters_prove_object(parameters)
                    && moonshot_relaxed_schema_keywords_are_supported(parameters)
            }) {
                // Explicit API opt-in to the non-MFJS lane. Preserve the
                // original schema and description verbatim, including root
                // composition, bounds, defaults, and dependent keywords.
                return true;
            }
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unnamed>")
                .to_string();
            let shown =
                crate::core::events::bounded_tool_projection_warning_names(std::slice::from_ref(&name))
                    .pop()
                    .unwrap_or_else(|| "<unnamed>".to_string());
            tracing::warn!(
                tool = %shown,
                "dropping Moonshot strict:false tool: parameters exceed local budgets, do not prove a JSON object root, or carry a keyword outside the supported relaxed set"
            );
            // The builder's function name is the codec-encoded wire
            // spelling; every drop report speaks registry spellings, so
            // decode before reporting (round-16 review; matches the
            // mint/wire/duplicate drop paths).
            dropped.push(try_from_api_tool_name(&name).unwrap_or(name));
            return false;
        }
        let Some(parameters) = function.get_mut("parameters") else {
            return true;
        };
        match crate::tools::schema_sanitize::sanitize_for_kimi_parameters(parameters) {
            Ok(()) => true,
            Err(error) => {
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>")
                    .to_string();
                let shown = crate::core::events::bounded_tool_projection_warning_names(
                    std::slice::from_ref(&name),
                )
                .pop()
                .unwrap_or_else(|| "<unnamed>".to_string());
                tracing::warn!(
                    tool = %shown,
                    error = %error,
                    "dropping Moonshot tool from this request: parameters failed safe compatibility validation"
                );
                // The builder's function name is the codec-encoded wire
                // spelling; every drop report speaks registry spellings, so
                // decode before reporting (round-16 review; matches the
                // mint/wire/duplicate drop paths).
                dropped.push(try_from_api_tool_name(&name).unwrap_or(name));
                false
            }
        }
    });
    dropped
}

/// The documented Kimi function-call `name` pattern,
/// `^[a-zA-Z_][a-zA-Z0-9-_]{0,127}$`, checked exactly.
fn moonshot_wire_name_is_valid(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes
            .first()
            .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-'))
}

/// Give digit-led API tool names the `_` prefix the Kimi wire requires.
///
/// Kimi's function-call `name` pattern is `^[a-zA-Z_][a-zA-Z0-9-_]{0,127}$`
/// (platform.kimi.ai tool-use documents, fetched 2026-11-05): a leading
/// digit sits outside the supported set, and `to_api_tool_name` only escapes
/// characters the pattern cannot express at any position. Only the Moonshot
/// path applies this — no other provider's documents carry the
/// leading-character ban.
///
/// The mapping must stay reversible on two axes (review threads on
/// 5896144003). Collision: when THIS request already advertises the minted
/// spelling (registry keys `3d_render` and `_3d_render` are distinct and can
/// coexist — review 5886233560), both would advertise as `_3d_render`,
/// `moonshot_response_tool_owners` could not map that decoded identity to
/// one owner, and `resolve_tool_definition`'s mint claim would beat the raw
/// twin's own exact lookup — so the digit-led tool is dropped from THIS
/// request instead. Length: the pattern admits at most 128 characters, so a
/// 128-character digit-led name mints to 129 and the provider would 400 the
/// whole request — that tool is dropped too. Both drops run against the
/// tools THIS request actually carries (the caller sanitizes first), so a
/// sibling schema sanitization already removed is not on the wire and can
/// never suppress a valid tool.
///
/// A removed sibling also cannot LEND its spelling to a survivor, because
/// response resolution never consults the full registry: the request-owned
/// owner map is built from the ADVERTISED tools array
/// (`moonshot_response_tool_owners`) and a response spelling resolves through
/// it (`moonshot_response_tool_name`), while `resolve_tool_definition`
/// (crates/tui/src/core/engine/turn_loop.rs) gives a request-owned mint claim
/// precedence over the raw exact lookup and refuses an unowned `_<digit>`
/// spelling outright instead of falling through to the fuzzy resolver. A
/// survivor advertised under `_3d_render` therefore always dispatches
/// `3d_render`, never the removed `_3d_render` handler. Returns the dropped
/// tools' REGISTRY spellings plus the surviving mint spellings (registry ->
/// wire), which the forced-choice check uses to tell a shadowed name from a
/// live one.
fn prefix_digit_led_tool_names_for_moonshot(
    chat_tools: &mut Vec<Value>,
) -> (Vec<String>, std::collections::HashMap<String, String>) {
    // The collision space is exactly the wire spellings THIS request still
    // carries after schema sanitization. Each survivor's wire name is
    // `to_api_tool_name(registry_name)` (see `tool_to_chat`), so this set
    // already covers every sibling that can be reached by a response — and
    // excludes the ones sanitization dropped.
    let wire_names: std::collections::HashSet<String> = chat_tools
        .iter()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut dropped = Vec::new();
    let mut minted_names = std::collections::HashMap::new();
    chat_tools.retain_mut(|tool| {
        let Some(function) = tool
            .as_object_mut()
            .and_then(|tool| tool.get_mut("function"))
            .and_then(Value::as_object_mut)
        else {
            return true;
        };
        let Some(name) = function
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            dropped.push("<unnamed>".to_string());
            return false;
        };
        let digit_led = name.as_bytes().first().is_some_and(u8::is_ascii_digit);
        let final_name = if digit_led {
            format!("_{name}")
        } else {
            name.clone()
        };
        if !moonshot_wire_name_is_valid(&final_name) {
            // The failing spelling is untrusted catalog content and can be
            // arbitrarily long; the projection-warning sanitizer bounds it
            // for the log (round-11 review).
            let shown =
                crate::core::events::bounded_tool_projection_warning_names(std::slice::from_ref(&name))
                .pop()
                .unwrap_or_else(|| "<unnamed>".to_string());
            tracing::warn!(
                tool = %shown,
                wire_length = final_name.len(),
                "dropping Moonshot tool from this request: final wire name violates ^[a-zA-Z_][a-zA-Z0-9-_]{{0,127}}$"
            );
            // The report machinery documents registry spellings, and the
            // function name here is the codec-encoded spelling the caller
            // built; decode before reporting so the diagnostic shows the
            // user's tool name (round-15 review).
            dropped.push(try_from_api_tool_name(&name).unwrap_or(name));
            return false;
        }
        if digit_led && wire_names.contains(&final_name) {
            let shown =
                crate::core::events::bounded_tool_projection_warning_names(std::slice::from_ref(&name))
                    .pop()
                    .unwrap_or_else(|| "<unnamed>".to_string());
            tracing::warn!(
                tool = %shown,
                wire = %final_name,
                "dropping Moonshot tool from this request: the minted wire name collides with an existing catalog tool"
            );
            // Same decode-before-report rule as the wire-name drop above
            // (round-15 review): the function name is codec-encoded here.
            dropped.push(try_from_api_tool_name(&name).unwrap_or(name));
            return false;
        }
        if digit_led {
            minted_names.insert(name, final_name.clone());
            function.insert("name".into(), json!(final_name));
        }
        true
    });
    (dropped, minted_names)
}

/// Drop LATER tools whose decoded identity an earlier survivor already owns.
///
/// The codec behind `to_api_tool_name` is injective, so two survivors can
/// share one decoded identity only by carrying the SAME final wire spelling:
/// two registry entries with the same name (an MCP tool exposed twice, a
/// duplicated catalog entry), or two same-named digit-led entries that mint
/// identically. (A digit-led name whose mint would collide with a DIFFERENT
/// sibling's encoded spelling is already dropped upstream by
/// [`prefix_digit_led_tool_names_for_moonshot`].) Before this dedupe, such a
/// request shipped two same-named tools and
/// `moonshot_response_tool_owners` bailed the WHOLE request. Per-tool
/// degradation keeps owner resolution unambiguous (first survivor wins) and
/// the request shippable: the later duplicate is dropped like the schema and
/// mint-collision drops, reported under its registry spelling through the
/// same `omitted_tool_names` machinery.
fn drop_duplicate_moonshot_decoded_identities(
    chat_tools: &mut Vec<Value>,
    minted_names: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut dropped = Vec::new();
    chat_tools.retain_mut(|tool| {
        let Some(name) = tool
            .pointer("/function/name")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            // A missing final name is left for the strict outbound backstop
            // in `moonshot_response_tool_owners` to refuse.
            return true;
        };
        // The mint and wire-name filters upstream only emit canonical codec
        // spellings, so this decode cannot fail in practice; an unexpected
        // failure is the backstop's strict refusal, not a silent pass.
        let Ok(decoded) = try_from_api_tool_name(&name) else {
            return true;
        };
        if seen.insert(decoded.clone()) {
            return true;
        }
        let registry = match minted_names
            .iter()
            .find(|(_, minted)| minted.as_str() == name.as_str())
        {
            // Mint-map keys are encoded spellings (the map is built during
            // minting), so decode the recovered key before reporting — the
            // codec is injective and decode re-encodes byte-identically
            // (round-15 review).
            Some((key, _)) => try_from_api_tool_name(key).unwrap_or_else(|_| key.clone()),
            // The fallback is already the decoded identity: a plain registry
            // spelling like `get--latest` is simultaneously the canonical
            // encoding of `get-latest`, so re-decoding it would report a
            // different tool than the one dropped (round-16 review).
            None => decoded.clone(),
        };
        // A decoded identity can carry control characters the codec
        // faithfully restored from a hostile wire name; the projection-
        // warning sanitizer bounds both spellings for the log (round-11
        // review).
        let (shown_registry, shown_decoded) = {
            let bounded = crate::core::events::bounded_tool_projection_warning_names(&[
                registry.clone(),
                decoded.clone(),
            ]);
            (
                bounded.first().cloned().unwrap_or_else(|| "<unnamed>".to_string()),
                bounded.get(1).cloned().unwrap_or_else(|| "<unnamed>".to_string()),
            )
        };
        tracing::warn!(
            tool = %shown_registry,
            decoded_identity = %shown_decoded,
            "dropping Moonshot tool from this request: another tool already owns this decoded identity"
        );
        dropped.push(registry);
        false
    });
    dropped
}

/// Map each response-visible decoded identity to its exact registry owner.
/// The final tools array is authoritative; mint restoration additionally
/// requires this request's decoded mint-owner map. Duplicate decoded
/// identities are rejected instead of resolved by map iteration order — the
/// request builder dedupes them per-tool upstream
/// ([`drop_duplicate_moonshot_decoded_identities`]), so this strict bail is
/// a backstop for any future caller that skips the builder.
fn moonshot_response_tool_owners(
    body: &Value,
    mint_owners: &std::collections::HashMap<String, String>,
) -> Result<std::collections::HashMap<String, String>> {
    let mut response_owners = std::collections::HashMap::new();
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return Ok(response_owners);
    };
    for tool in tools {
        let wire = tool
            .pointer("/function/name")
            .and_then(Value::as_str)
            .context("Moonshot tool is missing its final wire name")?;
        if !moonshot_wire_name_is_valid(wire) {
            bail!("Moonshot final tool wire name violates the documented pattern");
        }
        let decoded = try_from_api_tool_name(wire)?;
        let registry = mint_owners
            .iter()
            .find(|(_, minted)| *minted == &decoded)
            .map(|(registry, _)| registry.clone())
            .unwrap_or_else(|| decoded.clone());
        if response_owners.insert(decoded.clone(), registry).is_some() {
            bail!("Moonshot request has a collision on decoded tool identity '{decoded}'");
        }
    }
    Ok(response_owners)
}

/// Resolve one Moonshot RESPONSE tool name to this request's registry owner.
///
/// OUTBOUND enforcement stays exact: the wire-name pattern, canonical decode,
/// and owner-membership checks are strict, so an `Ok` resolution is the same
/// identity the request offered. An `Err` is INBOUND resilience input — call
/// sites treat it per-tool: the block is kept with the CANONICAL DECODED
/// identity when the spelling decodes (dispatch then executes the denoted
/// identity if it is active, or reports the standard unknown-tool error if
/// not) and with the raw spelling only for a non-canonical one; storing the
/// raw wire spelling would let it exact-match a different handler in the
/// engine's registry lookup (round-10 review). They must never turn an `Err`
/// into a whole-turn failure.
fn moonshot_response_tool_name(
    wire: &str,
    owners: &std::collections::HashMap<String, String>,
) -> Result<String> {
    if !moonshot_wire_name_is_valid(wire) {
        bail!("Moonshot response tool name violates the final wire-name pattern");
    }
    let decoded = try_from_api_tool_name(wire)?;
    owners.get(&decoded).cloned().ok_or_else(|| {
        anyhow::anyhow!("Moonshot response tool '{decoded}' was not offered by this request")
    })
}

/// Count a REPLAYED (cache-hit) blocking response's tool-call blocks whose
/// names this request's owner map cannot resolve — the same counting the
/// fresh-parse path performs in `parse_chat_message_for_route_with_owners`.
/// A cache hit returns before that parse runs, so replaying a response that
/// carries raw unowned names would lose the bounded diagnostic entirely; the
/// count feeds the identical warn without changing the cache entry type
/// (round-4 review P3).
///
/// The membership test runs in the identity domain the fresh parse RESOLVED
/// INTO, not back in the raw wire domain. With owners, a fresh parse replaces
/// every owned call's raw wire spelling with the map's REGISTRY owner, so the
/// cached blocks store registry spellings for owned calls and raw wire
/// spellings only for calls that failed resolution. Re-running
/// [`moonshot_response_tool_name`] on a stored name would re-check the wire
/// pattern against a post-resolution spelling and misread a minted tool's
/// digit-led registry identity (`3d_render` — the fresh parse's own Ok
/// replacement value) as a pattern violation, warning on every replay of an
/// owned call. The fresh parse counted the RAW wire spelling it received;
/// the replay side compares the stored name against the owner map's registry
/// identities directly (round-5 review C2-F1). The two domains agree on every
/// block except one diagnostics-only corner: a raw echo of a minted tool's
/// registry spelling (wire-invalid, so the fresh parse counted it) matches
/// the registry identity here and stays silent on replay.
fn moonshot_cached_response_unowned_tool_count(
    response: &MessageResponse,
    owners: &std::collections::HashMap<String, String>,
) -> usize {
    response
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { name, .. } => Some(name),
            _ => None,
        })
        .filter(|name| !owners.values().any(|registry| registry == *name))
        .count()
}

/// Reconcile replayed assistant calls with this request's owner map. A raw
/// digit-led registry name may only be minted when that exact owner survived;
/// an already-prefixed spelling must be owned either by a live mint or by a
/// raw tool on this request. Otherwise the old identity is ambiguous and is
/// passed through untouched rather than rebound by the current catalog. The
/// same INBOUND resilience covers calls whose name is missing, fails the
/// canonical decode, violates the final wire-name pattern, exceeds the
/// final wire contract, or names a stale non-digit-led identity that is
/// simply not offered this turn (a stale valid name re-encodes to itself, so
/// the untouched pass-through is byte-identical): they are inert replay
/// context (dispatch keys on RESPONSE spellings, never on history), and one
/// malformed entry must not make the whole request unbuildable. Every such
/// entry feeds the single bounded warn. OUTBOUND enforcement — the pattern,
/// length, and collision checks over THIS request's tools array in
/// [`moonshot_response_tool_owners`] — stays strict. Returns the number of
/// pass-through entries (the bounded-warn count).
fn apply_moonshot_history_tool_call_identities(
    body: &mut Value,
    mint_owners: &std::collections::HashMap<String, String>,
) -> Result<usize> {
    let response_owners = moonshot_response_tool_owners(body, mint_owners)?;
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(0);
    };
    // History tool-call names that this request cannot resolve to an owner
    // are inert context: the provider accepts replayed names outside the
    // offered set (the build this PR started from replayed every
    // non-digit-led history name untouched and re-minted the digit-led class
    // unconditionally), and dispatch keys on RESPONSE spellings, never on
    // replayed history. Failing the whole request build here would wedge the
    // session permanently whenever the tool set changed between turns — an
    // MCP disconnect, a new collision, or a schema drop would leave every
    // later request unbuildable until history was cleared by hand. The
    // fallible `bail!`s that risk came from THIS PR's own intermediate
    // rounds (review 6061318874); the pre-PR build never failed here. Pass
    // unownable names through untouched and say so once.
    let mut passed_through = 0usize;
    for message in messages {
        let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for call in calls {
            let Some(function) = call.get_mut("function").and_then(Value::as_object_mut) else {
                // Still a pass-through the aggregate warn must count, or a
                // malformed entry hides from the one bounded diagnostic
                // (round-16 review).
                passed_through += 1;
                continue;
            };
            // A replayed call with no name is malformed history context:
            // skipping it keeps the request buildable (same INBOUND
            // rationale as the unowned pass-through branches below) instead
            // of failing the whole conversation build on one bad entry.
            let Some(name) = function
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                passed_through += 1;
                continue;
            };
            let Ok(decoded) = try_from_api_tool_name(&name) else {
                passed_through += 1;
                continue;
            };
            let digit_led = decoded.as_bytes().first().is_some_and(u8::is_ascii_digit);
            if !digit_led && !moonshot_wire_name_is_valid(&name) {
                // A contract-violating replayed name stays untouched: it is
                // inert history the provider already accepted once, and a
                // per-tool pass-through mirrors the response-side
                // unknown-name resilience instead of wedging the session.
                passed_through += 1;
                continue;
            }
            let final_decoded = if digit_led {
                // A digit-led identity is re-minted for HISTORY regardless of
                // this request's owner map (the build this PR started from
                // re-minted unconditionally): history entries are inert —
                // dispatch keys on response spellings, never on replayed
                // history — so the re-mint cannot rebind which handler a
                // replayed call reaches, while shipping the raw digit-led
                // registry spelling would (a) violate the outbound wire
                // pattern the tools array itself enforces and (b) flip the
                // stored name between `3d_render` and `_3d_render` as mint
                // owners come and go with MCP reconnects, mutating
                // provider-visible history bytes non-monotonically (round-14
                // review; the round-13 pass-through shipped both problems).
                format!("_{decoded}")
            } else if response_owners.contains_key(&decoded) {
                decoded
            } else {
                // Unowned valid identity: a stale non-digit-led name from an
                // earlier catalog. Response names are stored canonically (the
                // parse sites keep the decoded identity; round-10 review), so
                // the untouched spelling already equals the identity's own
                // wire form and leaving it is byte-identical to rewriting it
                // — but it counts toward the same bounded pass-through warn
                // as the missing/decode-fail/pattern classes so the
                // pass-through never goes undiagnosed (round-4 review P3-10).
                passed_through += 1;
                continue;
            };
            let final_wire = to_api_tool_name(&final_decoded);
            if !moonshot_wire_name_is_valid(&final_wire) {
                // A rewritten spelling would exceed the final wire contract;
                // leave the original history name untouched (INBOUND
                // resilience) rather than failing the whole request build.
                passed_through += 1;
                continue;
            }
            function.insert("name".into(), json!(final_wire));
        }
    }
    if passed_through > 0 {
        crate::logging::warn(format!(
            "Moonshot replay: {passed_through} history tool-call name(s) have no owner in this request (or are missing/violate the wire contract); left untouched"
        ));
    }
    Ok(passed_through)
}

/// The final Chat Completions wire payload for one request.
///
/// Produced by [`build_chat_wire_body`], the single place where a
/// `MessageRequest` becomes Chat-shaped JSON. It is reached only through
/// [`super::DeepSeekClient::prepare_outbound_request`], the shared outbound
/// seam that the blocking transport, the streaming transport, and
/// `/preview-request` all consume — so a preview cannot drift from what would
/// be sent, and no other dialect is projected through this builder.
///
/// Seam concept harvested from PR #1099 (`build_sanitized_chat_completion_body`)
/// by TaoMu (GTC2080); re-implemented against the current client shape.
pub(crate) struct ChatWireBody {
    /// Provider-shaped JSON body, post-sanitizers.
    pub(crate) body: Value,
    /// The model id actually placed on the wire (may differ from the
    /// configured/display model for routed providers).
    pub(crate) model: String,
    /// Tokens re-sent because thinking-mode replay substituted or preserved
    /// `reasoning_content`, on Chat Completions paths that run the sanitizer.
    pub(crate) replay_input_tokens: Option<u32>,
    /// Registry-spelling tool names omitted from this request: schemas the
    /// Moonshot MFJS validator rejects, mint collisions, invalid final wire
    /// names, and duplicate decoded identities. Kept outside the wire body
    /// so the caller can surface one bounded diagnostic without leaking
    /// schema data; every path decodes the codec-encoded wire spelling
    /// before reporting (round-16 review).
    pub(crate) omitted_tool_names: Vec<String>,
    /// The post-filter mint ownership this request actually advertised:
    /// registry spelling → minted `_<digit>` wire spelling, only for tools
    /// that survived schema projection AND the collision/length filters.
    /// Dispatch must decide mint ownership from THIS map, not from the
    /// engine's active set — a tool that is active but schema-dropped or
    /// collision-dropped never owned its minted spelling on the wire
    /// (review 5915692444). Empty on every non-Moonshot route.
    pub(crate) moonshot_mint_owners: std::collections::HashMap<String, String>,
}

/// Build the Chat Completions wire body for `request`.
///
/// `stream` selects the streaming shape (`stream` + `stream_options`). The
/// replay sanitizer also runs on supported Moonshot blocking requests so both
/// transports honor the same final effective thinking state.
/// Test seam defaulting the Moonshot relaxed tool lane to shipping. The
/// production build path always goes through
/// [`build_chat_wire_body_with_policy`] with the client-frozen policy.
#[cfg(test)]
pub(crate) fn build_chat_wire_body(
    request: &MessageRequest,
    provider: ApiProvider,
    base_url: &str,
    stream: bool,
) -> Result<ChatWireBody> {
    build_chat_wire_body_with_policy(request, provider, base_url, stream, false)
}

/// Build the Chat wire body with the Moonshot tool-lane policy explicit.
/// With `moonshot_strict_tool_elimination` set, tools declaring
/// `strict: false` lose the relaxed lane: their schemas run through the
/// same strict sanitizer as every other tool and a schema the strict
/// intersection cannot represent drops per-tool — no complex schema ships,
/// so the relaxed lane's whole-request-400 residual cannot fire
/// (round-10 review disposition, round-13 wave).
pub(crate) fn build_chat_wire_body_with_policy(
    request: &MessageRequest,
    provider: ApiProvider,
    base_url: &str,
    stream: bool,
    moonshot_strict_tool_elimination: bool,
) -> Result<ChatWireBody> {
    let messages =
        build_chat_messages_for_request_and_provider_and_route(request, provider, base_url);
    let model = {
        let wire = wire_model_for_provider_route(provider, base_url, &request.model);
        crate::models::effective_muse_wire_id(&wire).to_string()
    };
    validate_google_thought_signature_replay(provider, base_url, &model, &messages)?;
    let mut body = if stream {
        json!({
            "model": model.clone(),
            "messages": messages,
            "max_tokens": request.max_tokens,
            "stream": true,
            "stream_options": {
                "include_usage": true
            },
        })
    } else {
        json!({
            "model": model.clone(),
            "messages": messages,
            "max_tokens": request.max_tokens,
        })
    };
    apply_provider_token_limit(&mut body, provider, base_url, &model, request.max_tokens);

    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(top_p) = request.top_p {
        body["top_p"] = json!(top_p);
    }
    let mut omitted_tool_names = Vec::new();
    // Decoded identities (raw registry spellings) of the tools that survived
    // schema sanitization, pre-prefix: the comparison space for the
    // forced-choice check, distinct from the minted aliases below (review
    // thread on 5897491074).
    let mut moonshot_offered_registry_names: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut moonshot_minted_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if let Some(tools) = request.tools.as_ref() {
        let mut chat_tools: Vec<_> = tools
            .iter()
            .map(|tool| {
                if provider == crate::config::ApiProvider::Moonshot {
                    tool_to_chat_for_base_url(tool, base_url)
                } else {
                    // The explicit non-strict clone only happens when
                    // normalization actually applies and the schema is within
                    // the shared depth limit (review 4689524222); otherwise
                    // the borrowed tool is serialized verbatim.
                    let normalized = super::normalized_explicit_non_strict_tool(tool);
                    let tool = normalized.as_ref().unwrap_or(tool);
                    tool_to_chat_for_base_url(tool, base_url)
                }
            })
            .collect();
        // Strict Moonshot function parameters must end at a plain object root.
        // Root composition that cannot be represented without losing
        // constraints drops the strict tool; only an explicit strict:false
        // preserves it verbatim. Per-tool degradation keeps one incompatible
        // tool from sinking the whole request.
        if matches!(provider, crate::config::ApiProvider::Moonshot) {
            // Schema sanitization runs FIRST and records registry spellings.
            // The mint collision check below therefore counts only the tools
            // that survive it: an invalid `_3d_render` sibling must not
            // suppress a valid `3d_render` as a phantom collision, or neither
            // tool would be advertised (review thread on 5896144003). The
            // earlier full-registry capture (review 5910671961) was removed:
            // it dropped a LIVE tool over a sibling this request never
            // carries, and it was unnecessary because a removed sibling can
            // never answer for the minted spelling — the response owner map
            // is built from THIS request's advertised tools
            // (`moonshot_response_tool_owners` /`moonshot_response_tool_name`)
            // and `resolve_tool_definition` claims a request-owned mint before
            // the raw exact lookup, refusing any unowned `_<digit>` spelling.
            omitted_tool_names =
                sanitize_moonshot_chat_tools(&mut chat_tools, moonshot_strict_tool_elimination);
            moonshot_offered_registry_names = chat_tools
                .iter()
                .filter_map(|tool| {
                    tool.get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                })
                .map(|wire_name| {
                    // Canonicalize the ENCODED wire spelling to its decoded
                    // identity — the raw registry spelling the forced-choice
                    // check speaks. The codec round-trips
                    // (`to_api_tool_name(try_from_api_tool_name(w)) == w`),
                    // so wire `get--latest` lands as registry `get-latest`
                    // and compares like-for-like with a forced raw name
                    // (round-4 review P2-6).
                    try_from_api_tool_name(wire_name).unwrap_or_else(|_| wire_name.to_owned())
                })
                .collect();
            let (collision_dropped, minted_names) =
                prefix_digit_led_tool_names_for_moonshot(&mut chat_tools);
            omitted_tool_names.extend(collision_dropped);
            moonshot_minted_names = minted_names;
            let duplicate_dropped =
                drop_duplicate_moonshot_decoded_identities(&mut chat_tools, &moonshot_minted_names);
            // The forced-choice check must answer against the tools THIS
            // request finally advertises: a raw spelling dropped by the
            // final wire-name validation above is absent from the wire even
            // though it survived schema sanitization, so forcing it would
            // emit a tool_choice the provider rejects wholesale (review
            // 4689524191). Every drop path reports the REGISTRY spelling
            // (decode-before-report, rounds 15-16), so the entries remove
            // from the offered set directly. Re-decoding here corrupted the
            // set: a registry identity that canonically decodes to a LIVE
            // tool's name (`get--latest` → `get-latest`) removed the live
            // tool, and a legitimate forced choice of it then failed the
            // offered-set check and bailed the whole request (round-17
            // review).
            for dropped in &omitted_tool_names {
                moonshot_offered_registry_names.remove(dropped);
            }
            // The dedupe reports ride the same receipt but never shrink the
            // offered set: the FIRST survivor still owns the dropped entry's
            // identity, so a forced choice naming it stays live.
            omitted_tool_names.extend(duplicate_dropped);
        }
        if provider != crate::config::ApiProvider::Moonshot {
            for tool in &mut chat_tools {
                if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut)
                    && function.get("strict").and_then(Value::as_bool) == Some(false)
                {
                    function.remove("strict");
                }
            }
        }
        // xAI rejects a parameters root that is neither an object schema nor
        // a root-level union of object branches (e.g. apply_patch's root
        // `oneOf` required-groups) with a 400 naming the tool; a documented
        // union of object schemas passes through with its branch structure
        // preserved (normalization still applies inside the branches).
        if matches!(provider, crate::config::ApiProvider::Xai) {
            for t in &mut chat_tools {
                let Some(function) = t
                    .as_object_mut()
                    .and_then(|t| t.get_mut("function"))
                    .and_then(|f| f.as_object_mut())
                else {
                    continue;
                };
                let note = function.get_mut("parameters").and_then(|parameters| {
                    crate::tools::schema_sanitize::sanitize_for_xai_parameters(parameters)
                });
                if let Some(note) = note {
                    let description = function
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let description = if description.is_empty() {
                        note
                    } else {
                        format!("{description} {note}")
                    };
                    function.insert("description".to_string(), json!(description));
                }
            }
        }
        // When per-tool degradation (or the caller) left no tools, omit the
        // key entirely: an empty `tools` array — or a `tool_choice` pointing
        // at a dropped tool — is itself a fresh 400 on strict providers.
        if !chat_tools.is_empty() {
            body["tools"] = json!(chat_tools);
        }
    }
    if let Some(choice) = request.tool_choice.as_ref()
        && should_send_tool_choice_for_chat(provider, request.reasoning_effort.as_deref(), choice)
        && let Some(mut mapped) = map_tool_choice_for_chat(
            choice,
            matches!(provider, crate::config::ApiProvider::Moonshot)
                && moonshot_route_supports_required_tool_choice(provider, base_url, &model),
        )
    {
        if matches!(provider, crate::config::ApiProvider::Moonshot)
            && let Some(forced) = mapped
                .pointer("/function/name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        {
            // A forced call must name the same wire spelling the tools array
            // carries (see `prefix_digit_led_tool_names_for_moonshot`), both
            // so the documented pattern holds and so the dropped-tool check
            // below compares like against like. A `type:"tool"` choice is
            // already canonical codec output, but an OpenAI-shaped
            // `type:"function"` choice passes `map_tool_choice_for_chat`
            // verbatim and can arrive in its RAW registry spelling
            // (`get-latest`), which never matched the encoded offered set and
            // bailed the whole request even though the tool was on the wire
            // (round-4 review P2-6). Canonicalize through the same codec
            // before naming the wire and before any comparison; a
            // non-canonical forced name fails the decode and keeps its
            // spelling, which the offered checks below refuse.
            let forced_identity =
                try_from_api_tool_name(&forced).unwrap_or_else(|_| forced.clone());
            let encoded_forced = to_api_tool_name(&forced_identity);
            let digit_led = forced.as_bytes().first().is_some_and(u8::is_ascii_digit);
            let wire_name = if digit_led {
                format!("_{encoded_forced}")
            } else {
                encoded_forced.clone()
            };
            if wire_name
                != *mapped
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                && let Some(function) = mapped.get_mut("function").and_then(Value::as_object_mut)
            {
                function.insert("name".into(), json!(wire_name.clone()));
            }
            // A forced call must name the REGISTRY tool THIS request
            // offers under the forced spelling. A digit-led forced name is
            // live only when THAT registry tool survived to mint that
            // exact wire name (a collision or length drop shadows it even
            // though a namesake twin advertises the same spelling); the
            // mint map is keyed by the tools' ENCODED pre-mint spellings,
            // so the lookup re-encodes the canonical identity to match. A
            // non-digit-led forced name is live only when the registry
            // entry with THAT name itself survived — a minted alias of a
            // different digit-led survivor must not answer for it, or a
            // forced call for a schema-dropped underscore tool would
            // dispatch onto the dropped registry handler through
            // exact-match precedence (review thread on 5897491074).
            let forced_is_offered = if digit_led {
                moonshot_minted_names
                    .get(&encoded_forced)
                    .is_some_and(|minted| minted == &wire_name)
            } else {
                moonshot_offered_registry_names.contains(&forced_identity)
            };
            if !forced_is_offered {
                // The forced name can miss the offered set through every
                // per-tool drop path, not just two of them: schema
                // sanitization, an unnamed entry, the wire-name pattern or a
                // mint collision, the duplicate-decoded-identity dedupe — or
                // the forced spelling itself failing canonical decode. Name
                // them all and surface the same bounded omitted receipt the
                // projection warn carries, so an operator can tell a typo'd
                // forced name from a degraded catalog (round-5 review C1-F1).
                let omitted_note = if omitted_tool_names.is_empty() {
                    "no catalog tools were dropped from this request".to_string()
                } else {
                    let bounded_omitted =
                        crate::core::events::bounded_tool_projection_warning_names(
                            &omitted_tool_names,
                        );
                    format!(
                        "tools omitted from this request: {}",
                        crate::core::events::tool_projection_warning_tool_list(
                            &bounded_omitted,
                            omitted_tool_names.len(),
                        )
                    )
                };
                bail!(
                    "Moonshot cannot force tool '{wire_name}' because it is not offered on this request (dropped as schema-incompatible, unnamed, wire-name-pattern-violating, mint-colliding, or a duplicate decoded identity, or the forced name fails canonical decode; {omitted_note})"
                );
            }
        }
        if body.get("tools").is_some() {
            // Validated where it is put on the wire: a request whose tools
            // were all dropped carries no `tool_choice` to refuse.
            // `strict_tool_mode` passes `required` on every tool-bearing
            // turn, so refusing it for a tool-less body failed legacy routes
            // locally where base simply sent the request without the field
            // (round-9 review).
            validate_moonshot_tool_choice(
                provider,
                base_url,
                &model,
                request.reasoning_effort.as_deref(),
                choice,
            )?;
            body["tool_choice"] = mapped;
        }
    }
    apply_route_reasoning_controls(
        &mut body,
        provider,
        base_url,
        &model,
        request.reasoning_effort.as_deref(),
    );
    apply_direct_moonshot_fixed_sampling(&mut body, provider, base_url, &model);
    apply_kimi_code_fixed_sampling(&mut body, provider, base_url, &model);

    // Bulletproof final sanitizer: walk the wire payload and force
    // `reasoning_content` onto any assistant message that has tool_calls
    // but no reasoning_content. DeepSeek's thinking-mode API rejects
    // such messages with a 400. This is the last line of defense after
    // engine-side and build-side substitution; if either upstream path
    // misses a case (e.g. a session restored from disk, a sub-agent
    // adding messages directly, or a cached prefix mismatch), this pass
    // still produces a valid request.
    let replay_input_tokens = if stream
        || is_exact_direct_moonshot_supported_route(provider, base_url, &model)
        || is_exact_kimi_code_supported_route(provider, base_url, &model)
    {
        sanitize_thinking_mode_messages_for_route(
            &mut body,
            &model,
            request.reasoning_effort.as_deref(),
            provider,
            base_url,
        )
    } else {
        None
    };
    mirror_minimax_reasoning_details_for_body(&mut body, provider, base_url);

    // The ownership map is the minted spelling the post-filtered request
    // carries, DECODED through the same codec the response decoder applies
    // (from_api_tool_name): dispatch receives response names AFTER that
    // decode, so the map must speak the decoded identity or its reverse
    // lookup misses every name the codec changed — `_3d--render` on the
    // wire decodes to `_3d-render` before dispatch ever sees it
    // (review 5916467676).
    let moonshot_mint_owners = moonshot_minted_names
        .iter()
        .map(|(registry, minted)| {
            let registry = try_from_api_tool_name(registry)
                .expect("minted registry names were validated on the final wire");
            let minted = try_from_api_tool_name(minted)
                .expect("minted names were validated on the final wire");
            (registry, minted)
        })
        .collect();
    if provider == ApiProvider::Moonshot {
        apply_moonshot_history_tool_call_identities(&mut body, &moonshot_mint_owners)?;
    }

    Ok(ChatWireBody {
        body,
        model,
        replay_input_tokens,
        omitted_tool_names,
        moonshot_mint_owners,
    })
}

impl DeepSeekClient {
    pub(super) async fn create_message_chat(
        &self,
        prepared: &super::PreparedOutboundRequest,
        cacheable: bool,
    ) -> Result<MessageResponse> {
        let body = &prepared.body;
        let response_tool_owners = if self.api_provider == ApiProvider::Moonshot {
            moonshot_response_tool_owners(body, &prepared.moonshot_mint_owners)?
        } else {
            std::collections::HashMap::new()
        };

        let response_cache_key = if cacheable {
            let wire_body =
                serde_json::to_vec(&body).context("Failed to serialize Chat API cache key")?;
            let key = crate::llm_response_cache::ResponseCache::make_key(
                self.api_provider.as_str(),
                &self.base_url,
                self.path_suffix.as_deref(),
                &self.api_key,
                &wire_body,
            );
            if let Some(cached) = crate::llm_response_cache::response_cache().get(&key) {
                // A cache hit skips the parse below, where the bounded
                // unowned-tools warn lives; replaying a response that carries
                // raw unowned names would otherwise lose the diagnostic
                // (round-4 review P3). The cache key pins this exact wire
                // body, so the owners computed above are the ones the cached
                // blocks were parsed against. Same counting semantics as the
                // parse path, one bounded warn — and the same domain: the
                // fresh parse counts only when the owners map exists
                // (Moonshot), so an empty map must not count every tool
                // block of a generic provider's replay.
                let unowned = if self.api_provider == ApiProvider::Moonshot {
                    moonshot_cached_response_unowned_tool_count(&cached, &response_tool_owners)
                } else {
                    0
                };
                if unowned > 0 {
                    crate::logging::warn(format!(
                        "Moonshot response contains {unowned} tool call(s) naming tools this request did not offer; the block is carried with its canonical identity so dispatch resolves each like any other response name (an unresolved name reports the standard unknown-tool error)"
                    ));
                }
                return Ok(cached);
            }
            Some(key)
        } else {
            None
        };

        // The endpoint was resolved by the shared seam alongside the body, so
        // a route-shape decision (e.g. DeepSeek's strict-tools `/beta` path)
        // cannot be made twice with two different answers.
        let url = prepared.endpoint.url.as_str();
        let response = self.send_json_with_retry(url, body).await?;

        let status = response.status();
        crate::client::record_provider_response(self.api_provider, status.as_u16());
        if !status.is_success() {
            let raw_error_text = bounded_error_text(response, ERROR_BODY_MAX_BYTES).await;
            let error_text = sanitize_http_error_body(
                Some(self.api_provider.display_name()),
                status.as_u16(),
                &raw_error_text,
            );
            anyhow::bail!(
                "Failed to call {} Chat Completions API: HTTP {status}: {error_text}",
                self.api_provider.display_name()
            );
        }

        let response_text = response
            .text()
            .await
            .context("Failed to read Chat API response body")?;
        let value: Value =
            serde_json::from_str(&response_text).context("Failed to parse Chat API JSON")?;
        let parsed = parse_chat_message_for_route_with_owners(
            &value,
            self.api_provider,
            &self.base_url,
            (self.api_provider == ApiProvider::Moonshot).then_some(&response_tool_owners),
        )?;
        if let Some(key) = response_cache_key {
            crate::llm_response_cache::response_cache().put(key, parsed.clone());
        }
        Ok(parsed)
    }
}

impl DeepSeekClient {
    async fn open_chat_stream_response(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<(reqwest::Response, Duration)> {
        let open_req = super::stream_entry::StreamOpenRequest::new(
            stream_open_timeout(),
            self.stream_idle_timeout,
        );
        let idle_timeout = open_req.idle_timeout;
        let response = super::stream_entry::open_sse_response(&open_req, |policy| async move {
            let client = super::stream_entry::client_for_policy(
                &self.http_client,
                self.http1_fallback_client(),
                policy,
            );
            self.open_stream_json_with_retry(client, url, body, policy)
                .await
        })
        .await?;
        Ok((response, idle_timeout))
    }

    pub(super) async fn handle_chat_completion_stream(
        &self,
        prepared: super::PreparedOutboundRequest,
    ) -> Result<StreamEventBox> {
        let response_tool_owners = if self.api_provider == ApiProvider::Moonshot {
            moonshot_response_tool_owners(&prepared.body, &prepared.moonshot_mint_owners)?
        } else {
            std::collections::HashMap::new()
        };
        // Try true SSE streaming via chat completions (widely supported).
        // Body and endpoint both come from the shared prepared-request seam,
        // so a preview or a non-stream call can never diverge from the
        // streamed request.
        let super::PreparedOutboundRequest {
            body,
            wire_model: model,
            replay_input_tokens,
            endpoint,
            ..
        } = prepared;
        let url = endpoint.url;

        let (response, stream_idle_timeout) = self.open_chat_stream_response(&url, &body).await?;

        let status = response.status();
        crate::client::record_provider_response(self.api_provider, status.as_u16());
        if !status.is_success() {
            let raw_error_text = bounded_error_text(response, ERROR_BODY_MAX_BYTES).await;
            let error_text = sanitize_http_error_body(
                Some(self.api_provider.display_name()),
                status.as_u16(),
                &raw_error_text,
            );
            // If DeepSeek rejected for missing reasoning_content despite the
            // sanitizer, dump the offending indices so we can diagnose where
            // they came from on the next failure.
            if error_text.contains("reasoning_content") {
                log_thinking_mode_violations(&body);
            }
            anyhow::bail!("SSE stream request failed: HTTP {status}: {error_text}");
        }

        let api_provider = self.api_provider;
        let base_url = self.base_url.clone();

        // Capture transport-shape headers before we consume `response` into
        // `bytes_stream()`. They are surfaced in the decode-error log path so
        // we can tell HTTP/2 RST_STREAM from chunked-encoding corruption from
        // gzip-compressor failure when investigating #103.
        let response_headers = format_stream_headers(response.headers());
        let byte_stream = response.bytes_stream();
        let configured_reasoning_stream_style = self.reasoning_stream_style.clone();

        let stream = async_stream::stream! {
            use futures_util::StreamExt;

            // Emit a synthetic MessageStart
            yield Ok(StreamEvent::MessageStart {
                message: MessageResponse {
                    malformed_tool_arguments: None,
                    id: String::new(),
                    r#type: "message".to_string(),
                    role: "assistant".to_string(),
                    content: Vec::new(),
                    model: model.clone(),
                    stop_reason: None,
                    stop_sequence: None,
                    container: None,
                    usage: Usage {
                        input_tokens: 0,
                        output_tokens: 0,
                        ..Usage::default()
                    },
                },
            });

            let mut line_buf = String::new();
            let mut byte_buf = acquire_stream_buffer();
            let mut content_index: u32 = 0;
            let mut text_started = false;
            let mut thinking_started = false;
            let mut tool_indices: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
            let mut reasoning_detail_buffers: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
            // OpenRouter structured `reasoning_details` round-trip: the raw
            // entries must be stored verbatim and replayed unmodified (see
            // ReasoningDetailsBuffer). Other providers never capture.
            let mut reasoning_details_buffer = ReasoningDetailsBuffer::default();
            let capture_reasoning_details = api_provider == ApiProvider::Openrouter;
            let mut inline_reasoning_tags = InlineReasoningTagState::default();
            // Moonshot INBOUND resilience counter: response tool calls naming
            // tools this request did not offer pass through with their
            // CANONICAL decode (raw only for a non-canonical spelling — the
            // round-10 owner-miss rule) and dispatch reports the standard
            // per-tool unknown-tool errors; the count feeds ONE bounded warn
            // at terminal handling instead of a per-chunk warn. Zero on
            // every other provider.
            let mut moonshot_unowned_response_tools: usize = 0;
            let reasoning_stream_style = reasoning_stream_style_for_route(
                api_provider,
                &base_url,
                &model,
                configured_reasoning_stream_style.as_deref(),
            );

            let mut byte_stream = std::pin::pin!(byte_stream);
            let idle = stream_idle_timeout;

            // Telemetry for #103 stream-decode diagnostics: bytes received
            // since the start of this stream and last successful event time.
            // Surfaces in the error log when reqwest yields a chunk error so
            // we can tell HTTP/2 RST_STREAM from chunk-decode-failure from
            // gzip-corruption when investigating a flaky session.
            let stream_start = std::time::Instant::now();
            let mut last_event_at = std::time::Instant::now();
            let mut bytes_received: usize = 0;
            // Set when a `[DONE]` sentinel was seen, so the post-loop flush does
            // not re-process trailing post-DONE bytes.
            let mut saw_done = false;
            // A number of OpenAI-compatible providers omit `[DONE]` but send a
            // terminal `finish_reason`. Either is valid terminal proof. A raw
            // HTTP EOF with neither is not: treating that as MessageStop turns
            // a truncated provider response into a successful empty turn.
            let mut saw_finish_reason = false;
            // Once an error has been emitted, do not follow it with a synthetic
            // MessageStop (or a second, less-specific premature-EOF error).
            let mut stream_failed = false;
            // Set when a complete line or unterminated flush failed UTF-8.
            // Skip further data-frame parsing so U+FFFD cannot enter the transcript.
            let mut decode_failed = false;

            'stream: loop {
                let chunk_result = match tokio_timeout(idle, byte_stream.next()).await {
                    Ok(Some(result)) => result,
                    Ok(None) => break, // Stream ended normally
                    Err(_elapsed) => {
                        stream_failed = true;
                        yield Err(anyhow::anyhow!(stream_idle_timeout_message(
                            idle,
                            bytes_received,
                            stream_start.elapsed(),
                            last_event_at.elapsed(),
                        )));
                        break;
                    }
                };
                let chunk = match chunk_result {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        stream_failed = true;
                        // Walk the error source chain so reqwest's underlying
                        // hyper / h2 / io error is visible — without this the
                        // outer "error decoding response body" message tells
                        // us nothing about WHY the stream died.
                        let mut error_chain = format!("{e}");
                        let mut current: Option<&(dyn std::error::Error + 'static)> =
                            std::error::Error::source(&e);
                        while let Some(source) = current {
                            error_chain.push_str(&format!(" -> {source}"));
                            current = std::error::Error::source(source);
                        }
                        crate::logging::warn(format!(
                            "Stream read error: {error_chain} \
                             (elapsed: {}ms, bytes_received: {}, ms_since_last_event: {}, headers: {})",
                            stream_start.elapsed().as_millis(),
                            bytes_received,
                            last_event_at.elapsed().as_millis(),
                            response_headers,
                        ));
                        yield Err(anyhow::anyhow!("Stream read error: {e}"));
                        break;
                    }
                };

                bytes_received = bytes_received.saturating_add(chunk.len());
                last_event_at = std::time::Instant::now();
                byte_buf.extend_from_slice(&chunk);

                // Guard against unbounded buffer growth (e.g., malformed stream without newlines)
                const MAX_SSE_BUF: usize = 10 * 1024 * 1024; // 10 MB
                if byte_buf.len() > MAX_SSE_BUF {
                    stream_failed = true;
                    yield Err(anyhow::anyhow!("SSE buffer exceeded {MAX_SSE_BUF} bytes — aborting stream"));
                    break;
                }

                if byte_buf.len() > SSE_BACKPRESSURE_HIGH_WATERMARK {
                    tokio::time::sleep(Duration::from_millis(SSE_BACKPRESSURE_SLEEP_MS)).await;
                }

                // Process complete SSE lines from the buffer. Decode only after
                // a `\n` so an HTTP/2 DATA split mid-character cannot become
                // U+FFFD; genuine invalid bytes fail closed.
                let mut lines_processed = 0usize;
                loop {
                    let line = match take_sse_line(&mut byte_buf) {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(err) => {
                            decode_failed = true;
                            stream_failed = true;
                            yield Err(anyhow::anyhow!("{err}"));
                            break 'stream;
                        }
                    };

                    if line.is_empty() {
                        // Empty line = event boundary, process accumulated data
                        if !line_buf.is_empty() {
                            let data = std::mem::take(&mut line_buf);
                            match parse_sse_data_frame_counted(
                                &data,
                                &mut content_index,
                                &mut text_started,
                                &mut thinking_started,
                                &mut tool_indices,
                                &mut reasoning_detail_buffers,
                                &mut reasoning_details_buffer,
                                capture_reasoning_details,
                                &mut inline_reasoning_tags,
                                reasoning_stream_style,
                                (api_provider == ApiProvider::Moonshot).then_some(&response_tool_owners),
                                &mut moonshot_unowned_response_tools,
                            ) {
                                SseDataFrame::Done => {
                                    saw_done = true;
                                    break 'stream;
                                }
                                SseDataFrame::Events(events) => {
                                    for mut event in events {
                                        saw_finish_reason |= matches!(
                                            &event,
                                            StreamEvent::MessageDelta { delta, .. }
                                                if delta.stop_reason.as_deref().is_some_and(|reason| !reason.trim().is_empty())
                                        );
                                        // Stamp the client-side replay-token estimate
                                        // onto the final usage so the UI can surface
                                        // it (#30). We compute it pre-request and
                                        // overlay it on the server-reported usage at
                                        // stream completion.
                                        if let Some(tokens) = replay_input_tokens
                                            && let StreamEvent::MessageDelta {
                                                usage: Some(usage),
                                                ..
                                            } = &mut event
                                        {
                                            usage.reasoning_replay_tokens = Some(tokens);
                                        }
                                        yield Ok(event);
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    if let Some(data) = extract_sse_data_value(&line) {
                        // The SSE spec joins multiple `data:` fields within one
                        // event with '\n'; concatenating with no separator would
                        // yield `{…}{…}` and fail JSON parsing, silently dropping
                        // the frame.
                        if !line_buf.is_empty() {
                            line_buf.push('\n');
                        }
                        line_buf.push_str(data);
                    }
                    // Ignore other SSE fields (event:, id:, retry:)

                    lines_processed = lines_processed.saturating_add(1);
                    if lines_processed >= SSE_MAX_LINES_PER_CHUNK {
                        // Backpressure relief: hand the executor a turn so a
                        // slow consumer is not starved. Keep draining after
                        // that — leaving complete lines buffered would strand
                        // them, because the outer loop only resumes draining
                        // once ANOTHER chunk arrives and the end-of-stream
                        // flush treats the whole remainder as a single
                        // unterminated line.
                        lines_processed = 0;
                        tokio::task::yield_now().await;
                    }
                }
            }

            // Flush a final SSE frame that arrived without a terminating blank
            // line (the stream closed straight after the last `data:` line, or
            // that line lacked a trailing newline). Without this the final delta
            // — last tokens, finish_reason, and usage — is silently dropped.
            // Skipped after `[DONE]`, whose frame was already processed, after
            // a fail-closed UTF-8 error, and after a transport failure: a
            // failed stream has already surfaced its `Err` item, and parsing
            // buffered tail frames after it would yield terminal events (a
            // stop reason, new blocks) past the failure the engine saved
            // (round-6 review).
            if !saw_done && !decode_failed && !stream_failed {
                match flush_sse_line(&mut byte_buf) {
                    Ok(Some(line)) => {
                        if let Some(data) = extract_sse_data_value(&line) {
                            if !line_buf.is_empty() {
                                line_buf.push('\n');
                            }
                            line_buf.push_str(data);
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        decode_failed = true;
                        stream_failed = true;
                        yield Err(anyhow::anyhow!("{err}"));
                    }
                }
                if !decode_failed && !line_buf.is_empty() {
                    let data = std::mem::take(&mut line_buf);
                    match parse_sse_data_frame_counted(
                        &data,
                        &mut content_index,
                        &mut text_started,
                        &mut thinking_started,
                        &mut tool_indices,
                        &mut reasoning_detail_buffers,
                        &mut reasoning_details_buffer,
                        capture_reasoning_details,
                        &mut inline_reasoning_tags,
                        reasoning_stream_style,
                        (api_provider == ApiProvider::Moonshot).then_some(&response_tool_owners),
                        &mut moonshot_unowned_response_tools,
                    ) {
                        SseDataFrame::Done => saw_done = true,
                        SseDataFrame::Events(events) => {
                            for mut event in events {
                                saw_finish_reason |= matches!(
                                    &event,
                                    StreamEvent::MessageDelta { delta, .. }
                                        if delta.stop_reason.as_deref().is_some_and(|reason| !reason.trim().is_empty())
                                );
                                if let Some(tokens) = replay_input_tokens
                                    && let StreamEvent::MessageDelta {
                                        usage: Some(usage), ..
                                    } = &mut event
                                {
                                    usage.reasoning_replay_tokens = Some(tokens);
                                }
                                yield Ok(event);
                            }
                        }
                    }
                }
            }

            // ONE bounded per-stream diagnostic for Moonshot INBOUND
            // pass-throughs (contract-violating model output): the calls above
            // already reached dispatch with their canonical identity (raw
            // only for a non-canonical spelling), so this only explains the
            // unknown-tool errors the turn will carry.
            if moonshot_unowned_response_tools > 0 {
                crate::logging::warn(format!(
                    "Moonshot stream contains {} tool call(s) naming tools this request did not offer; the block is carried with its canonical identity so dispatch resolves each like any other response name (an unresolved name reports the standard unknown-tool error)",
                    moonshot_unowned_response_tools
                ));
            }

            // Close any open blocks — content_index points to the
            // currently active open block (it is only incremented
            // *after* a block is closed, not when opened). The text/thinking
            // stop goes first, in the same order as the `finish_reason`
            // handler below: the engine routes a text/thinking stop through
            // one "current block kind" slot, so with trailing text after a
            // tool call a tool stop emitted first consumed the Text kind and
            // attributed the completion to the tool's index, leaving the
            // trailing text block incomplete (round-9 review P2-3). Tool
            // stops are routed by index and do not depend on the slot.
            if thinking_started || text_started {
                yield Ok(StreamEvent::ContentBlockStop { index: content_index });
            }
            // Direct [DONE] has no finish_reason to drain tool_indices. Close
            // each open tool exactly once only with terminal proof; a bare EOF
            // must leave it open so the engine cannot execute partial input.
            if !stream_failed && (saw_done || saw_finish_reason) {
                let mut open_tool_indices: Vec<u32> = tool_indices.drain().map(|(_, index)| index).collect();
                open_tool_indices.sort_unstable();
                for tool_block_index in open_tool_indices {
                    yield Ok(StreamEvent::ContentBlockStop { index: tool_block_index });
                }
            }

            release_stream_buffer(byte_buf);
            if !stream_failed && (saw_done || saw_finish_reason) {
                yield Ok(StreamEvent::MessageStop);
            } else if !stream_failed {
                yield Err(anyhow::anyhow!(
                    "Chat Completions stream closed before [DONE] or finish_reason"
                ));
            }
        };

        Ok(Pin::from(Box::new(stream)
            as Box<
                dyn futures_util::Stream<Item = Result<StreamEvent>> + Send,
            >))
    }
}

// === Chat Completions Helpers ===

#[cfg(test)]
pub(super) fn build_chat_messages(
    system: Option<&SystemPrompt>,
    messages: &[Message],
    model: &str,
) -> Vec<Value> {
    build_chat_messages_with_reasoning(
        system,
        messages,
        model,
        should_replay_reasoning_content(model, None),
        false,
    )
}

#[cfg(test)]
pub(super) fn build_chat_messages_for_request(request: &MessageRequest) -> Vec<Value> {
    PromptBuilder::for_request(request).build()
}

#[cfg(test)]
pub(super) fn build_chat_messages_for_request_and_provider(
    request: &MessageRequest,
    provider: ApiProvider,
) -> Vec<Value> {
    build_chat_messages_for_request_and_provider_and_route(request, provider, "")
}

/// Build a wire prompt for one fully resolved provider route.
///
/// Most provider behavior is keyed only by the provider kind and model. Kimi
/// Code K3 is deliberately narrower: the bare `k3` model owns reasoning
/// replay only on its official membership-plan endpoint, so callers that have
/// a concrete base URL must retain it through prompt construction.
pub(super) fn build_chat_messages_for_request_and_provider_and_route(
    request: &MessageRequest,
    provider: ApiProvider,
    base_url: &str,
) -> Vec<Value> {
    PromptBuilder::for_request(request).build_for_provider_and_route(provider, base_url)
}

pub(crate) fn inspect_prompt_for_request(request: &MessageRequest) -> PromptInspection {
    PromptBuilder::for_request(request).inspect()
}

pub(crate) fn build_cache_warmup_request(request: &MessageRequest) -> MessageRequest {
    PromptBuilder::for_request(request).build_cache_warmup_request()
}

struct PromptBuilder<'a> {
    system: Option<&'a SystemPrompt>,
    messages: &'a [Message],
    tools: Option<&'a [Tool]>,
    model: &'a str,
    reasoning_effort: Option<&'a str>,
}

impl<'a> PromptBuilder<'a> {
    fn for_request(request: &'a MessageRequest) -> Self {
        Self {
            system: request.system.as_ref(),
            messages: &request.messages,
            tools: request.tools.as_deref(),
            model: &request.model,
            reasoning_effort: request.reasoning_effort.as_deref(),
        }
    }

    #[cfg(test)]
    fn build(self) -> Vec<Value> {
        build_chat_messages_with_reasoning(
            self.system,
            self.messages,
            self.model,
            should_replay_reasoning_content(self.model, self.reasoning_effort),
            false,
        )
    }

    fn build_for_provider_and_route(self, provider: ApiProvider, base_url: &str) -> Vec<Value> {
        let mut messages = build_chat_messages_with_reasoning(
            self.system,
            self.messages,
            self.model,
            should_replay_reasoning_content_for_provider_on_route(
                provider,
                base_url,
                self.model,
                self.reasoning_effort,
            ),
            false,
        );
        dump_system_prompt_if_requested(&messages);
        if provider == ApiProvider::Openrouter {
            // The details array is the carrier OpenRouter round-trips
            // ("the entire sequence of consecutive reasoning blocks must
            // match the outputs generated by the model"); a parallel
            // `reasoning_content` field would present the same reasoning
            // twice in unknown precedence.
            suppress_reasoning_content_where_details_replay(&mut messages);
        } else {
            // Captured details are OpenRouter-owned continuity. No other
            // dialect may see the field, even when a session built on
            // OpenRouter is replayed against a direct provider route.
            strip_openrouter_reasoning_details(&mut messages);
        }
        if provider == ApiProvider::Arcee {
            apply_arcee_waf_safe_message_encoding(&mut messages);
        }
        if minimax_route_mirrors_reasoning_details(provider, base_url) {
            mirror_minimax_reasoning_details_for_messages(&mut messages);
        }
        if is_exact_mistral_chat_route(provider, base_url) {
            reshape_mistral_messages_for_reasoning_replay(&mut messages);
        }
        if !is_exact_google_chat_route(provider, base_url) {
            strip_google_tool_call_extra_content(&mut messages);
        }
        messages
    }

    fn inspect(self) -> PromptInspection {
        let messages = build_chat_messages_with_reasoning(
            self.system,
            self.messages,
            self.model,
            should_replay_reasoning_content(self.model, self.reasoning_effort),
            true,
        );
        inspect_wire_request(self.tools, &messages)
    }

    fn build_cache_warmup_request(self) -> MessageRequest {
        let system = stable_system_prompt(self.system);
        let mut messages = stable_history_messages(self.messages);
        let tools = self
            .tools
            .filter(|tools| !tools.is_empty())
            .map(<[Tool]>::to_vec);
        let tool_choice = tools.as_ref().map(|_| json!("none"));
        messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: CACHE_WARMUP_USER_TAIL.to_string(),
                cache_control: None,
            }],
        });

        MessageRequest {
            model: self.model.to_string(),
            messages,
            max_tokens: CACHE_WARMUP_MAX_TOKENS,
            system,
            tools,
            tool_choice,
            metadata: None,
            thinking: None,
            // Warmup has an intentionally tiny answer contract ("OK"). Do not
            // let hidden reasoning consume that allowance before the cacheable
            // prefix is accepted by the provider. On the always-thinking
            // K3/K3.1 families the route normalizers legitimately map this
            // `off` to their floor thinking state (`enabled`/`low`), so the
            // tiny-answer invariant cannot hold there; the warmup only
            // consumes `usage`, and the prefix — not the 8-token tail — is
            // what those requests exist to prime (round-16 review).
            reasoning_effort: Some("off".to_string()),
            stream: None,
            temperature: None,
            top_p: None,
        }
    }
}

const SYSTEM_PROMPT_DUMP_ENV: &str = "CODEWHALE_DUMP_SYSTEM_PROMPT";
const SYSTEM_PROMPT_DUMP_BEGIN: &str = "<<<CODEWHALE_SYSTEM_PROMPT_BEGIN>>>";
const SYSTEM_PROMPT_DUMP_END: &str = "<<<CODEWHALE_SYSTEM_PROMPT_END>>>";
const ARCEE_WAF_TEXT_SPLIT_TRIGGERS: &[(&str, &str, &str)] = &[("python -c", "python ", "-c")];

fn dump_system_prompt_if_requested(messages: &[Value]) {
    let Ok(flag) = std::env::var(SYSTEM_PROMPT_DUMP_ENV) else {
        return;
    };
    if !matches!(flag.trim(), "1" | "true" | "TRUE" | "yes" | "YES") {
        return;
    }
    let Some(prompt) = messages.iter().find_map(system_message_text) else {
        return;
    };
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{SYSTEM_PROMPT_DUMP_BEGIN}");
    let _ = writeln!(stderr, "{prompt}");
    let _ = writeln!(stderr, "{SYSTEM_PROMPT_DUMP_END}");
}

fn system_message_text(message: &Value) -> Option<String> {
    if message.get("role").and_then(Value::as_str) != Some("system") {
        return None;
    }
    match message.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let text = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn apply_arcee_waf_safe_message_encoding(messages: &mut [Value]) {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("system") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        let Some(parts) = arcee_waf_safe_text_parts(content) else {
            continue;
        };
        message["content"] = json!(parts);
    }
}

fn arcee_waf_safe_text_parts(content: &str) -> Option<Vec<Value>> {
    let mut parts = Vec::new();
    let mut cursor = 0usize;
    let mut split_any = false;

    while cursor < content.len() {
        let Some((trigger_start, trigger, left, right)) = next_arcee_waf_trigger(content, cursor)
        else {
            push_text_part(&mut parts, &content[cursor..]);
            break;
        };

        push_text_part(&mut parts, &content[cursor..trigger_start]);
        push_text_part(&mut parts, left);
        push_text_part(&mut parts, right);
        cursor = trigger_start + trigger.len();
        split_any = true;
    }

    split_any.then_some(parts)
}

fn next_arcee_waf_trigger(content: &str, cursor: usize) -> Option<(usize, &str, &str, &str)> {
    ARCEE_WAF_TEXT_SPLIT_TRIGGERS
        .iter()
        .filter_map(|(trigger, left, right)| {
            content[cursor..]
                .find(trigger)
                .map(|offset| (cursor + offset, *trigger, *left, *right))
        })
        .min_by_key(|(start, _, _, _)| *start)
}

fn push_text_part(parts: &mut Vec<Value>, text: &str) {
    if !text.is_empty() {
        parts.push(json!({
            "type": "text",
            "text": text,
        }));
    }
}

pub(crate) const CACHE_WARMUP_USER_TAIL: &str = "请只回复 OK";
pub(crate) const CACHE_WARMUP_MAX_TOKENS: u32 = 8;
/// Wire backstop for tool results (#6508). The engine already fits every
/// result it gives the model to the route's inline budget, and marks any cut
/// with a recovery footer. This pass only catches history that never went
/// through the engine (legacy or restored raw results), so it uses the
/// largest value that budget can take — it never cuts a result the engine
/// kept whole.
fn tool_result_sent_char_budget() -> usize {
    crate::route_budget::route_inline_char_budget(None)
}
/// Characters of an excerpted wire result spent on its labelled header.
const TOOL_RESULT_EXCERPT_FRAME_CHARS: usize = 1_024;
/// Tool results shorter than this stay inline even when repeated. The
/// extra prompt bytes are cheaper than adding an earlier-message reference
/// for tiny command outputs.
const TOOL_RESULT_DEDUP_MIN_CHARS: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PromptInspection {
    pub base_static_prefix_hash: String,
    pub full_request_prefix_hash: String,
    /// Hash of the rendered tool catalog JSON, or empty when no tools were supplied.
    pub tool_catalog_hash: String,
    pub layers: Vec<PromptLayerInspection>,
}

/// Identifies the stable prefix that a cache warmup primes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheWarmupKey {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub static_prefix_hash: String,
    pub tool_catalog_hash: String,
    pub project_pack_hash: String,
    pub skills_hash: String,
}

impl CacheWarmupKey {
    pub(crate) fn from_inspection(
        provider: &str,
        model: &str,
        base_url: &str,
        inspection: &PromptInspection,
    ) -> Self {
        Self {
            provider: provider.to_string(),
            model: model.to_string(),
            base_url: base_url.to_string(),
            static_prefix_hash: inspection.base_static_prefix_hash.clone(),
            tool_catalog_hash: inspection.tool_catalog_hash.clone(),
            project_pack_hash: layer_hash(inspection, "Project context pack"),
            skills_hash: layer_hash(inspection, "Skills"),
        }
    }

    pub(crate) fn hash_short(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let hash = sha256_hex(json.as_bytes());
        hash[..hash.len().min(12)].to_string()
    }
}

fn layer_hash(inspection: &PromptInspection, name: &str) -> String {
    inspection
        .layers
        .iter()
        .find(|layer| layer.name == name)
        .map(|layer| layer.sha256.clone())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PromptLayerInspection {
    pub name: String,
    pub stability: PromptLayerStability,
    pub char_len: usize,
    pub byte_len: usize,
    /// Rough token estimate for quick before/after cache-hit reports.
    pub token_estimate: usize,
    pub sha256: String,
    pub tool_result: Option<ToolResultInspection>,
    pub turn_meta: Option<TurnMetaInspection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolResultInspection {
    pub original_chars: usize,
    pub sent_chars: usize,
    pub truncated: bool,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TurnMetaInspection {
    pub original_chars: usize,
    pub sent_chars: usize,
    pub deduplicated: bool,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PromptLayerStability {
    Static,
    History,
    Dynamic,
}

impl PromptLayerStability {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::History => "history",
            Self::Dynamic => "dynamic",
        }
    }
}

fn inspect_wire_request(tools: Option<&[Tool]>, messages: &[Value]) -> PromptInspection {
    let mut layers = Vec::new();
    let mut base_static_prefix_parts = Vec::new();
    let mut full_request_prefix_parts = Vec::new();
    let mut tool_catalog_hash = String::new();
    let mut start_index = 0;

    if let Some(message) = messages.first() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let content = message_content_for_inspect(message);
        if role == "system" {
            for (name, stability, body) in split_system_layers(&content) {
                if stability == PromptLayerStability::Static {
                    base_static_prefix_parts.push(body.to_string());
                }
                if stability != PromptLayerStability::Dynamic {
                    full_request_prefix_parts.push(body.to_string());
                }
                layers.push(prompt_layer(name, stability, body));
            }
            start_index = 1;
        }
    }

    if let Some(tool_catalog) = tool_catalog_for_inspect(tools) {
        tool_catalog_hash = sha256_hex(tool_catalog.as_bytes());
        base_static_prefix_parts.push(tool_catalog.clone());
        full_request_prefix_parts.push(tool_catalog.clone());
        layers.push(prompt_layer(
            "Tool catalog".to_string(),
            PromptLayerStability::Static,
            &tool_catalog,
        ));
    }

    for (index, message) in messages.iter().enumerate().skip(start_index) {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let content = message_content_for_inspect(message);
        let is_last = index + 1 == messages.len();
        let stability = if (is_last && role == "user") || role == "tool" {
            PromptLayerStability::Dynamic
        } else {
            PromptLayerStability::History
        };
        let name = if is_last && role == "user" {
            "User task".to_string()
        } else {
            format!("Message #{index} {role}")
        };
        if stability != PromptLayerStability::Dynamic {
            full_request_prefix_parts.push(content.clone());
        }
        let mut layer = prompt_layer(name, stability, &content);
        layer.tool_result = tool_result_inspection_for_message(message);
        layer.turn_meta = turn_meta_inspection_for_message(message);
        layers.push(layer);
    }

    let base_static_prefix = base_static_prefix_parts.join("\n");
    let full_request_prefix = full_request_prefix_parts.join("\n");

    PromptInspection {
        base_static_prefix_hash: sha256_hex(base_static_prefix.as_bytes()),
        full_request_prefix_hash: sha256_hex(full_request_prefix.as_bytes()),
        tool_catalog_hash,
        layers,
    }
}

fn tool_catalog_for_inspect(tools: Option<&[Tool]>) -> Option<String> {
    let tools = tools.filter(|tools| !tools.is_empty())?;
    serde_json::to_string(&tools.iter().map(tool_to_chat).collect::<Vec<_>>()).ok()
}

fn message_content_for_inspect(message: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(content) = message.get("content").and_then(Value::as_str)
        && !content.is_empty()
    {
        parts.push(content.to_string());
    }
    if let Some(content) = message.get("content").and_then(Value::as_array) {
        for part in content {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        parts.push(text.to_string());
                    }
                }
                Some("image_url") => {
                    let url = part
                        .get("image_url")
                        .and_then(|image_url| image_url.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    parts.push(format!(
                        "[image_url:{}]",
                        summarize_image_url_for_inspect(url)
                    ));
                }
                _ => {}
            }
        }
    }
    if let Some(reasoning) = message.get("reasoning_content").and_then(Value::as_str)
        && !reasoning.is_empty()
    {
        parts.push(reasoning.to_string());
    }
    if let Some(tool_calls) = message.get("tool_calls") {
        parts.push(tool_calls.to_string());
    }
    parts.join("\n")
}

fn summarize_image_url_for_inspect(url: &str) -> String {
    let Some((prefix, encoded)) = url.split_once(";base64,") else {
        return first_chars(url, 96);
    };
    format!("{prefix};base64,<{} chars>", encoded.len())
}

fn tool_result_inspection_for_message(message: &Value) -> Option<ToolResultInspection> {
    if message.get("role").and_then(Value::as_str) != Some("tool") {
        return None;
    }
    let budget = message.get("_tool_result_budget")?;
    Some(ToolResultInspection {
        original_chars: budget
            .get("original_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())?,
        sent_chars: budget
            .get("sent_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())?,
        truncated: budget
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        deduplicated: budget
            .get("deduplicated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn turn_meta_inspection_for_message(message: &Value) -> Option<TurnMetaInspection> {
    let budget = message.get("_turn_meta_budget")?;
    Some(TurnMetaInspection {
        original_chars: budget
            .get("original_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())?,
        sent_chars: budget
            .get("sent_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())?,
        deduplicated: budget
            .get("deduplicated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sha256: budget
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::to_string)?,
    })
}

fn split_system_layers(content: &str) -> Vec<(String, PromptLayerStability, &str)> {
    let markers = [
        ("Project context", "<project_instructions"),
        ("Project context pack", "## Project Context Pack"),
        ("Environment", "## Environment"),
        ("Configured instructions", "<instructions "),
        ("User memory", "## User Memory"),
        ("Current session goal", "## Current Session Goal"),
        ("Skills", "## Skills"),
        ("Core execution", "## Core Execution"),
        ("Compact template", "## Compact"),
        ("Previous session relay", "## Previous Session Relay"),
    ];

    let mut starts: Vec<(usize, &str)> = markers
        .iter()
        .filter_map(|(name, marker)| content.find(marker).map(|idx| (idx, *name)))
        .collect();
    starts.sort_by_key(|(idx, _)| *idx);

    let mut layers = Vec::new();
    let first_marker = starts.first().map_or(content.len(), |(idx, _)| *idx);
    if first_marker > 0 {
        layers.push((
            "Global system prefix".to_string(),
            PromptLayerStability::Static,
            content[..first_marker].trim(),
        ));
    }

    for (i, (start, name)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(content.len(), |(idx, _)| *idx);
        let stability = if *name == "Previous session relay" {
            PromptLayerStability::Dynamic
        } else if is_static_base_layer(name) {
            PromptLayerStability::Static
        } else {
            PromptLayerStability::History
        };
        layers.push(((*name).to_string(), stability, content[*start..end].trim()));
    }

    if layers.is_empty() {
        layers.push((
            "Global system prefix".to_string(),
            PromptLayerStability::Static,
            content.trim(),
        ));
    }
    layers
}

fn is_static_base_layer(name: &str) -> bool {
    matches!(
        name,
        "Global system prefix"
            | "Environment"
            | "Skills"
            | "Project context"
            | "Project context pack"
            | "Core execution"
            | "Compact template"
    )
}

fn stable_system_prompt(system: Option<&SystemPrompt>) -> Option<SystemPrompt> {
    let instructions = system_to_instructions(system.cloned())?;
    let stable = split_system_layers(&instructions)
        .into_iter()
        .filter_map(|(_, stability, body)| {
            (stability == PromptLayerStability::Static).then_some(body)
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if stable.trim().is_empty() {
        None
    } else {
        Some(SystemPrompt::Text(stable))
    }
}

fn stable_history_messages(messages: &[Message]) -> Vec<Message> {
    let mut end = messages.len();
    if messages
        .last()
        .is_some_and(|message| message.role.as_str() == "user")
    {
        end = end.saturating_sub(1);
    }
    messages[..end].to_vec()
}

fn prompt_layer(
    name: String,
    stability: PromptLayerStability,
    content: &str,
) -> PromptLayerInspection {
    let char_len = content.chars().count();
    let token_estimate = if char_len == 0 {
        0
    } else if content.is_ascii() {
        (char_len / 4).max(1)
    } else {
        char_len.max(1)
    };
    PromptLayerInspection {
        name,
        stability,
        char_len,
        byte_len: content.len(),
        token_estimate,
        sha256: sha256_hex(content.as_bytes()),
        tool_result: None,
        turn_meta: None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::hashing::sha256_hex(bytes)
}

#[derive(Clone)]
struct PendingToolCallInfo {
    tool_name: String,
    input: Value,
}

struct SeenToolResult {
    message_label: String,
    original_chars: usize,
}

struct WireToolResult {
    content: String,
    original_chars: usize,
    sent_chars: usize,
    truncated: bool,
    deduplicated: bool,
}

#[derive(Clone)]
struct TurnMetaBudget {
    original_chars: usize,
    sent_chars: usize,
    deduplicated: bool,
    sha256: String,
}

struct LastFullTurnMeta {
    sha256: String,
}

fn render_turn_meta_for_wire(
    text: &str,
    last_full_turn_meta: &mut Option<LastFullTurnMeta>,
) -> (String, TurnMetaBudget) {
    let original_chars = text.chars().count();
    let sha = sha256_hex(text.as_bytes());

    if last_full_turn_meta
        .as_ref()
        .is_some_and(|previous| previous.sha256 == sha)
    {
        // Keep the repeated metadata slot short without surfacing an
        // opaque hash the model cannot resolve.
        let rendered = "<turn_meta_unchanged />".to_string();
        let budget = TurnMetaBudget {
            original_chars,
            sent_chars: rendered.chars().count(),
            deduplicated: true,
            sha256: sha,
        };
        return (rendered, budget);
    }

    *last_full_turn_meta = Some(LastFullTurnMeta {
        sha256: sha.clone(),
    });
    (
        text.to_string(),
        TurnMetaBudget {
            original_chars,
            sent_chars: original_chars,
            deduplicated: false,
            sha256: sha,
        },
    )
}

fn is_turn_meta_text(text: &str) -> bool {
    text.trim_start().starts_with("<turn_meta>")
}

fn turn_meta_budget_json(turn_meta: &TurnMetaBudget) -> Value {
    json!({
        "original_chars": turn_meta.original_chars,
        "sent_chars": turn_meta.sent_chars,
        "deduplicated": turn_meta.deduplicated,
        "sha256": turn_meta.sha256,
    })
}

/// Mutating/write tools whose result body is a *confirmation* (it embeds
/// the unified diff + summary of what was just written), not retrievable
/// reference data. Two identical large `write_file` calls must each keep
/// their full confirmation inline: collapsing the later one to a
/// `<TOOL_RESULT_REF sha="..." />` makes the model lose the write-success
/// context and behave as if the file is missing (issue #1695). Read-style
/// tools (`read_file`, `grep_files`, `exec_shell`, …) may deduplicate medium
/// outputs by pointing at an earlier full message in the same request. They
/// never advertise a process-wide SHA as retrievable: that store cannot prove
/// session ownership.
fn is_mutation_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "write" | "edit" | "write_file" | "edit_file" | "apply_patch"
    )
}

fn compact_tool_result_for_wire(
    tool_name: &str,
    input: &Value,
    content: &str,
    message_label: &str,
    seen_tool_results: &mut HashMap<String, SeenToolResult>,
) -> WireToolResult {
    let original_chars = content.chars().count();
    let sha = sha256_hex(content.as_bytes());

    // Only medium, non-mutation results can point back to a full earlier
    // message in this one request. Oversized results are already excerpts, so
    // a back-reference would falsely imply the exact bytes remain available.
    let sent_budget = tool_result_sent_char_budget();
    let dedup_eligible = (TOOL_RESULT_DEDUP_MIN_CHARS..=sent_budget).contains(&original_chars)
        && !is_mutation_tool(tool_name)
        && !content.contains(crate::tools::truncate::SPILLOVER_RECOVERY_HINT);

    if dedup_eligible && let Some(previous) = seen_tool_results.get(&sha) {
        let content = format!(
            "<TOOL_RESULT_REF sha=\"{sha}\" original_message=\"{label}\" chars=\"{chars}\">\n\
             source: full content appears in {label} earlier in this request\n\
             </TOOL_RESULT_REF>",
            label = previous.message_label,
            chars = previous.original_chars,
        );
        return WireToolResult {
            sent_chars: content.chars().count(),
            content,
            original_chars,
            truncated: false,
            deduplicated: true,
        };
    }

    if dedup_eligible {
        seen_tool_results.insert(
            sha.clone(),
            SeenToolResult {
                message_label: message_label.to_string(),
                original_chars,
            },
        );
    }

    if original_chars <= sent_budget {
        return WireToolResult {
            content: content.to_string(),
            original_chars,
            sent_chars: original_chars,
            truncated: false,
            deduplicated: false,
        };
    }

    // Content already bounded by the adaptive evidence envelope carries its
    // own honest footer: the omitted count, the on-disk artifact path, and a
    // recovery instruction. Truncating it again here would destroy that
    // recovery contract and falsely report that no session-owned artifact
    // was recorded, so pass it through untouched.
    if content.contains(crate::tools::truncate::SPILLOVER_RECOVERY_HINT) {
        return WireToolResult {
            content: content.to_string(),
            original_chars,
            sent_chars: original_chars,
            truncated: false,
            deduplicated: false,
        };
    }

    let excerpt_chars = sent_budget.saturating_sub(TOOL_RESULT_EXCERPT_FRAME_CHARS);
    let head_chars = excerpt_chars * 2 / 3;
    let head = first_chars(content, head_chars);
    let tail = last_chars(content, excerpt_chars - head_chars);
    let kept = head.chars().count() + tail.chars().count();
    let omitted = original_chars.saturating_sub(kept);
    let compacted = format!(
        "[TOOL_RESULT_TRUNCATED]\n\
         tool_name: {tool_name}\n\
         command_or_query: {}\n\
         exit_status: {}\n\
         original_chars: {original_chars}\n\
         sha256: {sha}\n\
         exact_detail: unavailable; no session-owned artifact was recorded\n\
         first_chars:\n\
         {head}\n\n\
         [... truncated {omitted} chars from middle ...]\n\n\
         last_chars:\n\
         {tail}",
        tool_command_or_query(input),
        tool_exit_status(content)
    );

    WireToolResult {
        sent_chars: compacted.chars().count(),
        content: compacted,
        original_chars,
        truncated: true,
        deduplicated: false,
    }
}

fn tool_command_or_query(input: &Value) -> String {
    for key in ["command", "cmd", "query", "q", "pattern", "path", "url"] {
        if let Some(value) = input.get(key) {
            return summarize_for_metadata(value, 500);
        }
    }
    summarize_for_metadata(input, 500)
}

fn tool_exit_status(content: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(content) {
        for key in ["exit_code", "exit_status", "status", "code"] {
            if let Some(value) = value.get(key) {
                return summarize_for_metadata(value, 120);
            }
        }
    }

    for line in content.lines().take(20) {
        let trimmed = line.trim();
        for prefix in ["Exit code:", "exit code:", "Exit status:", "exit status:"] {
            if let Some(value) = trimmed.strip_prefix(prefix) {
                return value.trim().to_string();
            }
        }
    }
    "unknown".to_string()
}

fn summarize_for_metadata(value: &Value, max_chars: usize) -> String {
    let raw = value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string());
    let mut summarized = first_chars(&raw.replace('\n', "\\n"), max_chars);
    if raw.chars().count() > max_chars {
        summarized.push_str("...");
    }
    summarized
}

fn first_chars(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
}

fn last_chars(value: &str, count: usize) -> String {
    let mut chars: Vec<char> = value.chars().rev().take(count).collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn merge_adjacent_user_content(previous: Value, current: Value) -> Value {
    match (previous, current) {
        (Value::String(left), Value::String(right)) => json!(format!("{left}\n\n{right}")),
        (left, right) => {
            let mut parts = Vec::new();
            for content in [left, right] {
                match content {
                    Value::Array(items) => parts.extend(items),
                    Value::String(text) => parts.push(json!({"type": "text", "text": text})),
                    other => parts.push(other),
                }
            }
            Value::Array(parts)
        }
    }
}

/// Merge one projected user wire message into the one before it: the contents
/// fold via [`merge_adjacent_user_content`], and a `_turn_meta_budget` the
/// earlier message lacks is inherited from the later one.
fn merge_user_wire_pair(previous: &mut Value, current: &mut Value) {
    previous["content"] =
        merge_adjacent_user_content(previous["content"].take(), current["content"].take());
    if previous.get("_turn_meta_budget").is_none()
        && let Some(meta) = current.get("_turn_meta_budget")
    {
        previous["_turn_meta_budget"] = meta.clone();
    }
}

/// Per-message tool results → `role: tool` messages, paired with the calls
/// still pending from the assistant message above.
///
/// Results whose `tool_call_id` matches a pending call are emitted against it;
/// media inside a result (`content_blocks`) is set aside in
/// `deferred_tool_result_images` until the whole batch has been emitted. With
/// no pending call left to pair against, every result is dropped with a
/// breadcrumb — a result the provider cannot attach to its call is a 400 on
/// every Chat Completions route.
fn emit_chat_tool_results(
    tool_results: Vec<(String, String, String, Vec<Value>)>,
    pending_tool_calls: &mut HashMap<String, PendingToolCallInfo>,
    seen_tool_results: &mut HashMap<String, SeenToolResult>,
    deferred_tool_result_images: &mut Vec<Value>,
    out: &mut Vec<Value>,
    include_tool_budget_metadata: bool,
) {
    if tool_results.is_empty() {
        return;
    }
    if pending_tool_calls.is_empty() {
        logging::warn("Dropping tool results without matching tool_calls");
        return;
    }
    for (tool_id, content, message_label, content_blocks) in tool_results {
        let Some(tool_info) = pending_tool_calls.remove(&tool_id) else {
            logging::warn(format!(
                "Dropping tool result for unknown tool_call_id: {tool_id}"
            ));
            continue;
        };
        let (images, omitted) =
            crate::image_attach::provider_tool_result_image_refs(Some(&content_blocks));
        let content = crate::image_attach::tool_result_text_with_omission(&content, omitted);
        let wire_result = compact_tool_result_for_wire(
            &tool_info.tool_name,
            &tool_info.input,
            &content,
            &message_label,
            seen_tool_results,
        );
        let mut tool_msg = json!({
            "role": "tool",
            "tool_call_id": tool_id,
            "content": wire_result.content,
        });
        if include_tool_budget_metadata {
            tool_msg["_tool_result_budget"] = json!({
                "original_chars": wire_result.original_chars,
                "sent_chars": wire_result.sent_chars,
                "truncated": wire_result.truncated,
                "deduplicated": wire_result.deduplicated,
            });
        }
        out.push(tool_msg);
        for (mime_type, data) in images {
            deferred_tool_result_images.push(json!({
                "type": "text",
                "text": format!(
                    "Image returned by tool `{}` (call `{tool_id}`):",
                    tool_info.tool_name,
                ),
            }));
            deferred_tool_result_images.push(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{mime_type};base64,{data}")
                },
            }));
        }
    }
    if pending_tool_calls.is_empty() && !deferred_tool_result_images.is_empty() {
        out.push(json!({
            "role": "user",
            "content": std::mem::take(deferred_tool_result_images),
        }));
    }
}

/// Fold the user messages held behind an open tool batch into one wire
/// message, in the order they were held.
///
/// Held content is ordinary user input (the text and image blocks a stored
/// tool-result message carries AFTER its `ToolResult` block): it is never
/// dropped, only placed behind the `role: tool` run it arrived with.
fn fold_held_user_messages(held: &mut Vec<Value>) -> Option<Value> {
    let mut folded: Option<Value> = None;
    for mut message in held.drain(..) {
        folded = Some(match folded {
            None => message,
            Some(mut previous) => {
                merge_user_wire_pair(&mut previous, &mut message);
                previous
            }
        });
    }
    folded
}

fn build_chat_messages_with_reasoning(
    system: Option<&SystemPrompt>,
    messages: &[Message],
    _model: &str,
    include_reasoning: bool,
    include_tool_budget_metadata: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut pending_tool_calls: HashMap<String, PendingToolCallInfo> = HashMap::new();
    // Chat Completions requires every result for one assistant tool-call batch
    // to be contiguous. Keep tool-result media aside until the complete batch
    // has been emitted as `role: tool` messages.
    let mut deferred_tool_result_images = Vec::new();
    // User messages (text/attachments) that a stored tool-result message
    // carries AFTER its results, held until the batch those results belong
    // to has closed; `fold_held_user_messages` folds them for every exit —
    // the dispatch at the bottom of the loop, an interrupting message, or
    // the end of history.
    let mut held_user_messages = Vec::new();
    let mut seen_tool_results: HashMap<String, SeenToolResult> = HashMap::new();
    let mut last_full_turn_meta: Option<LastFullTurnMeta> = None;

    if let Some(instructions) = system_to_instructions(system.cloned())
        && !instructions.trim().is_empty()
    {
        out.push(json!({
            "role": "system",
            "content": instructions,
        }));
    }

    // Compaction persists its summary after the retained round. On strict
    // alternating templates that puts a user message after a tool result
    // (which the template treats as the user's half of the tool exchange).
    // A persisted summary may no longer be the final message once another
    // turn is appended. Move the latest summary that directly follows a tool
    // result ahead of its retained prompt on every request, not just the first
    // request after compaction. Ordinary user text containing the summary
    // header in a chat turn keeps its original position, even when it follows
    // a tool result: only generated checkpoints carry the provenance block.
    // Saved history and assistant/tool call IDs stay untouched.
    let summary_index = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            (index > 0
                && crate::compaction::is_generated_compaction_checkpoint(message)
                && crate::runtime_handoff::carries_tool_result(&messages[index - 1]))
            .then_some(index)
        });
    let summary_target = summary_index
        .and_then(|summary_index| {
            crate::runtime_handoff::compaction_anchor(messages, summary_index)
        })
        .map(crate::runtime_handoff::CompactionAnchor::request_index);
    if summary_index.is_some() && summary_target.is_none() {
        // Degenerate saved history: the summary trails a tool result, yet no
        // retained prompt or assistant message precedes it. It stays where it
        // is (moving it somewhere arbitrary would be guesswork), so the request
        // keeps the shape a strict template rejects. Worth a breadcrumb.
        logging::warn(
            "Compaction summary trails a tool result with no retained prompt or assistant to anchor it",
        );
    }
    let wire_messages = (0..messages.len())
        .filter(|index| Some(*index) != summary_index || summary_target.is_none())
        .flat_map(|index| {
            if Some(index) == summary_target {
                [summary_index, Some(index)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            } else {
                vec![index]
            }
        });

    for message_index in wire_messages {
        let message = &messages[message_index];
        // Which wire channel this message belongs in is decided by the shared
        // placement table, not by an `if` chain local to this adapter.
        let placement = role_placement(&message.role, WireDialect::ChatCompletions);
        let mut text_parts = Vec::new();
        let mut image_parts = Vec::new();
        let mut thinking_parts = Vec::new();
        // Structured OpenRouter continuity captured with this message, if
        // any; emitted verbatim below when reasoning replay is on.
        let mut wire_reasoning_details: Option<Vec<Value>> = None;
        let mut tool_calls = Vec::new();
        let mut tool_call_infos = Vec::new();
        let mut tool_results: Vec<(String, String, String, Vec<Value>)> = Vec::new();
        let mut turn_meta_budget: Option<TurnMetaBudget> = None;

        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. } => {
                    if is_turn_meta_text(text) {
                        let (rendered, budget) =
                            render_turn_meta_for_wire(text, &mut last_full_turn_meta);
                        text_parts.push(rendered);
                        turn_meta_budget = Some(budget);
                    } else {
                        text_parts.push(text.clone());
                    }
                }
                ContentBlock::ImageUrl { image_url } => {
                    image_parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": image_url.url.clone(),
                        },
                    }));
                }
                ContentBlock::Thinking {
                    thinking,
                    reasoning_details,
                    ..
                } => {
                    thinking_parts.push(thinking.clone());
                    if wire_reasoning_details.is_none() {
                        wire_reasoning_details = reasoning_details.clone();
                    }
                }
                ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    caller,
                    thought_signature,
                } => {
                    let args = serde_json::to_string(input).unwrap_or_else(|_| input.to_string());
                    let mut call = json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": to_api_tool_name(name),
                            "arguments": args,
                        }
                    });
                    if let Some(signature) = thought_signature {
                        call["extra_content"]["google"]["thought_signature"] = json!(signature);
                    }
                    if let Some(caller) = caller {
                        call["caller"] = json!({
                            "type": caller.caller_type,
                            "tool_id": caller.tool_id,
                        });
                    }
                    tool_calls.push(call);
                    tool_call_infos.push((
                        id.clone(),
                        PendingToolCallInfo {
                            tool_name: name.clone(),
                            input: input.clone(),
                        },
                    ));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    content_blocks,
                    ..
                } => {
                    let message_label = format!("Message #{message_index}");
                    tool_results.push((
                        tool_use_id.clone(),
                        content.clone(),
                        message_label,
                        content_blocks.clone().unwrap_or_default(),
                    ));
                }
                ContentBlock::ServerToolUse { .. }
                | ContentBlock::ToolSearchToolResult { .. }
                | ContentBlock::CodeExecutionToolResult { .. } => {}
            }
        }

        // Block order decides whether this stored user message feeds the
        // open batch or interrupts it. A `ToolResult` that leads the message
        // with text/attachments after it is the engine's own shape for a tool
        // that handed the model an image (the tool loop appends the
        // `<image path>` triplet to the result's message), so the results go
        // out first and the rest waits behind the `role: tool` run. Text or
        // an image BEFORE the result is an interloper closing the contiguous
        // run: the message is projected as-is below and the batch is
        // downgraded there.
        let content_precedes_first_result = placement == RolePlacement::User
            && message
                .content
                .iter()
                .take_while(|block| !matches!(block, ContentBlock::ToolResult { .. }))
                .any(|block| {
                    matches!(
                        block,
                        ContentBlock::Text { .. } | ContentBlock::ImageUrl { .. }
                    )
                });
        let results_feed_open_batch = placement == RolePlacement::User
            && !content_precedes_first_result
            && tool_results
                .iter()
                .any(|(tool_use_id, ..)| pending_tool_calls.contains_key(tool_use_id));
        if !results_feed_open_batch
            && let Some(held) = fold_held_user_messages(&mut held_user_messages)
        {
            // Nothing will close the batch this content waited for; send it
            // before whatever follows so stored order survives.
            out.push(held);
        }
        let mut tool_results_emitted = false;
        if results_feed_open_batch {
            emit_chat_tool_results(
                std::mem::take(&mut tool_results),
                &mut pending_tool_calls,
                &mut seen_tool_results,
                &mut deferred_tool_result_images,
                &mut out,
                include_tool_budget_metadata,
            );
            tool_results_emitted = true;
        }
        // Whether THIS message put a user/system/developer message on the
        // wire (held content sent above does not count: it closes nothing).
        let mut projected_non_tool_wire = false;
        if placement.is_assistant_channel() {
            let content = if placement == RolePlacement::InterruptedAssistant {
                format!(
                    "{}{}",
                    crate::models::INTERRUPTED_ASSISTANT_CONTEXT_PREFIX,
                    text_parts.join("\n")
                )
            } else {
                text_parts.join("\n")
            };
            let mut reasoning_content = thinking_parts.join("\n");
            let has_text = !content.trim().is_empty();
            let has_tool_calls = !tool_calls.is_empty();
            // Structured OpenRouter details replay only when this route
            // replays reasoning at all; every other route never sees the
            // field (route post-processing strips it as defense in depth).
            let wire_reasoning_details = if include_reasoning {
                wire_reasoning_details
            } else {
                None
            };
            // Reasoning replay must be a function of the stored message ONLY,
            // never of later history. DeepSeek's prefix cache hashes the raw
            // bytes of every message; flipping `reasoning_content` on/off
            // depending on whether a follow-up user turn exists rewrites a
            // historical message between turns and busts the cache from that
            // point onwards. Always emit `reasoning_content` when the model
            // requires replay AND the stored message carries thinking text.
            // Tool-call messages with empty thinking still need a placeholder
            // (DeepSeek 400s without it), but text-only assistant messages
            // simply omit the field when there's nothing to replay.
            let mut has_reasoning = include_reasoning && !reasoning_content.trim().is_empty();
            if include_reasoning
                && has_tool_calls
                && !has_reasoning
                && wire_reasoning_details.is_none()
            {
                logging::warn(
                    "Substituting placeholder reasoning_content for a tool-call assistant message on a reasoning-replay route",
                );
                reasoning_content = String::from(REASONING_REPLAY_PLACEHOLDER);
                has_reasoning = true;
            }

            // DeepSeek rejects assistant messages where both `content` and
            // `tool_calls` are missing/null. Skip such entries even if they
            // carry reasoning-only metadata unless we can send a non-null
            // placeholder content field.
            if !has_text && !has_tool_calls && !has_reasoning && wire_reasoning_details.is_none() {
                pending_tool_calls.clear();
                deferred_tool_result_images.clear();
                continue;
            }

            let mut msg = json!({
                "role": "assistant",
                "content": if has_text {
                    json!(content)
                } else if has_reasoning || wire_reasoning_details.is_some() {
                    json!("")
                } else {
                    Value::Null
                },
            });
            if has_reasoning {
                msg["reasoning_content"] = json!(reasoning_content);
            }
            if let Some(details) = wire_reasoning_details {
                msg["reasoning_details"] = Value::Array(details);
            }
            if has_tool_calls {
                msg["tool_calls"] = json!(tool_calls);
                let expected_tool_result_count = tool_call_infos.len();
                pending_tool_calls = tool_call_infos.into_iter().collect();
                deferred_tool_result_images.clear();
                if pending_tool_calls.len() != expected_tool_result_count {
                    logging::warn(
                        "Rejecting assistant tool-call batch with duplicate tool_call IDs",
                    );
                    pending_tool_calls.clear();
                }
            } else {
                pending_tool_calls.clear();
                deferred_tool_result_images.clear();
            }
            out.push(msg);
        } else if matches!(placement, RolePlacement::System | RolePlacement::Developer) {
            let content = text_parts.join("\n");
            if !content.trim().is_empty() {
                let mut msg = json!({
                    "role": if placement == RolePlacement::Developer {
                        "developer"
                    } else {
                        "system"
                    },
                    "content": content,
                });
                if include_tool_budget_metadata && let Some(turn_meta) = &turn_meta_budget {
                    msg["_turn_meta_budget"] = turn_meta_budget_json(turn_meta);
                }
                out.push(msg);
                projected_non_tool_wire = true;
            }
        } else if placement == RolePlacement::User {
            let content = text_parts.join("\n");
            let has_text = !content.trim().is_empty();
            let has_images = !image_parts.is_empty();
            if has_text || has_images {
                let wire_content = if has_images {
                    let mut parts = Vec::new();
                    if has_text {
                        parts.push(json!({
                            "type": "text",
                            "text": content,
                        }));
                    }
                    parts.extend(image_parts);
                    json!(parts)
                } else {
                    json!(content)
                };
                let mut msg = json!({
                    "role": "user",
                    "content": wire_content,
                });
                if include_tool_budget_metadata && let Some(turn_meta) = &turn_meta_budget {
                    msg["_turn_meta_budget"] = turn_meta_budget_json(turn_meta);
                }
                if results_feed_open_batch {
                    // This message's `role: tool` run is already on the wire;
                    // the rest of it follows once the batch has closed.
                    held_user_messages.push(msg);
                } else if (Some(message_index) == summary_target
                    || crate::runtime_handoff::is_agent_topology_checkpoint(message)
                    || crate::runtime_handoff::is_restored_agent_topology_checkpoint(message))
                    && let Some(previous) = out.last_mut()
                    && previous.get("role").and_then(Value::as_str) == Some("user")
                {
                    // Merge only this retained prompt with its moved summary,
                    // or an adjacent topology checkpoint, including its
                    // restored form. Other user turns keep their boundaries.
                    merge_user_wire_pair(previous, &mut msg);
                } else {
                    out.push(msg);
                    projected_non_tool_wire = true;
                }
            }
        }

        // A user/system/developer wire message closes the contiguous run that
        // must follow an assistant tool-call message. If the same stored
        // message also carries a tool result (text before the result — the
        // interloper shape), reject it here instead of briefly accepting the
        // result and letting any synthesized media escape after the safety
        // pass strips the malformed batch.
        if projected_non_tool_wire
            && !placement.is_assistant_channel()
            && !pending_tool_calls.is_empty()
        {
            logging::warn("Dropping tool-call batch interrupted by non-tool content");
            pending_tool_calls.clear();
            deferred_tool_result_images.clear();
        }

        if tool_results_emitted {
            // Content held behind the run (earlier messages' and this
            // message's) goes out once nothing of the batch is still open.
            if pending_tool_calls.is_empty()
                && let Some(held) = fold_held_user_messages(&mut held_user_messages)
            {
                out.push(held);
            }
        } else if !tool_results.is_empty() {
            // These results were not fed into an open batch: pair them
            // against whatever calls are still pending and drop the rest
            // with a breadcrumb.
            emit_chat_tool_results(
                tool_results,
                &mut pending_tool_calls,
                &mut seen_tool_results,
                &mut deferred_tool_result_images,
                &mut out,
                include_tool_budget_metadata,
            );
        } else if !placement.is_assistant_channel() {
            pending_tool_calls.clear();
            deferred_tool_result_images.clear();
        }
    }

    // A batch left open by the end of the history never closes: content that
    // waited behind it is still ordinary user input and must not vanish with
    // it (the safety pass below only retracts the calls and their results).
    if let Some(held) = fold_held_user_messages(&mut held_user_messages) {
        out.push(held);
    }

    // Safety net: after compaction, an assistant message may have tool_calls
    // whose results were summarized away. The API rejects these, so strip
    // the tool_calls (downgrading to a plain assistant message) and remove
    // the now-orphaned tool result messages.
    let mut i = 0;
    while i < out.len() {
        let is_assistant_with_tools = out[i].get("role").and_then(Value::as_str)
            == Some("assistant")
            && out[i].get("tool_calls").is_some();

        if is_assistant_with_tools {
            let expected_ids: Vec<String> = out[i]
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|calls| {
                    calls
                        .iter()
                        .filter_map(|c| c.get("id").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            // Collect tool result IDs immediately following this assistant message.
            let mut found_ids = Vec::new();
            let mut tool_result_end = i + 1;
            while tool_result_end < out.len() {
                if out[tool_result_end].get("role").and_then(Value::as_str) == Some("tool") {
                    if let Some(id) = out[tool_result_end]
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                    {
                        found_ids.push(id.to_string());
                    }
                    tool_result_end += 1;
                } else {
                    break;
                }
            }

            // Chat Completions accepts only the immediately contiguous tool
            // run after its assistant tool-call message. Do not accept a
            // later tool result after user/system content has intervened.
            let results_match = expected_ids.len() == found_ids.len()
                && expected_ids.iter().all(|id| found_ids.contains(id));
            if !results_match {
                let missing: Vec<_> = expected_ids
                    .iter()
                    .filter(|id| !found_ids.contains(*id))
                    .collect();
                logging::warn(format!(
                    "Stripping orphaned tool_calls from assistant message \
                     (expected {} tool results, found {}, missing: {:?})",
                    expected_ids.len(),
                    found_ids.len(),
                    missing
                ));
                if let Some(obj) = out[i].as_object_mut() {
                    obj.remove("tool_calls");
                }
                // If tool_calls were the only assistant content, remove the now-invalid
                // assistant message entirely (DeepSeek requires content or tool_calls).
                let assistant_content_empty = out[i]
                    .get("content")
                    .is_none_or(|v| v.is_null() || v.as_str().is_some_and(str::is_empty));
                if assistant_content_empty {
                    // Remove orphaned tool results tied to this stripped assistant call set.
                    let mut j = out.len();
                    while j > i + 1 {
                        j -= 1;
                        if out[j].get("role").and_then(Value::as_str) == Some("tool")
                            && let Some(id) = out[j].get("tool_call_id").and_then(Value::as_str)
                            && expected_ids.iter().any(|expected| expected == id)
                        {
                            out.remove(j);
                        }
                    }
                    out.remove(i);
                    i = i.saturating_sub(1);
                    continue;
                }
                // Remove contiguous tool results first
                if tool_result_end > i + 1 {
                    out.drain((i + 1)..tool_result_end);
                }
                // Remove any remaining non-contiguous tool results referencing expected_ids
                // (scan backward to avoid index shifting issues)
                let mut j = out.len();
                while j > i + 1 {
                    j -= 1;
                    if out[j].get("role").and_then(Value::as_str) == Some("tool")
                        && let Some(id) = out[j].get("tool_call_id").and_then(Value::as_str)
                        && expected_ids.iter().any(|expected| expected == id)
                    {
                        out.remove(j);
                    }
                }
            }
        }
        i += 1;
    }

    out
}

pub(super) fn tool_to_chat(tool: &Tool) -> Value {
    let mut value = json!({
        "type": "function",
        "function": {
            "name": to_api_tool_name(&tool.name),
            "description": tool.description,
            "parameters": tool.input_schema,
        }
    });
    if let Some(strict) = tool.strict
        && let Some(function) = value.get_mut("function")
    {
        function["strict"] = json!(strict);
    }
    value
}

pub(super) fn tool_to_chat_for_base_url(tool: &Tool, base_url: &str) -> Value {
    let mut value = tool_to_chat(tool);
    if !deepseek_base_url_supports_strict_tools(base_url)
        && let Some(function) = value.get_mut("function")
        && let Some(obj) = function.as_object_mut()
    {
        obj.remove("strict");
    }
    value
}

fn deepseek_base_url_supports_strict_tools(base_url: &str) -> bool {
    // Both canonical halves come from the config crate, as does the doctor's
    // classifier (`known_deepseek_base_url_kind`) and the beta routing, so the
    // strip set cannot drift from the surfaces that report on it. Only the
    // beta endpoints document strict mode, so the strip fires on canonical
    // non-beta URLs only. Non-canonical paths keep whatever authored `strict`
    // flag is on the `Tool`; strict-mode schema projection itself only runs
    // behind `strict_tool_mode_for_route` on canonical beta.
    let is_beta = crate::config::deepseek_base_url_is_canonical_beta(base_url);
    let is_canonical_deepseek = crate::config::deepseek_base_url_is_canonical(base_url);
    !is_canonical_deepseek || is_beta
}

/// Whether this exact Moonshot route serves a model whose documented
/// `tool_choice` contract includes `"required"`. The models-overview K3-series
/// column assigns `auto`/`none`/`required` to `kimi-k3`, `kimi-k3.1-pro`, and
/// `kimi-k3.1-pro-highspeed`, and both K3 quickstarts use `required`; the K2
/// rows state that passing `"required"` returns an error (platform.kimi.ai
/// docs/api/models-overview, fetched 2026-11-25). Kimi Code membership K3/K3.1
/// ids serve the same underlying always-thinking K3 family through the coding
/// endpoint, so the family contract carries over.
fn moonshot_route_supports_required_tool_choice(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
) -> bool {
    is_exact_direct_moonshot_k3_route(provider, base_url, model)
        || is_kimi_k31_on_direct_platform_route(provider, base_url, model)
        || is_exact_kimi_code_k3_route(provider, base_url, model)
        || is_kimi_code_k31_route(provider, base_url, model)
}

/// Refuse tool-choice semantics that the strict current-model intersection
/// cannot represent. In particular, `any` means "at least one call" and must
/// never be weakened to `auto`; named choice is unavailable while thinking is
/// active. Other providers retain the generic mapping below.
///
/// `required` (and Anthropic-shaped `any`) is accepted on the documented
/// K3-series routes: `strict_tool_mode` itself emits `required`, so rejecting
/// it there fails every strict tool-bearing K3 turn locally before transport
/// (review 4689524065).
///
/// On the membership K2 ids (`kimi-for-coding[-highspeed]`) it is refused on
/// the direct-platform K2 rows alone: no Kimi Code page documents
/// `tool_choice`, and `kimi-for-coding` is the membership default, so this
/// is a deliberate conservative carry-over, not a vendor rule — only a live
/// membership probe can widen it (round-9 review P2-5).
fn validate_moonshot_tool_choice(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
    choice: &Value,
) -> Result<()> {
    if !is_exact_direct_moonshot_supported_route(provider, base_url, model)
        && !is_exact_kimi_code_supported_route(provider, base_url, model)
    {
        return Ok(());
    }
    let choice_type = choice
        .as_str()
        .or_else(|| choice.get("type").and_then(Value::as_str));
    // The shared effective-route gate (round-19 review P2): a membership K3
    // route with thinking explicitly disabled is served by K2.8 Preview, so
    // it refuses `required`/`any` exactly like the K2 rows do. The engine's
    // turn selector consults the same predicate, so a direct request cannot
    // bypass the protection by naming the K3 spelling.
    if matches!(choice_type, Some("any" | "required"))
        && crate::config::moonshot_route_refuses_forced_tool_choice(
            provider, base_url, model, effort,
        )
    {
        bail!(
            "Moonshot cannot preserve forced tool_choice semantics on this model; 'any'/'required' is unsupported and will not be weakened to 'auto'"
        );
    }
    if matches!(choice_type, Some("any" | "required"))
        && !moonshot_route_supports_required_tool_choice(provider, base_url, model)
    {
        bail!(
            "Moonshot cannot preserve forced tool_choice semantics on this model; 'any'/'required' is unsupported and will not be weakened to 'auto'"
        );
    }
    if matches!(choice_type, Some("any" | "required")) {
        // Documented K3-series support: `required` rides the wire verbatim
        // and Anthropic-shaped `any` is mapped onto it by
        // `map_tool_choice_for_chat`.
        return Ok(());
    }
    let named = matches!(choice_type, Some("tool" | "function"))
        || choice.pointer("/function/name").is_some();
    if named {
        if choice_type == Some("tool") && choice.get("name").and_then(Value::as_str).is_none() {
            bail!("Moonshot named tool_choice is missing its tool name");
        }
        if moonshot_route_effective_thinking(provider, base_url, model, effort) {
            bail!(
                "Moonshot cannot preserve named tool_choice while thinking is enabled on this model"
            );
        }
        return Ok(());
    }
    if matches!(choice_type, Some("auto" | "none")) {
        return Ok(());
    }
    bail!("Moonshot tool_choice shape is outside the supported strict intersection")
}

/// Whether thinking is ACTIVE on this exact Moonshot route after request
/// shaping — the fact the named-choice restriction actually keys on. The
/// fixed-thinking direct K2.7 and K3-family routes think regardless; on the
/// disableable legacy routes (direct `kimi-k2.6`, membership
/// `kimi-for-coding` = K2.8 Preview and `kimi-for-coding-highspeed` = K2.7
/// Code Highspeed) an explicit `off` effort disables thinking while an
/// omitted effort leaves the provider's default-on in control (review
/// 4689524097).
///
/// The membership K3 ids (`k3`, `k3-256k`) are a documented exception to the
/// "fixed thinking" reading below: the Kimi Code model table routes them to
/// K2.8 Preview without thinking when thinking is disabled
/// (kimi.com/code/docs/en/kimi-code/models.html, fetched 2026-12-07), and
/// `apply_kimi_code_k3_reasoning_effort` emits that disabled payload for an
/// explicit off. Thinking is then genuinely inactive, so a named choice is
/// expressible — while an omitted or thinking-enabling effort keeps the
/// refusal.
fn moonshot_route_effective_thinking(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) -> bool {
    if is_exact_kimi_code_k3_route(provider, base_url, model)
        && effort.is_some_and(|effort| !reasoning_effort_enables_thinking(Some(effort)))
    {
        return false;
    }
    let direct_k27 = provider == ApiProvider::Moonshot
        && moonshot_base_url_is_exact_direct_platform(base_url)
        && [
            crate::config::MOONSHOT_KIMI_K2_7_CODE_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_HIGHSPEED_MODEL,
        ]
        .iter()
        .any(|id| model.trim().eq_ignore_ascii_case(id));
    let fixed_thinking =
        direct_k27 || moonshot_route_supports_required_tool_choice(provider, base_url, model);
    if fixed_thinking {
        return true;
    }
    if is_moonshot_legacy_disableable_thinking_route(provider, base_url, model) {
        return effort
            .map(|effort| reasoning_effort_enables_thinking(Some(effort)))
            .unwrap_or(true);
    }
    // Other supported direct models: any requested effort could enable a
    // thinking mode the named choice cannot coexist with, so the conservative
    // reading stands.
    effort.is_some()
}

/// The legacy Moonshot routes whose thinking control can actually turn
/// thinking OFF: direct `kimi-k2.6` (documented `thinking.type: "disabled"`)
/// and both membership coding ids — `kimi-for-coding` (K2.8 Preview) and
/// `kimi-for-coding-highspeed` (K2.7 Code Highspeed) — for which the Kimi
/// Code model table says requests with thinking disabled are served by K2.8
/// Preview without thinking. The DIRECT fixed-thinking K2.7 ids are
/// deliberately absent: the platform documents no off form for them, so an
/// explicit off there keeps the legacy normalization.
fn is_moonshot_legacy_disableable_thinking_route(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
) -> bool {
    let direct_k26 = provider == ApiProvider::Moonshot
        && moonshot_base_url_is_exact_direct_platform(base_url)
        && model
            .trim()
            .eq_ignore_ascii_case(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
    let membership_coding = provider == ApiProvider::Moonshot
        && moonshot_base_url_is_exact_kimi_code(base_url)
        && [
            crate::config::DEFAULT_KIMI_CODE_MODEL,
            crate::config::KIMI_CODE_HIGHSPEED_MODEL,
        ]
        .iter()
        .any(|id| model.trim().eq_ignore_ascii_case(id));
    direct_k26 || membership_coding
}

/// Map a request tool choice onto the Chat Completions wire. On routes where
/// `required` is documented (`map_any_to_required`), Anthropic-shaped
/// `{"type":"any"}` — "at least one call" — maps to the OpenAI `required`
/// spelling instead of being weakened to `auto` (review 4689524065).
fn map_tool_choice_for_chat(choice: &Value, map_any_to_required: bool) -> Option<Value> {
    if let Some(choice_str) = choice.as_str() {
        return Some(json!(choice_str));
    }
    let Some(choice_type) = choice.get("type").and_then(Value::as_str) else {
        return Some(choice.clone());
    };

    match choice_type {
        "auto" | "none" => Some(json!(choice_type)),
        "any" => Some(json!(if map_any_to_required {
            "required"
        } else {
            "auto"
        })),
        "tool" => choice.get("name").and_then(Value::as_str).map(|name| {
            json!({
                "type": "function",
                "function": { "name": to_api_tool_name(name) }
            })
        }),
        _ => Some(choice.clone()),
    }
}

/// DeepSeek defaults omitted `thinking` fields to thinking enabled, where
/// `"required"` and named `tool_choice` are rejected with HTTP 400 while
/// `"none"` remains supported. Send `tool_choice` when a known `deepseek_effort`
/// tier explicitly disables thinking on Chat — the exact tier for which
/// `apply_deepseek_chat_reasoning_effort` writes `thinking: {"type": "disabled"}`
/// — and otherwise send only `"none"`. Omitting `"none"` would silently turn
/// an explicit tool prohibition into the server's default `"auto"`; omitting
/// `"auto"` has identical server semantics to sending it (server defaults to
/// `auto` when tools are present), and omitting `"required"`/named avoids 400.
/// Non-DeepSeek providers keep sending `tool_choice` unchanged.
fn should_send_tool_choice_for_chat(
    provider: ApiProvider,
    effort: Option<&str>,
    choice: &Value,
) -> bool {
    if !matches!(provider, ApiProvider::Deepseek | ApiProvider::DeepseekCN) {
        return true;
    }
    if effort
        .and_then(super::deepseek_effort::deepseek_effort_tier)
        .is_some_and(|tier| !tier.chat_thinking_enabled())
    {
        return true;
    }
    choice.as_str() == Some("none") || choice.get("type").and_then(Value::as_str) == Some("none")
}

fn reasoning_effort_enables_thinking(effort: Option<&str>) -> bool {
    let Some(effort) = effort else {
        return false;
    };
    !matches!(
        effort.trim().to_ascii_lowercase().as_str(),
        "off" | "disabled" | "none" | "false"
    )
}

/// Final-pass sanitizer over the outgoing chat-completions JSON payload.
/// Forces a non-empty `reasoning_content` onto assistant messages that carry
/// `tool_calls`, when the model + effort combination requires it. DeepSeek's
/// thinking-mode API rejects such messages with a 400 error; substituting a
/// placeholder keeps the conversation chain intact. Non-tool assistant
/// reasoning can stay omitted once a later user text turn begins.
///
/// Also tallies the size of all replayed `reasoning_content` and logs it, so
/// users on `RUST_LOG=codewhale_tui=debug` can see how much of their input
/// budget is being spent re-sending prior thinking traces.
#[cfg(test)]
pub(super) fn sanitize_thinking_mode_messages(
    body: &mut Value,
    model: &str,
    effort: Option<&str>,
    provider: ApiProvider,
) -> Option<u32> {
    sanitize_thinking_mode_messages_for_route(body, model, effort, provider, "")
}

/// Route-aware variant of `sanitize_thinking_mode_messages`.
///
/// The wrapper above remains intentionally route-agnostic for existing test
/// helpers and generic callers. Production chat requests call this version so
/// exact Kimi Code K3 assistant tool turns retain the reasoning trace that
/// K3 expects on the next request.
pub(super) fn sanitize_thinking_mode_messages_for_route(
    body: &mut Value,
    model: &str,
    effort: Option<&str>,
    provider: ApiProvider,
    base_url: &str,
) -> Option<u32> {
    // Mistral replay is encoded inside polymorphic `content` blocks, not the
    // DeepSeek `reasoning_content` field. Running the DeepSeek placeholder
    // sanitizer after reshaping would add a second, invalid reasoning dialect
    // to assistant tool-call turns.
    if is_exact_mistral_chat_route(provider, base_url) {
        return None;
    }
    if !should_replay_reasoning_content_for_provider_on_route(provider, base_url, model, effort) {
        return None;
    }
    let messages = body.get_mut("messages").and_then(Value::as_array_mut)?;
    let mut substitutions: u32 = 0;
    let mut replay_chars: u64 = 0;
    let mut replay_messages: u32 = 0;
    for (idx, msg) in messages.iter_mut().enumerate() {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_tool_calls = msg.get("tool_calls").is_some();
        // OpenRouter details replay: the structured array already carries the
        // reasoning; injecting a text placeholder alongside it would present
        // the sequence twice.
        let has_details = msg.get("reasoning_details").is_some();
        let needs_placeholder = !has_details
            && msg
                .get("reasoning_content")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty());
        if has_tool_calls && needs_placeholder {
            msg["reasoning_content"] = json!(REASONING_REPLAY_PLACEHOLDER);
            substitutions = substitutions.saturating_add(1);
            logging::warn(format!(
                "Final sanitizer: forced reasoning_content placeholder on assistant[{idx}]",
            ));
        }
        if let Some(reasoning) = msg.get("reasoning_content").and_then(Value::as_str) {
            let len = reasoning.len() as u64;
            if len > 0 {
                replay_chars = replay_chars.saturating_add(len);
                replay_messages = replay_messages.saturating_add(1);
            }
        }
        if let Some(details) = msg.get("reasoning_details") {
            let len = details.to_string().len() as u64;
            if len > 0 {
                replay_chars = replay_chars.saturating_add(len);
                replay_messages = replay_messages.saturating_add(1);
            }
        }
    }
    if substitutions > 0 {
        logging::warn(format!(
            "Final sanitizer: {substitutions} assistant message(s) needed reasoning_content placeholder",
        ));
    }
    if replay_messages == 0 {
        return None;
    }
    // ~4 chars/token is the standard rough estimate; DeepSeek tokens skew
    // a touch shorter on Chinese/code but this is order-of-magnitude info.
    let approx_tokens = (replay_chars / 4).min(u64::from(u32::MAX)) as u32;
    logging::info(format!(
        "Reasoning-content replay: {replay_messages} assistant message(s), ~{approx_tokens} input tokens ({replay_chars} chars) being re-sent in this request",
    ));
    Some(approx_tokens)
}

/// Sums the byte length of `reasoning_content` across all assistant messages in
/// an outgoing chat-completions body. Used by tests; the production sanitizer
/// computes the same number inline and logs it.
#[cfg(test)]
pub(super) fn count_reasoning_replay_chars(body: &Value) -> u64 {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return 0;
    };
    messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .filter_map(|m| m.get("reasoning_content").and_then(Value::as_str))
        .map(|s| s.len() as u64)
        .sum()
}

/// Render the transport-shape headers we care about for #103 diagnostics.
/// Always returns SOMETHING printable so the decode-error log line is parseable
/// even when the server stripped a header we expected.
fn format_stream_headers(headers: &reqwest::header::HeaderMap) -> String {
    const FIELDS: &[&str] = &[
        "content-encoding",
        "transfer-encoding",
        "connection",
        "server",
    ];
    let mut parts: Vec<String> = Vec::with_capacity(FIELDS.len());
    for field in FIELDS {
        let rendered = headers
            .get(*field)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("(absent)");
        parts.push(format!("{field}={rendered}"));
    }
    parts.join(", ")
}

/// Diagnostic logger fired when DeepSeek rejects the request despite the
/// sanitizer. Walks the body and logs which assistant messages have tool_calls
/// but no `reasoning_content` — useful to track down a code path that bypasses
/// the sanitizer entirely.
fn log_thinking_mode_violations(body: &Value) {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        logging::warn("400-after-sanitizer: body has no `messages` array");
        return;
    };
    let mut violations: Vec<String> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let reasoning = msg
            .get("reasoning_content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let has_tc = msg.get("tool_calls").is_some();
        if reasoning.trim().is_empty() {
            violations.push(format!(
                "assistant[{idx}] (reasoning_content missing, tool_calls={has_tc})"
            ));
        }
    }
    if violations.is_empty() {
        logging::warn(
            "400-after-sanitizer: all assistant messages have reasoning_content — DeepSeek rejected for a different reason",
        );
    } else {
        logging::warn(format!(
            "400-after-sanitizer: {} assistant message(s) lack reasoning_content despite sanitizer: {}",
            violations.len(),
            violations.join(", ")
        ));
    }
}

fn requires_reasoning_content(model: &str) -> bool {
    let lower = model.to_lowercase();
    // V4-family direct model IDs (the version spelling `deepseek-v4.1-flash`
    // lands here via the `deepseek-v4` substring).
    lower.contains("deepseek-v4")
        // Public API aliases. The quick-start's current model name is
        // `deepseek-flash` (MODEL VERSION DeepSeek-V4.1-Flash);
        // `deepseek-chat` / `deepseek-reasoner` were fully retired after
        // 2026-07-24 but stay gated for as long as a route still accepts
        // them. The family runs with thinking enabled by default, and
        // DeepSeek documents that when a request carries `tools`, the
        // `reasoning_content` of all previous assistant turns must be
        // passed back fully or the API returns 400. Re-checked 2026-10-08.
        || lower.starts_with("deepseek-chat")
        || lower.starts_with("deepseek-reasoner")
        || lower.starts_with("deepseek-flash")
        || has_deepseek_r_series_marker(&lower)
}

fn should_replay_reasoning_content(model: &str, effort: Option<&str>) -> bool {
    if effort
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "disabled" | "none" | "false"
            )
        })
        .unwrap_or(false)
    {
        return false;
    }

    requires_reasoning_content(model)
}

#[cfg(test)]
fn should_replay_reasoning_content_for_provider(
    provider: ApiProvider,
    model: &str,
    effort: Option<&str>,
) -> bool {
    should_replay_reasoning_content_for_provider_on_route(provider, "", model, effort)
}

/// Route-aware reasoning replay policy.
///
/// Keep the bare K3 identifier out of the global model catalog: direct
/// Moonshot and arbitrary OpenAI-compatible routes can also expose a `k3`
/// model name, but only Kimi Code's exact membership-plan endpoint has this
/// replay contract.
///
/// The K3.1 family spellings inherit the K3 replay contract verbatim through
/// their own arm below — always-reasoning, so like bare K3 the arm precedes
/// the effort check. Each spelling replays only on its own vendor route;
/// models-overview documents the
/// K3-series constraints as shared with `kimi-k3`
/// (<https://platform.kimi.com/docs/api/models-overview>, verified
/// 2026-11-13), and the API answers HTTP 400 — "thinking is enabled but
/// reasoning_content is missing in assistant tool call message" — when a
/// later tool turn's assistant message lost the field
/// (<https://www.kimi.com/code/docs/kimi-code/error-reference.html>,
/// verified 2026-11-13).
fn should_replay_reasoning_content_for_provider_on_route(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    effort: Option<&str>,
) -> bool {
    if provider == ApiProvider::Moonshot
        && ((moonshot_base_url_is_exact_kimi_code(base_url)
            && crate::config::MOONSHOT_KIMI_K31_MODELS
                .iter()
                .any(|id| model.trim().eq_ignore_ascii_case(id)))
            || (moonshot_base_url_is_exact_direct_platform(base_url)
                && crate::config::KIMI_CODE_K31_MODELS
                    .iter()
                    .any(|id| model.trim().eq_ignore_ascii_case(id))))
    {
        return false;
    }

    // Exact always-thinking routes replay their reasoning trace regardless of
    // a stale caller effort: the API contract requires the assistant
    // reasoning field on later tool turns for multi-turn continuity.
    if is_exact_direct_moonshot_k3_route(provider, base_url, model)
        || (is_exact_mistral_chat_route(provider, base_url)
            && mistral_model_has_native_reasoning(model))
    {
        return true;
    }

    // The membership K3 series (`k3`, `k3-256k`) is always-thinking EXCEPT
    // when the caller explicitly disabled thinking: `apply_kimi_code_k3_
    // reasoning_effort` then emits the generic disabled payload and the
    // vendor routes the request to K2.8 Preview without thinking
    // (kimi.com/code/docs/en/kimi-code/models.html, "Before you switch ->
    // Check thinking behavior", fetched 2026-12-07). Replay must follow
    // that EFFECTIVE state, exactly as it already does for the membership
    // K2.8 ids in `is_moonshot_legacy_disableable_thinking_route`, whose
    // raw-off requests fall through to the effort gate below: the documented
    // 400 ("thinking is enabled but reasoning_content is missing in
    // assistant tool call message") is a thinking-ENABLED contract, and
    // replaying a stale trace onto a no-thinking route feeds the model its
    // own past reasoning. An omitted effort still leaves the vendor default
    // (thinking on) in control, so it keeps replaying.
    if is_exact_kimi_code_k3_route(provider, base_url, model)
        && !effort.is_some_and(|effort| !reasoning_effort_enables_thinking(Some(effort)))
    {
        return true;
    }

    // The exact-K3 matchers above only learn the bare k3 ids, and the K3.1
    // spellings carry their own arm. The gate is deliberately narrower than
    // extending the shared matchers, whose other consumers (effort shaping,
    // route validation, pickers) carry different K3-only contracts.
    if is_kimi_code_k31_route(provider, base_url, model)
        || is_kimi_k31_on_direct_platform_route(provider, base_url, model)
    {
        return true;
    }

    // The exact Model Studio route policy evaluates BEFORE any generic
    // model-name heuristic. Only models Alibaba documents as accepting
    // `preserve_thinking` replay historical `reasoning_content`, plus the
    // concrete DeepSeek V4 family ids whose own API contract requires the
    // reasoning field on tool turns. A model named `foo-thinking` or
    // `foo-reasoner` proves nothing about DashScope's request dialect and
    // must not gain replay here — replaying stale Thinking blocks feeds the
    // model its own past reasoning and re-triggers it every turn (observed
    // as a repeated handoff loop with the always-thinking qwen3.8 family).
    // Pi does not replay those either.
    if is_exact_modelstudio_chat_route(provider, base_url) {
        if modelstudio_model_supports_preserve_thinking(model) {
            // Thinking-only preserve models (kimi-k2.7-code) are
            // always-thinking and replay even with a stale `off`; hybrid
            // preserve models defer to the effort gate like every other
            // hybrid.
            if is_exact_modelstudio_thinking_only_route(provider, base_url, model)
                || !modelstudio_effort_disables_thinking(effort)
            {
                return true;
            }
            return false;
        }
        let lower = model.trim().to_ascii_lowercase();
        return lower.contains("deepseek-v4")
            || lower.starts_with("deepseek-chat")
            || lower.starts_with("deepseek-reasoner");
    }

    if is_moonshot_legacy_reasoning_route(provider, base_url, model)
        && !is_moonshot_legacy_disableable_thinking_route(provider, base_url, model)
        && effort.is_some_and(|effort| !reasoning_effort_enables_thinking(Some(effort)))
    {
        // The route shaper has already selected enabled thinking for these
        // fixed-thinking legacy off aliases; replay must follow that
        // effective state rather than stripping the trace for the raw
        // request value. The disableable legacy routes (K2.6 / K2.8
        // membership) genuinely turn thinking off, so their raw-off requests
        // fall through to the gate below.
        return true;
    }

    if effort
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "disabled" | "none" | "false"
            )
        })
        .unwrap_or(false)
    {
        return false;
    }

    if requires_reasoning_content(model) {
        return true;
    }

    if is_exact_mistral_chat_route(provider, base_url)
        && mistral_model_has_adjustable_reasoning(model)
    {
        return true;
    }

    if !provider_accepts_reasoning_content(provider) {
        // Generic non-DeepSeek model on a provider that rejects the field:
        // keep stripping it (preserves the #1542 fix). But a known DeepSeek
        // reasoning model pointed at a DeepSeek-compatible endpoint via the
        // generic `openai` provider still requires reasoning_content replay,
        // or the thinking-mode API returns 400 (#1739 / #1694).
        return false;
    }

    model_supports_reasoning(model)
}

/// Should the SSE parser treat incoming `reasoning_content` deltas as thinking
/// (vs. inlining them as answer text)?
///
/// DeepSeek-family models are classified on any provider because their API
/// requires `reasoning_content` replay on later turns (#1739 / #1694). Other
/// known reasoning-capable large models are classified only on providers whose
/// streaming shape exposes reasoning fields, so `reasoning`/`reasoning_content`
/// deltas become Thinking cells instead of leaking as normal answer text.
#[cfg(test)]
fn is_reasoning_model_for_stream(provider: ApiProvider, model: &str) -> bool {
    is_reasoning_model_for_stream_on_route(provider, "", model)
}

/// Route-aware stream classification for providers that share model names.
fn is_reasoning_model_for_stream_on_route(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
) -> bool {
    if is_exact_kimi_code_k3_route(provider, base_url, model)
        || is_exact_direct_moonshot_k3_route(provider, base_url, model)
    {
        return true;
    }

    // The K3.1 family is always-reasoning like bare K3, so its deltas are
    // thinking, never inline answer text. Same vendor-route restriction as
    // the replay gate: custom Moonshot-compatible gateways keep their own
    // dialect. (The `kimi-`-prefixed spellings already classify through the
    // generic heuristic below; this arm covers the bare membership ids.)
    if is_kimi_code_k31_route(provider, base_url, model)
        || is_kimi_k31_on_direct_platform_route(provider, base_url, model)
    {
        return true;
    }

    if is_exact_modelstudio_chat_route(provider, base_url)
        && (modelstudio_model_is_thinking_only(model)
            || modelstudio_model_supports_preserve_thinking(model))
    {
        return true;
    }

    if requires_reasoning_content(model) {
        return true;
    }

    // Model Studio's OpenAI-compatible endpoints (Token Plan / Coding Plan)
    // stream hybrid-model reasoning as `delta.reasoning_content` (DashScope
    // dialect) whenever thinking is on — and for the qwen3.x families thinking
    // is on by server default. Surface those deltas as Thinking instead of
    // inlining them into the answer text. `reasoning_content` is deliberately
    // NOT replayed back on later turns (the provider is absent from
    // `provider_accepts_reasoning_content`): DashScope does not require the
    // reasoning field in request history.
    if matches!(
        provider,
        ApiProvider::ModelstudioTokenPlan
            | ApiProvider::ModelstudioTokenPlanAnthropic
            | ApiProvider::ModelstudioCodingPlan
            | ApiProvider::ModelstudioCodingPlanAnthropic
    ) && model_supports_reasoning(model)
    {
        return true;
    }

    provider_accepts_reasoning_content(provider) && model_supports_reasoning(model)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReasoningStreamStyle {
    SeparateField,
    InlineTags,
    MistralBlocks,
    None,
}

#[cfg(test)]
fn reasoning_stream_style_for_stream(
    provider: ApiProvider,
    model: &str,
    configured: Option<&str>,
) -> ReasoningStreamStyle {
    reasoning_stream_style_for_route(provider, "", model, configured)
}

/// Choose stream decoding semantics for a fully resolved provider route.
fn reasoning_stream_style_for_route(
    provider: ApiProvider,
    base_url: &str,
    model: &str,
    configured: Option<&str>,
) -> ReasoningStreamStyle {
    if is_exact_mistral_chat_route(provider, base_url) && mistral_model_supports_reasoning(model) {
        return ReasoningStreamStyle::MistralBlocks;
    }
    if let Some(configured) = configured {
        if let Some(style) = parse_reasoning_stream_style(configured) {
            return style;
        }
        logging::warn(format!(
            "Ignoring unrecognized reasoning_stream_style `{configured}`; expected separate_field, inline_tags, or none"
        ));
    }
    // Tachyon serves arbitrary local model IDs, including the default qwen3.8
    // which has no catalog entry. Its wire declares reasoning separately;
    // decoding must not depend on catalog membership or enable history replay.
    if provider == ApiProvider::Tachyon {
        return ReasoningStreamStyle::SeparateField;
    }
    // Google's official OpenAI-compat route returns reasoning summaries in
    // `delta.reasoning_content` (the non-streaming decoder already promotes
    // the same field to a Thinking block), so stream parity applies here.
    // Not spelled out in Google's current official pages — best-effort
    // interpretation of an, if present, `reasoning_content` field, so the
    // risk is only how a summary renders, never what is sent. Scoping to
    // the exact official host keeps the generic-proxy fallback — render
    // reasoning_content as answer text — for unknown gateways.
    if is_exact_google_chat_route(provider, base_url) {
        return ReasoningStreamStyle::SeparateField;
    }
    if is_reasoning_model_for_stream_on_route(provider, base_url, model) {
        ReasoningStreamStyle::SeparateField
    } else {
        ReasoningStreamStyle::None
    }
}

fn parse_reasoning_stream_style(value: &str) -> Option<ReasoningStreamStyle> {
    match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "separate_field" | "separate" | "field" => Some(ReasoningStreamStyle::SeparateField),
        "inline_tags" | "inline" | "think_tags" | "thinking_tags" => {
            Some(ReasoningStreamStyle::InlineTags)
        }
        "none" | "text" | "disabled" | "off" => Some(ReasoningStreamStyle::None),
        _ => None,
    }
}

/// Providers whose chat-completions API both returns and accepts a dedicated
/// `reasoning_content` field on assistant messages.
///
/// Arcee is intentionally included. Trinity-Large-Thinking natively emits
/// `<think>...</think>` traces, but Arcee's hosted API serves it through vLLM
/// with `--reasoning-parser deepseek_r1`, which parses those blocks into a
/// `reasoning_content` field (verified live against `api.arcee.ai`: thinking
/// streams as `delta.reasoning_content`, the answer as `delta.content`, with no
/// `<think>` tags on the wire). Arcee's docs require replaying `reasoning_content`
/// on assistant tool-call turns; dropping it makes the model emit tool calls as
/// raw XML inside its thinking ("xml_in_reasoning" pitfall). Do not remove Arcee
/// here without new live evidence — see docs.arcee.ai/capabilities/reasoning-traces.
fn provider_accepts_reasoning_content(provider: ApiProvider) -> bool {
    matches!(
        provider,
        ApiProvider::Deepseek
            | ApiProvider::DeepseekCN
            | ApiProvider::NvidiaNim
            | ApiProvider::Openrouter
            | ApiProvider::XiaomiMimo
            | ApiProvider::Novita
            | ApiProvider::Fireworks
            | ApiProvider::Siliconflow
            | ApiProvider::SiliconflowCn
            | ApiProvider::Volcengine
            | ApiProvider::Arcee
            | ApiProvider::Minimax
            | ApiProvider::Sglang
            | ApiProvider::Zai
            | ApiProvider::Moonshot // #3016: Kimi thinking traces use reasoning_content
            // Pinvou fork: Tachyon (驭光) streams thinking as
            // `delta.reasoning_content` (same reasoning-parser family as
            // vLLM). Stream decoding defaults to separate_field even for
            // unknown served IDs; explicit configuration still wins.
            // Replay retains the shared catalog-and-family recognition policy:
            // recognized families (including uncatalogued kimi-* aliases) can
            // replay, while unrecognized IDs such as bare qwen3.8 do not.
            // Stream decoding does not widen that policy.
            | ApiProvider::Tachyon
    )
}

#[cfg(test)]
mod tachyon_stream_tests {
    use super::*;

    #[test]
    fn forkguard_tachyon_stream_separates_reasoning_for_unknown_model_ids() {
        for model in [crate::config::DEFAULT_TACHYON_MODEL, "local-served-model"] {
            let base_url = crate::config::DEFAULT_TACHYON_BASE_URL;
            let style =
                reasoning_stream_style_for_route(ApiProvider::Tachyon, base_url, model, None);
            let chunk = json!({"choices": [{"index": 0, "delta": {
                "reasoning_content": "private reasoning",
                "content": "public answer"
            }}]});
            let mut content_index = 0u32;
            let mut text_started = false;
            let mut thinking_started = false;
            let events = parse_sse_chunk_with_reasoning_style(
                &chunk,
                &mut content_index,
                &mut text_started,
                &mut thinking_started,
                &mut std::collections::HashMap::new(),
                &mut std::collections::HashMap::new(),
                &mut ReasoningDetailsBuffer::default(),
                false,
                &mut InlineReasoningTagState::default(),
                style,
            );
            let mut thinking = String::new();
            let mut answer = String::new();
            for event in events {
                match event {
                    StreamEvent::ContentBlockDelta {
                        delta: Delta::ThinkingDelta { thinking: text },
                        ..
                    } => thinking.push_str(&text),
                    StreamEvent::ContentBlockDelta {
                        delta: Delta::TextDelta { text },
                        ..
                    } => answer.push_str(&text),
                    _ => {}
                }
            }
            assert_eq!(thinking, "private reasoning", "{model}");
            assert_eq!(answer, "public answer", "{model}");
            assert!(!should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::Tachyon,
                base_url,
                model,
                None
            ));
            for (configured, expected) in [
                ("none", ReasoningStreamStyle::None),
                ("inline_tags", ReasoningStreamStyle::InlineTags),
                ("separate_field", ReasoningStreamStyle::SeparateField),
            ] {
                assert_eq!(
                    reasoning_stream_style_for_route(
                        ApiProvider::Tachyon,
                        base_url,
                        model,
                        Some(configured)
                    ),
                    expected
                );
            }
        }
    }
}

fn has_deepseek_r_series_marker(model_lower: &str) -> bool {
    const PREFIX: &str = "deepseek-r";
    model_lower.match_indices(PREFIX).any(|(idx, _)| {
        model_lower[idx + PREFIX.len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    })
}

/// Transport-only reasoning replay placeholder. DeepSeek-family chat wires
/// reject assistant tool-call messages with an empty `reasoning_content`, so
/// the request serializer substitutes this string for replay only. Providers
/// that mirror assistant history (GLM-5.x) stream the substituted field back
/// as a live reasoning delta; ingest must drop that exact echo so a wire-only
/// placeholder never becomes a persisted or displayed thinking block.
pub(crate) const REASONING_REPLAY_PLACEHOLDER: &str = "(reasoning omitted)";

#[must_use]
pub(crate) fn is_reasoning_replay_placeholder(text: &str) -> bool {
    text.trim() == REASONING_REPLAY_PLACEHOLDER
}

fn reasoning_delta(
    value: &Value,
    choice_index: u32,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
) -> Option<String> {
    if let Some(reasoning) = value
        .get("reasoning_content")
        .or_else(|| value.get("reasoning"))
        .and_then(Value::as_str)
    {
        if is_reasoning_replay_placeholder(reasoning) {
            return None;
        }
        return Some(reasoning.to_string());
    }

    let details = value.get("reasoning_details").and_then(Value::as_array)?;
    let full_text = details
        .iter()
        .filter_map(|detail| detail.get("text").and_then(Value::as_str))
        .collect::<String>();
    if full_text.is_empty() {
        return None;
    }

    let previous = reasoning_detail_buffers.entry(choice_index).or_default();
    let delta = full_text
        .strip_prefix(previous.as_str())
        .unwrap_or(&full_text)
        .to_string();
    *previous = full_text;
    Some(delta)
}

fn reasoning_message_text(value: &Value) -> Option<String> {
    if let Some(reasoning) = value
        .get("reasoning_content")
        .or_else(|| value.get("reasoning"))
        .and_then(Value::as_str)
    {
        if is_reasoning_replay_placeholder(reasoning) {
            return None;
        }
        return Some(reasoning.to_string());
    }
    value
        .get("reasoning_details")
        .and_then(Value::as_array)
        .map(|details| {
            details
                .iter()
                .filter_map(|detail| detail.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
}

/// OpenRouter documents that streamed encrypted entries can arrive as the
/// literal `[REDACTED]` placeholder instead of a real payload. A placeholder
/// cannot be replayed, so it is dropped at capture time rather than stored
/// to poison the round-trip.
fn replayable_reasoning_details(details: &[Value]) -> Vec<Value> {
    details
        .iter()
        .filter(|entry| entry.get("data").and_then(Value::as_str) != Some("[REDACTED]"))
        .cloned()
        .collect()
}

/// Merge one streamed fragment into its stored entry, per OpenRouter's
/// documented incremental contract ("each reasoning detail chunk is sent as
/// it becomes available"; "the complete reasoning sequence is built by
/// concatenating all chunks in order"). Fragment text continues the stored
/// text unconditionally — last-wins would truncate a replayed sequence the
/// API requires unmodified, and so would sniffing a fragment that happens
/// to equal or extend the stored text as a "cumulative re-send": repeated
/// tokens are ordinary reasoning output, and content guessing cannot tell
/// the shapes apart. This buffer runs on the OpenRouter route only, where
/// the documented assembly rule is concatenation; cumulative
/// `reasoning_details` producers (e.g. MiniMax's reasoning_split stream)
/// never reach it — capture is OpenRouter-only, and their display path
/// keeps its own prefix handling. Any other field the fragment carries
/// that the entry still lacks (a signature trailing the text, an id, a
/// format) is filled in.
fn merge_reasoning_detail_entry(stored: &mut Value, fragment: &Value) -> bool {
    let mut changed = false;
    if let Some(incoming) = fragment.get("text").and_then(Value::as_str)
        && !incoming.is_empty()
    {
        let current = stored.get("text").and_then(Value::as_str).unwrap_or("");
        let mut merged = String::with_capacity(current.len() + incoming.len());
        merged.push_str(current);
        merged.push_str(incoming);
        stored["text"] = Value::String(merged);
        changed = true;
    }
    if let (Some(fields), Some(incoming_fields)) = (stored.as_object_mut(), fragment.as_object()) {
        for (field, value) in incoming_fields {
            if field == "text" {
                continue;
            }
            let lacks = match fields.get(field) {
                None | Some(Value::Null) => true,
                Some(Value::String(text)) => text.is_empty(),
                _ => false,
            };
            if lacks {
                fields.insert(field.clone(), value.clone());
                changed = true;
            }
        }
    }
    changed
}

/// Accumulates OpenRouter `reasoning_details` entries across stream chunks.
/// OpenRouter's documented streaming contract is incremental — "each
/// reasoning detail chunk is sent as it becomes available", "the complete
/// reasoning sequence is built by concatenating all chunks in order" — so a
/// fragment for a known key is concatenated onto the stored entry rather
/// than replacing it. The key is the strongest identity the entry carries:
/// its `index`, else its documented unique `id` ("Unique identifier for the
/// reasoning detail"; `index` is optional, so two distinct single-entry
/// chunks would otherwise both land on array position 0 and the merge keeps
/// the first entry's nonempty fields — the second entry would be silently
/// lost), else its position in the incoming array for entries carrying
/// neither. Key spaces are prefixed apart so an id can never collide with
/// an index or position key. A `type` key would collide two same-type
/// entries into one. The concatenation is unconditional: a fragment that
/// happens to repeat or extend the stored text is still a fragment, and
/// guessing "cumulative re-send" from content would silently drop
/// legitimate increments. Capture runs on the OpenRouter route only, so
/// cumulative producers like MiniMax's reasoning_split stream never reach
/// this buffer (their display path keeps its own prefix handling), and
/// fields the fragment carries that the entry still lacks — a signature
/// trailing the text, an id, a format — are filled in.
#[derive(Default)]
pub(super) struct ReasoningDetailsBuffer {
    order: Vec<String>,
    entries: HashMap<String, Value>,
}

impl ReasoningDetailsBuffer {
    /// Absorb one chunk's entries; returns true when the snapshot changed.
    fn absorb(&mut self, details: &[Value]) -> bool {
        let mut changed = false;
        for (position, entry) in replayable_reasoning_details(details)
            .into_iter()
            .enumerate()
        {
            let key = entry
                .get("index")
                .and_then(Value::as_u64)
                .map(|index| index.to_string())
                .or_else(|| {
                    entry
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(|id| format!("id:{id}"))
                })
                .unwrap_or_else(|| format!("_arr{position}"));
            if !self.order.contains(&key) {
                self.order.push(key.clone());
                self.entries.insert(key, entry);
                changed = true;
            } else if merge_reasoning_detail_entry(
                self.entries.get_mut(&key).expect("key is present in order"),
                &entry,
            ) {
                changed = true;
            }
        }
        changed
    }

    /// Entries in first-seen order, fragment texts concatenated in arrival
    /// order.
    fn snapshot(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|key| self.entries.get(key).cloned())
            .collect()
    }
}

#[cfg(test)]
pub(super) fn parse_chat_message(payload: &Value) -> Result<MessageResponse> {
    parse_chat_message_for_route(payload, ApiProvider::Openai, "")
}

#[cfg(test)]
fn parse_chat_message_for_route(
    payload: &Value,
    provider: ApiProvider,
    base_url: &str,
) -> Result<MessageResponse> {
    parse_chat_message_for_route_with_owners(payload, provider, base_url, None)
}

/// Give a duplicated blocking-response tool-call id a unique wire spelling.
///
/// The first occurrence keeps the model's id verbatim; every later occurrence
/// gets `{id}#{n}` for the smallest free `n`. The renamed id is carried on
/// the `ToolUse` block itself, so the engine's tool result and the
/// malformed-arguments provenance map follow the same spelling and the
/// follow-up request stays well-formed (tool results paired with tool calls)
/// instead of losing the whole round to the orphan-stripping safety net.
fn moonshot_unique_tool_call_id(
    raw_id: &str,
    seen: &mut std::collections::HashSet<String>,
) -> String {
    if seen.insert(raw_id.to_string()) {
        return raw_id.to_string();
    }
    let mut suffix = 1usize;
    loop {
        let candidate = format!("{raw_id}#{suffix}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn parse_chat_message_for_route_with_owners(
    payload: &Value,
    provider: ApiProvider,
    base_url: &str,
    response_tool_owners: Option<&std::collections::HashMap<String, String>>,
) -> Result<MessageResponse> {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl")
        .to_string();
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let choices = payload
        .get("choices")
        .and_then(Value::as_array)
        .context("Chat API response missing choices")?;
    let choice = choices
        .first()
        .context("Chat API response missing first choice")?;
    let message = choice
        .get("message")
        .context("Chat API response missing message")?;

    let mut content_blocks = Vec::new();
    // OpenRouter structured reasoning (`reasoning.text` with signatures,
    // `reasoning.encrypted` payloads) must round-trip verbatim for tool-call
    // continuity; the joined text alone cannot carry it. Store the raw
    // entries only on OpenRouter routes — every other dialect must never
    // see the field.
    let openrouter_reasoning_details = if provider == ApiProvider::Openrouter {
        message
            .get("reasoning_details")
            .and_then(Value::as_array)
            .map(|details| replayable_reasoning_details(details))
            .filter(|details| !details.is_empty())
    } else {
        None
    };
    if let Some(reasoning) =
        reasoning_message_text(message).filter(|reasoning| !reasoning.trim().is_empty())
    {
        content_blocks.push(ContentBlock::Thinking {
            signature: None,
            state: None,
            redacted_data: None,
            reasoning_details: openrouter_reasoning_details.clone(),
            thinking: reasoning.to_string(),
        });
    } else if let Some(details) = openrouter_reasoning_details {
        // Encrypted-only details with no readable text (hidden-CoT models
        // behind OpenRouter): the payload is the only reasoning continuity
        // this turn has, so materialize the block around it.
        content_blocks.push(ContentBlock::Thinking {
            signature: None,
            state: None,
            redacted_data: None,
            reasoning_details: Some(details),
            thinking: String::new(),
        });
    }
    let (mistral_thinking, mistral_text) = if is_exact_mistral_chat_route(provider, base_url) {
        extract_mistral_polymorphic_content(message)
    } else {
        (None, None)
    };
    if let Some(thinking) = mistral_thinking.filter(|s| !s.trim().is_empty()) {
        content_blocks.push(ContentBlock::Thinking {
            signature: None,
            state: None,
            redacted_data: None,
            reasoning_details: None,
            thinking,
        });
    }
    if let Some(text) = mistral_text.filter(|s| !s.trim().is_empty()) {
        content_blocks.push(ContentBlock::Text {
            text,
            cache_control: None,
        });
    } else if let Some(text) = message.get("content").and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        content_blocks.push(ContentBlock::Text {
            text: text.to_string(),
            cache_control: None,
        });
    }

    // Counted across the message's calls so the failure stays per-tool and
    // the diagnostic stays one bounded warn (mirrors the replay warn and the
    // malformed-arguments sentinel philosophy).
    let mut unowned_response_tools = 0usize;
    // Per-tool-use provenance for every malformed-arguments sentinel minted
    // below; shipped on the response so the blocking executor refuses by
    // recorded fact rather than argument shape (round-16 review).
    let mut malformed_tool_arguments: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    // Wire ids already claimed by an earlier call in THIS response. Two calls
    // sharing an id cannot both pair with a tool result on the follow-up
    // request: the second result is dropped as an unknown `tool_call_id`,
    // the orphaned `tool_calls` entry is then stripped with its whole
    // assistant message, and the model receives zero feedback for a round
    // that did execute or was refused (round-19 review).
    let mut seen_tool_call_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (call_index, call) in tool_calls.iter().enumerate() {
            // The streaming twin already gives an id-less call a
            // per-block fallback id; a constant `"tool_call"` here made
            // two id-less calls in one blocking response collide, routing
            // both tool results to the first block (round-11 review).
            let fallback_id = format!("tool_call_{call_index}");
            let raw_id = call
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(&fallback_id);
            // Moonshot-only: the inbound resilience this lane already applies
            // per tool. A duplicate id keeps its FIRST occurrence verbatim and
            // gives every later occurrence a unique derived id, so each call
            // stays pairable with its own result and the malformed-arguments
            // provenance map below keys the right call. Other providers keep
            // their existing contract unchanged.
            let id = if provider == ApiProvider::Moonshot {
                moonshot_unique_tool_call_id(raw_id, &mut seen_tool_call_ids)
            } else {
                raw_id.to_string()
            };
            let function = call.get("function");
            let name = tool_name_or_fallback(
                function.and_then(|f| f.get("name")).and_then(Value::as_str),
                &id,
                "Non-streaming response",
            );
            let arguments = if provider == ApiProvider::Moonshot {
                let raw = function
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                // One malformed call must not discard valid sibling calls the
                // way the early `?` did: keep the call with the shared
                // malformed-arguments sentinel so the per-tool error path can
                // surface it and the model can recover (review 4689524205).
                // The sentinel is recorded OUT-OF-BAND per tool_use id: any
                // in-band marker the decoder can mint, a legitimate model
                // call can emit identically, so the blocking executor (the
                // subagent child loop) must consult this map instead of
                // guessing from the argument shape (round-16 review).
                match serde_json::from_str::<Value>(raw) {
                    Ok(value) if value.is_object() => value,
                    Ok(value) => {
                        let encoded = value.to_string();
                        malformed_tool_arguments.insert(
                            id.clone(),
                            format!(
                                "malformed tool arguments from model: expected a JSON object, got {}",
                                crate::core::engine::bounded_raw_arguments_excerpt(&encoded)
                            ),
                        );
                        crate::core::engine::malformed_tool_arguments_sentinel(&encoded)
                    }
                    Err(_) => {
                        malformed_tool_arguments.insert(
                            id.clone(),
                            format!(
                                "malformed tool arguments from model: expected a JSON object, got {}",
                                crate::core::engine::bounded_raw_arguments_excerpt(raw)
                            ),
                        );
                        crate::core::engine::malformed_tool_arguments_sentinel(raw)
                    }
                }
            } else {
                function
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .map(|raw| {
                        // Malformed non-JSON arguments stay a string input for
                        // non-Moonshot providers, but must be bounded like the
                        // Moonshot sentinel: the blocking child loop stores
                        // this value in assistant history, checkpoints, and
                        // replayed requests, so a hostile multi-megabyte
                        // buffer would flood all three. Small payloads stay
                        // verbatim; oversized ones keep a 4 KiB char-boundary
                        // prefix plus the byte-count receipt. The repair ladder
                        // (`arg_repair::MAX_ARG_LEN` 1 MiB) only runs in the
                        // streaming `parse_tool_input`, never on this blocking
                        // fallback, so clamping here loses no repairable input.
                        serde_json::from_str(raw).unwrap_or_else(|_| {
                            Value::String(
                                crate::core::engine::bounded_malformed_tool_arguments_payload(raw),
                            )
                        })
                    })
                    .unwrap_or(Value::Null)
            };
            let caller = call.get("caller").and_then(|v| {
                v.get("type")
                    .and_then(Value::as_str)
                    .map(|caller_type| ToolCaller {
                        caller_type: caller_type.to_string(),
                        tool_id: v
                            .get("tool_id")
                            .and_then(Value::as_str)
                            .map(std::string::ToString::to_string),
                    })
            });

            // An empty string is no signature; storing Some("") would both
            // replay `extra_content.google.thought_signature: ""` and block a
            // real signature captured later for the same call.
            let thought_signature = call
                .pointer("/extra_content/google/thought_signature")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            // INBOUND resilience for a contract-violating model output is
            // per-tool, mirroring the malformed-arguments sentinel above: a
            // name this request's owner map cannot resolve keeps its block
            // and the model can recover same-turn. The identity stored is the
            // CANONICAL DECODE whenever the spelling decodes — keeping the
            // raw wire spelling would let a dash-carrying raw twin
            // (`foo--bar` is a legal registry identity whose own wire form is
            // `foo----bar`) exact-match a different handler in the engine's
            // registry lookup; the decoded identity is what base's dispatch
            // saw, so a dropped-but-active tool still executes its denoted
            // handler and a name that resolves to nothing reports the
            // standard unknown-tool error (round-10 review). Only a
            // non-canonical spelling keeps its raw form. OUTBOUND enforcement
            // (our request's pattern/length/collision checks) stays strict in
            // `moonshot_response_tool_owners`; the early `?` here used to
            // fail the whole message parse instead.
            let name = if let Some(owners) = response_tool_owners {
                match moonshot_response_tool_name(&name, owners) {
                    Ok(name) => name,
                    Err(_) => {
                        unowned_response_tools += 1;
                        try_from_api_tool_name(&name).unwrap_or(name)
                    }
                }
            } else {
                from_api_tool_name(&name)
            };
            content_blocks.push(ContentBlock::ToolUse {
                id,
                name,
                input: arguments,
                caller,
                thought_signature,
            });
        }
    }
    if unowned_response_tools > 0 {
        crate::logging::warn(format!(
            "Moonshot response contains {unowned_response_tools} tool call(s) naming tools this request did not offer; the block is carried with its canonical identity so dispatch resolves each like any other response name (an unresolved name reports the standard unknown-tool error)"
        ));
    }

    let usage = parse_usage(payload.get("usage"));

    Ok(MessageResponse {
        malformed_tool_arguments: (!malformed_tool_arguments.is_empty())
            .then_some(malformed_tool_arguments),
        id,
        r#type: "message".to_string(),
        role: "assistant".to_string(),
        content: content_blocks,
        model,
        stop_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        stop_sequence: None,
        container: None,
        usage,
    })
}

#[derive(Debug, Default)]
struct InlineReasoningTagState {
    inside_think: bool,
    pending: String,
}

#[derive(Debug, PartialEq, Eq)]
enum ReasoningSegment {
    Text(String),
    Thinking(String),
}

fn inline_reasoning_segments(
    content: &str,
    state: &mut InlineReasoningTagState,
    flush: bool,
) -> Vec<ReasoningSegment> {
    state.pending.push_str(content);
    let mut segments = Vec::new();

    loop {
        if state.pending.is_empty() {
            break;
        }

        if state.inside_think {
            if let Some(close_at) = state.pending.find("</think>") {
                push_reasoning_segment(
                    &mut segments,
                    ReasoningSegment::Thinking(state.pending[..close_at].to_string()),
                );
                state.pending.drain(..close_at + "</think>".len());
                state.inside_think = false;
                continue;
            }

            let hold_len = if flush {
                0
            } else {
                trailing_tag_prefix_len(&state.pending, "</think>")
            };
            let emit_len = state.pending.len().saturating_sub(hold_len);
            if emit_len > 0 {
                push_reasoning_segment(
                    &mut segments,
                    ReasoningSegment::Thinking(state.pending[..emit_len].to_string()),
                );
                state.pending.drain(..emit_len);
            }
            break;
        }

        if let Some(open_at) = state.pending.find("<think>") {
            push_reasoning_segment(
                &mut segments,
                ReasoningSegment::Text(state.pending[..open_at].to_string()),
            );
            state.pending.drain(..open_at + "<think>".len());
            state.inside_think = true;
            continue;
        }

        let hold_len = if flush {
            0
        } else {
            trailing_tag_prefix_len(&state.pending, "<think>")
        };
        let emit_len = state.pending.len().saturating_sub(hold_len);
        if emit_len > 0 {
            push_reasoning_segment(
                &mut segments,
                ReasoningSegment::Text(state.pending[..emit_len].to_string()),
            );
            state.pending.drain(..emit_len);
        }
        break;
    }

    segments
}

fn trailing_tag_prefix_len(content: &str, tag: &str) -> usize {
    let max_len = tag.len().min(content.len());
    for len in (1..=max_len).rev() {
        let start = content.len() - len;
        if content.is_char_boundary(start) && tag.starts_with(&content[start..]) {
            return len;
        }
    }
    0
}

fn push_reasoning_segment(segments: &mut Vec<ReasoningSegment>, segment: ReasoningSegment) {
    match &segment {
        ReasoningSegment::Text(text) | ReasoningSegment::Thinking(text) if text.is_empty() => {}
        _ => segments.push(segment),
    }
}

fn push_text_delta(
    events: &mut Vec<StreamEvent>,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    text: String,
) {
    if *thinking_started {
        events.push(StreamEvent::ContentBlockStop {
            index: *content_index,
        });
        *content_index += 1;
        *thinking_started = false;
    }
    if !*text_started {
        events.push(StreamEvent::ContentBlockStart {
            index: *content_index,
            content_block: ContentBlockStart::Text {
                text: String::new(),
            },
        });
        *text_started = true;
    }
    events.push(StreamEvent::ContentBlockDelta {
        index: *content_index,
        delta: Delta::TextDelta { text },
    });
}

fn push_thinking_delta(
    events: &mut Vec<StreamEvent>,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    thinking: String,
) {
    if *text_started {
        events.push(StreamEvent::ContentBlockStop {
            index: *content_index,
        });
        *content_index += 1;
        *text_started = false;
    }
    if !*thinking_started {
        events.push(StreamEvent::ContentBlockStart {
            index: *content_index,
            content_block: ContentBlockStart::Thinking {
                thinking: String::new(),
            },
        });
        *thinking_started = true;
    }
    events.push(StreamEvent::ContentBlockDelta {
        index: *content_index,
        delta: Delta::ThinkingDelta { thinking },
    });
}

// === SSE Chunk Parser ===

enum SseDataFrame {
    Done,
    Events(Vec<StreamEvent>),
}

// The six `&mut` streaming-state fields plus the style flag are a deliberate,
// shared parser-state set (mirrored by `parse_sse_chunk*`); bundling them into a
// struct would only add reborrow noise on this hot SSE path.
// `parse_sse_data_frame` keeps that exact signature for the shared
// stream-decoder tests; the production stream loop uses the `_counted` variant
// below so Moonshot INBOUND pass-throughs can be counted per stream.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn parse_sse_data_frame(
    data: &str,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    tool_indices: &mut std::collections::HashMap<u32, u32>,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
    reasoning_details_buffer: &mut ReasoningDetailsBuffer,
    capture_reasoning_details: bool,
    inline_reasoning_tags: &mut InlineReasoningTagState,
    reasoning_stream_style: ReasoningStreamStyle,
    response_tool_owners: Option<&std::collections::HashMap<String, String>>,
) -> SseDataFrame {
    let mut unowned_response_tools = 0usize;
    parse_sse_data_frame_counted(
        data,
        content_index,
        text_started,
        thinking_started,
        tool_indices,
        reasoning_detail_buffers,
        reasoning_details_buffer,
        capture_reasoning_details,
        inline_reasoning_tags,
        reasoning_stream_style,
        response_tool_owners,
        &mut unowned_response_tools,
    )
}

// Same deliberate shared parser-state set as `parse_sse_data_frame`, plus the
// Moonshot-only per-stream counter for unowned response tool names (INBOUND
// pass-throughs; see `moonshot_response_tool_name`).
#[allow(clippy::too_many_arguments)]
fn parse_sse_data_frame_counted(
    data: &str,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    tool_indices: &mut std::collections::HashMap<u32, u32>,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
    reasoning_details_buffer: &mut ReasoningDetailsBuffer,
    capture_reasoning_details: bool,
    inline_reasoning_tags: &mut InlineReasoningTagState,
    reasoning_stream_style: ReasoningStreamStyle,
    response_tool_owners: Option<&std::collections::HashMap<String, String>>,
    moonshot_unowned_response_tools: &mut usize,
) -> SseDataFrame {
    if data.trim() == "[DONE]" {
        return SseDataFrame::Done;
    }
    let events = serde_json::from_str::<Value>(data).map_or_else(
        |_| {
            // A frame that is neither `[DONE]` nor valid JSON carries no
            // events, but dropping it silently also hides the true cause of
            // a later premature close or malformed-arguments receipt. Log a
            // bounded prefix at debug so diagnostics can name the frame
            // (round-16 review).
            tracing::debug!(
                bytes = data.len(),
                prefix = %data.chars().take(120).collect::<String>(),
                "dropping a non-JSON SSE data frame"
            );
            Vec::new()
        },
        |chunk_json| {
            parse_sse_chunk_with_reasoning_style_owners_counted(
                &chunk_json,
                content_index,
                text_started,
                thinking_started,
                tool_indices,
                reasoning_detail_buffers,
                reasoning_details_buffer,
                capture_reasoning_details,
                inline_reasoning_tags,
                reasoning_stream_style,
                response_tool_owners,
                moonshot_unowned_response_tools,
            )
        },
    );
    SseDataFrame::Events(events)
}

/// Bound an in-band provider error frame's message text to the HTTP-status
/// error-body budget, and strip the control characters (terminal escape
/// sequences, bidi/format controls included) a hostile or broken provider
/// can inject into logs and the error surface: the frame is
/// provider-controlled and previously flowed into logs, the error event,
/// and the saved turn outcome both unbounded and unsanitized, inconsistent
/// with the bounded status-path siblings (round-6 review; the character
/// strip is the round-14 review's addition — the size bound alone still
/// let `ESC ]0;pwned BEL` through).
fn bounded_frame_message(message: &str) -> String {
    let mut bounded: String = message
        .chars()
        .filter(|character| {
            !character.is_control() && !crate::core::events::is_bidi_format_control(*character)
        })
        .collect();
    if bounded.len() > ERROR_BODY_MAX_BYTES {
        let mut bound = ERROR_BODY_MAX_BYTES;
        while bound > 0 && !bounded.is_char_boundary(bound) {
            bound -= 1;
        }
        bounded.truncate(bound);
        bounded.push('\u{2026}');
    }
    bounded
}

/// Parse a single SSE chunk from the Chat Completions streaming API into
/// our internal `StreamEvent` representation.
///
/// The parameters are the per-stream parse threads themselves (`&mut` state
/// plus two route flags); threading them through a struct would only move
/// the same count behind a field access, so the lint is allowed explicitly.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_sse_chunk(
    chunk: &Value,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    tool_indices: &mut std::collections::HashMap<u32, u32>,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
    reasoning_details_buffer: &mut ReasoningDetailsBuffer,
    capture_reasoning_details: bool,
    is_reasoning_model: bool,
) -> Vec<StreamEvent> {
    let mut inline_reasoning_tags = InlineReasoningTagState::default();
    let reasoning_stream_style = if is_reasoning_model {
        ReasoningStreamStyle::SeparateField
    } else {
        ReasoningStreamStyle::None
    };
    parse_sse_chunk_with_reasoning_style(
        chunk,
        content_index,
        text_started,
        thinking_started,
        tool_indices,
        reasoning_detail_buffers,
        reasoning_details_buffer,
        capture_reasoning_details,
        &mut inline_reasoning_tags,
        reasoning_stream_style,
    )
}

// Same deliberate shared parser-state set as `parse_sse_data_frame`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn parse_sse_chunk_with_reasoning_style(
    chunk: &Value,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    tool_indices: &mut std::collections::HashMap<u32, u32>,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
    reasoning_details_buffer: &mut ReasoningDetailsBuffer,
    capture_reasoning_details: bool,
    inline_reasoning_tags: &mut InlineReasoningTagState,
    reasoning_stream_style: ReasoningStreamStyle,
) -> Vec<StreamEvent> {
    parse_sse_chunk_with_reasoning_style_and_owners(
        chunk,
        content_index,
        text_started,
        thinking_started,
        tool_indices,
        reasoning_detail_buffers,
        reasoning_details_buffer,
        capture_reasoning_details,
        inline_reasoning_tags,
        reasoning_stream_style,
        None,
    )
}

// Wrapper keeps the historical signature for tests; production streams
// use the counted variant so pass-throughs count once per stream.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn parse_sse_chunk_with_reasoning_style_and_owners(
    chunk: &Value,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    tool_indices: &mut std::collections::HashMap<u32, u32>,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
    reasoning_details_buffer: &mut ReasoningDetailsBuffer,
    capture_reasoning_details: bool,
    inline_reasoning_tags: &mut InlineReasoningTagState,
    reasoning_stream_style: ReasoningStreamStyle,
    response_tool_owners: Option<&std::collections::HashMap<String, String>>,
) -> Vec<StreamEvent> {
    let mut unowned_response_tools = 0usize;
    parse_sse_chunk_with_reasoning_style_owners_counted(
        chunk,
        content_index,
        text_started,
        thinking_started,
        tool_indices,
        reasoning_detail_buffers,
        reasoning_details_buffer,
        capture_reasoning_details,
        inline_reasoning_tags,
        reasoning_stream_style,
        response_tool_owners,
        &mut unowned_response_tools,
    )
}

// Same deliberate shared parser-state set as `parse_sse_chunk*`, plus the
// Moonshot-only per-stream counter for unowned response tool names (INBOUND
// pass-throughs; see `moonshot_response_tool_name`).
#[allow(clippy::too_many_arguments)]
fn parse_sse_chunk_with_reasoning_style_owners_counted(
    chunk: &Value,
    content_index: &mut u32,
    text_started: &mut bool,
    thinking_started: &mut bool,
    tool_indices: &mut std::collections::HashMap<u32, u32>,
    reasoning_detail_buffers: &mut std::collections::HashMap<u32, String>,
    reasoning_details_buffer: &mut ReasoningDetailsBuffer,
    capture_reasoning_details: bool,
    inline_reasoning_tags: &mut InlineReasoningTagState,
    reasoning_stream_style: ReasoningStreamStyle,
    response_tool_owners: Option<&std::collections::HashMap<String, String>>,
    moonshot_unowned_response_tools: &mut usize,
) -> Vec<StreamEvent> {
    let mut events = Vec::new();

    // OpenAI-compatible providers surface mid-stream failures as a chunk-level
    // `error` object (sometimes with `type: "error"`), delivered before
    // `[DONE]`. Silently dropping it turned rate-limit / context-length /
    // server errors into a truncated turn that looked successful — the frame
    // is now surfaced through the same `StreamEvent::Error` contract the
    // Anthropic path uses (#3014, ops R3).
    if let Some(error) = chunk.get("error") {
        // The frame is provider-controlled and flows into logs, the error
        // event, and the saved turn outcome — bound its message text to the
        // same budget as the HTTP-status error bodies instead of carrying
        // the frame verbatim (round-6 review; the engine surfaces only the
        // `message` field).
        let error = match error {
            Value::Object(object) => {
                let mut bounded = object.clone();
                if let Some(Value::String(message)) = bounded.get_mut("message") {
                    *message = bounded_frame_message(message);
                }
                Value::Object(bounded)
            }
            Value::String(message) => {
                serde_json::json!({ "message": bounded_frame_message(message) })
            }
            _ => serde_json::json!({ "message": "provider stream error" }),
        };
        events.push(StreamEvent::Error { error });
        return events;
    }

    let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
        // Usage-only chunk (sent at end with stream_options)
        if let Some(usage_val) = chunk.get("usage") {
            let usage = parse_usage(Some(usage_val));
            events.push(StreamEvent::MessageDelta {
                delta: MessageDelta {
                    stop_reason: None,
                    stop_sequence: None,
                },
                usage: Some(usage),
            });
        }
        return events;
    };

    if choices.is_empty() {
        if let Some(usage_val) = chunk.get("usage") {
            let usage = parse_usage(Some(usage_val));
            events.push(StreamEvent::MessageDelta {
                delta: MessageDelta {
                    stop_reason: None,
                    stop_sequence: None,
                },
                usage: Some(usage),
            });
        }
        return events;
    }

    for choice in choices {
        let choice_index = choice.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let delta = choice.get("delta");
        let finish_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string);

        if let Some(delta) = delta {
            let reasoning_text = reasoning_delta(delta, choice_index, reasoning_detail_buffers)
                .filter(|s| !s.is_empty());
            // Mistral la Plateforme streams reasoning as a polymorphic
            // `delta.content` value: an array of typed {type: thinking|text}
            // blocks while thinking, then a plain string once the final
            // answer starts. Flatten thinking sub-blocks into a single
            // reasoning delta and treat text sub-blocks as normal content
            // before the shared string fallback below.
            let (mistral_thinking, mistral_text) =
                if reasoning_stream_style == ReasoningStreamStyle::MistralBlocks {
                    extract_mistral_polymorphic_content(delta)
                } else {
                    (None, None)
                };
            if let Some(reasoning) = mistral_thinking.as_deref() {
                push_thinking_delta(
                    &mut events,
                    content_index,
                    text_started,
                    thinking_started,
                    reasoning.to_string(),
                );
            }
            let content_text = mistral_text.or_else(|| {
                delta
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });

            // Handle reasoning_content / reasoning thinking deltas.
            if reasoning_stream_style == ReasoningStreamStyle::SeparateField
                && let Some(reasoning) = reasoning_text.as_deref()
            {
                push_thinking_delta(
                    &mut events,
                    content_index,
                    text_started,
                    thinking_started,
                    reasoning.to_string(),
                );
            }

            // OpenRouter structured reasoning: carry the raw
            // `delta.reasoning_details` entries verbatim alongside the
            // joined text delta. The snapshot rides the same thinking block
            // index as the text deltas; the engine keeps only the last
            // snapshot per block, which is the most complete version
            // OpenRouter sent. Capture is wired per route (OpenRouter only);
            // `capture_reasoning_details` is false everywhere else.
            if capture_reasoning_details
                && let Some(details) = delta.get("reasoning_details").and_then(Value::as_array)
                && reasoning_details_buffer.absorb(details)
            {
                events.push(StreamEvent::ContentBlockDelta {
                    index: *content_index,
                    delta: Delta::ReasoningDetailsDelta {
                        details: reasoning_details_buffer.snapshot(),
                    },
                });
            }

            // Generic OpenAI-compatible proxies sometimes stream answer text
            // in `reasoning_content`. If this route is configured with no
            // reasoning semantics, render that field as normal text when no
            // `content` delta is present.
            match (content_text, reasoning_stream_style) {
                (Some(content), ReasoningStreamStyle::InlineTags) => {
                    for segment in inline_reasoning_segments(&content, inline_reasoning_tags, false)
                    {
                        match segment {
                            ReasoningSegment::Text(text) => push_text_delta(
                                &mut events,
                                content_index,
                                text_started,
                                thinking_started,
                                text,
                            ),
                            ReasoningSegment::Thinking(thinking) => push_thinking_delta(
                                &mut events,
                                content_index,
                                text_started,
                                thinking_started,
                                thinking,
                            ),
                        }
                    }
                }
                (Some(content), _) => push_text_delta(
                    &mut events,
                    content_index,
                    text_started,
                    thinking_started,
                    content,
                ),
                (None, ReasoningStreamStyle::None) => {
                    if let Some(content) = reasoning_text {
                        push_text_delta(
                            &mut events,
                            content_index,
                            text_started,
                            thinking_started,
                            content,
                        );
                    }
                }
                (None, _) => {}
            }

            // Handle tool calls
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tool_calls {
                    let tc_index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let tool_block_index = match tool_indices.entry(tc_index) {
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            let block_index = *entry.get();
                            // A thought signature can arrive on a continuation
                            // chunk of the same tool call (some gateways split
                            // the signed chunk from the one that opens the
                            // call); capture it instead of dropping it with
                            // the rest of the non-start fields. The official
                            // compat route also signs the chunk-level
                            // `delta.extra_content` on the pre-tool text part
                            // (observed shapes; Google's current docs no
                            // longer spell out the streaming placement —
                            // their thought-signature page is a stub — so
                            // treat both forms as best-effort).
                            // Known limit: that chunk-level form is only read
                            // when the same delta also carries the `tool_calls`
                            // entry. A signature emitted exclusively on an
                            // earlier text-only chunk is not buffered here —
                            // the validator then fails closed with its
                            // diagnostic instead of replaying a call Google
                            // would reject unsigned.
                            if let Some(signature) = tool_call_thought_signature(tc, delta)
                                .filter(|value| !value.is_empty())
                            {
                                events.push(StreamEvent::ContentBlockDelta {
                                    index: block_index,
                                    delta: Delta::ToolThoughtSignatureDelta {
                                        signature: signature.to_string(),
                                    },
                                });
                            }
                            block_index
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            // Close text block if transitioning to tool use
                            if *text_started {
                                events.push(StreamEvent::ContentBlockStop {
                                    index: *content_index,
                                });
                                *content_index += 1;
                                *text_started = false;
                            }
                            if *thinking_started {
                                events.push(StreamEvent::ContentBlockStop {
                                    index: *content_index,
                                });
                                *content_index += 1;
                                *thinking_started = false;
                            }

                            let block_index = *content_index;
                            let id = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                // Some upstream gateways (and the responses-API
                                // bridge) elide the `id` on the first chunk of a
                                // tool call. Falling back to a constant string
                                // collides when the model emits parallel tool
                                // calls in the same delta — every call ended up
                                // with the same id and downstream tool-result
                                // routing matched the first one twice. Index by
                                // the content-block position to keep the
                                // fallback unique within the response.
                                .unwrap_or_else(|| format!("call_{block_index}"));
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str);
                            let name = tool_name_or_fallback(name, &id, "Streaming response chunk");
                            let caller = tc.get("caller").and_then(|v| {
                                v.get("type").and_then(Value::as_str).map(|caller_type| {
                                    ToolCaller {
                                        caller_type: caller_type.to_string(),
                                        tool_id: v
                                            .get("tool_id")
                                            .and_then(Value::as_str)
                                            .map(std::string::ToString::to_string),
                                    }
                                })
                            });

                            // Mirror the continuation-chunk path: an empty
                            // string is no signature. Storing Some("") here
                            // would win the engine's first-capture-wins race
                            // and drop the real signature when it arrives on
                            // a later chunk of the same tool call.
                            let thought_signature = tool_call_thought_signature(tc, delta)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string);
                            // INBOUND resilience for a contract-violating
                            // model output is per-tool, mirroring the
                            // malformed-args sentinel: a name this request's
                            // owner map cannot resolve keeps its block, and
                            // the identity stored is the CANONICAL DECODE
                            // whenever the spelling decodes — a raw
                            // dash-carrying twin could otherwise exact-match
                            // a different handler in the engine's registry
                            // lookup (round-10 review; the blocking twin
                            // carries the full note). The early Error event
                            // here used to fail the whole turn (the engine
                            // turns the first Error into a TurnFailure and
                            // drops sibling calls). OUTBOUND enforcement stays
                            // strict in `moonshot_response_tool_owners`.
                            let name = if let Some(owners) = response_tool_owners {
                                match moonshot_response_tool_name(&name, owners) {
                                    Ok(name) => name,
                                    Err(_) => {
                                        *moonshot_unowned_response_tools += 1;
                                        try_from_api_tool_name(&name).unwrap_or(name)
                                    }
                                }
                            } else {
                                from_api_tool_name(&name)
                            };
                            events.push(StreamEvent::ContentBlockStart {
                                index: block_index,
                                content_block: ContentBlockStart::ToolUse {
                                    id,
                                    name,
                                    input: json!({}),
                                    caller,
                                    thought_signature,
                                },
                            });
                            *content_index = (*content_index).saturating_add(1);
                            entry.insert(block_index);
                            block_index
                        }
                    };

                    // Stream tool call arguments
                    if let Some(args) = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        && !args.is_empty()
                    {
                        events.push(StreamEvent::ContentBlockDelta {
                            index: tool_block_index,
                            delta: Delta::InputJsonDelta {
                                partial_json: args.to_string(),
                            },
                        });
                    }
                }
            }
        }

        // Handle finish reason
        if let Some(reason) = finish_reason {
            if reasoning_stream_style == ReasoningStreamStyle::InlineTags {
                for segment in inline_reasoning_segments("", inline_reasoning_tags, true) {
                    match segment {
                        ReasoningSegment::Text(text) => push_text_delta(
                            &mut events,
                            content_index,
                            text_started,
                            thinking_started,
                            text,
                        ),
                        ReasoningSegment::Thinking(thinking) => push_thinking_delta(
                            &mut events,
                            content_index,
                            text_started,
                            thinking_started,
                            thinking,
                        ),
                    }
                }
            }
            // Close any open blocks
            if *text_started {
                events.push(StreamEvent::ContentBlockStop {
                    index: *content_index,
                });
                *text_started = false;
            }
            if *thinking_started {
                events.push(StreamEvent::ContentBlockStop {
                    index: *content_index,
                });
                *thinking_started = false;
            }
            // The response is terminal for this stream: advance the index so
            // a contract-violating delta after `finish_reason` cannot reopen
            // a just-stopped block's index and collide with the closed cell
            // (round-16 review). The mid-stream close sites already advance
            // on close; these terminal closes did not.
            *content_index += 1;
            // Close tool blocks
            let mut open_tool_indices: Vec<u32> =
                tool_indices.drain().map(|(_, idx)| idx).collect();
            open_tool_indices.sort_unstable();
            for tool_block_index in open_tool_indices {
                events.push(StreamEvent::ContentBlockStop {
                    index: tool_block_index,
                });
            }

            // Emit usage from the chunk if available
            let chunk_usage = chunk.get("usage").map(|u| parse_usage(Some(u)));
            events.push(StreamEvent::MessageDelta {
                delta: MessageDelta {
                    stop_reason: Some(reason),
                    stop_sequence: None,
                },
                usage: chunk_usage,
            });
        }
    }

    events
}

fn tool_name_or_fallback(name: Option<&str>, id: &str, source: &str) -> String {
    let trimmed = name.unwrap_or("").trim();
    if trimmed.is_empty() {
        logging::warn(format!(
            "{source} returned an empty tool name for call {id}; using unknown_tool"
        ));
        "unknown_tool".to_string()
    } else {
        trimmed.to_string()
    }
}

// === #103 Phase 1: stream-decode diagnostics ===================================

#[cfg(test)]
mod stream_diagnostics_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn bounded_frame_message_truncates_over_bound_multibyte_text_on_char_boundary() {
        // Round-7 review: the 512-byte raw-arguments excerpt has direct
        // truncation pins, but this helper's over-bound and split-character
        // paths did not — a naive byte-slice refactor would have passed the
        // suite. One emoji is 4 bytes, so the ASCII prefix length is chosen
        // to straddle the boundary mid-character.
        let message = format!("{}\u{1F600}\u{1F600}", "a".repeat(ERROR_BODY_MAX_BYTES - 2));
        let bounded = bounded_frame_message(&message);
        assert!(bounded.len() <= ERROR_BODY_MAX_BYTES + 3);
        assert!(
            bounded.ends_with('\u{2026}'),
            "over-bound text must gain an ellipsis"
        );
        assert!(bounded.is_char_boundary(bounded.len() - 3));
        let reparsed: serde_json::Value =
            serde_json::from_str(&format!("\"{bounded}\"")).expect("bounded text stays valid JSON");
        assert!(reparsed.is_string());
    }

    #[test]
    fn bounded_frame_message_strips_control_and_bidi_characters() {
        let hostile = "\u{1b}]0;pwned\u{7}start\n\u{202e}spoof\u{a0} end".to_string();
        let bounded = bounded_frame_message(&hostile);
        assert!(
            !bounded.chars().any(char::is_control),
            "control characters must not reach the error surface: {bounded:?}"
        );
        assert!(
            !bounded.contains('\u{202e}'),
            "bidi format controls must not reach the error surface"
        );
        // The strip removes the control framing (ESC/BEL/newline) but keeps
        // the provider's visible payload text around it.
        assert_eq!(bounded, "]0;pwnedstartspoof\u{a0} end");

        let clean = "provider error: upstream 500";
        assert_eq!(bounded_frame_message(clean), clean, "clean text unchanged");
    }

    #[test]
    fn bounded_frame_message_keeps_in_bound_text_verbatim_without_ellipsis() {
        let message = "provider error: upstream 500".to_string();
        assert_eq!(bounded_frame_message(&message), message);
        let exact = "x".repeat(ERROR_BODY_MAX_BYTES);
        assert_eq!(bounded_frame_message(&exact), exact);
    }

    #[test]
    fn stream_idle_timeout_reports_progress_and_timing() {
        let message = stream_idle_timeout_message(
            Duration::from_secs(240),
            8192,
            Duration::from_millis(73_500),
            Duration::from_millis(41_250),
        );

        assert_eq!(
            message,
            "SSE stream idle timeout after 240s — no data received \
             (bytes_received=8192, stream_age_ms=73500, ms_since_last_chunk=41250)"
        );
    }

    #[test]
    fn chat_completions_error_frames_surface_as_stream_events() {
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_buffers = std::collections::HashMap::new();
        for chunk in [
            json!({ "error": { "message": "rate limit exceeded", "type": "rate_limit_error" } }),
            json!({ "type": "error", "error": { "message": "context length exceeded" } }),
            json!({ "error": "server error" }),
        ] {
            let events = parse_sse_chunk(
                &chunk,
                &mut content_index,
                &mut text_started,
                &mut thinking_started,
                &mut tool_indices,
                &mut reasoning_buffers,
                &mut ReasoningDetailsBuffer::default(),
                false,
                false,
            );
            assert_eq!(
                events.len(),
                1,
                "a chunk-level error frame must not be swallowed ({chunk})"
            );
            match &events[0] {
                StreamEvent::Error { error } => assert!(
                    !error.is_null()
                        && (error.get("message").and_then(Value::as_str).is_some()
                            || error.is_string()),
                    "the provider error message must survive parsing: {error}"
                ),
                other => panic!("expected StreamEvent::Error, got {other:?}"),
            }
        }
        // A normal content chunk still parses as a delta after the error path.
        let deltas = parse_sse_chunk(
            &json!({"choices": [{"index": 0, "delta": {"content": "ok"}}]}),
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            false,
        );
        assert!(
            deltas.iter().any(|event| {
                matches!(
                    event,
                    StreamEvent::ContentBlockDelta {
                        delta: Delta::TextDelta { text }, ..
                    } if text == "ok"
                )
            }),
            "content deltas still parse: {deltas:?}"
        );
    }

    #[test]
    fn deepseek_thinking_omits_tool_choice() {
        let required_choice = json!("required");
        for effort in [
            None,
            Some("high"),
            Some("max"),
            Some("medium"),
            Some(""),
            Some("unknown"),
        ] {
            assert!(
                !should_send_tool_choice_for_chat(ApiProvider::Deepseek, effort, &required_choice),
                "DeepSeek thinking rejects required tool_choice for {effort:?}"
            );
            assert!(
                !should_send_tool_choice_for_chat(
                    ApiProvider::DeepseekCN,
                    effort,
                    &required_choice
                ),
                "DeepSeek CN thinking rejects required tool_choice for {effort:?}"
            );
        }

        for effort in [
            Some("off"),
            Some("disabled"),
            Some("none"),
            Some("false"),
            Some(" OFF "),
        ] {
            assert!(should_send_tool_choice_for_chat(
                ApiProvider::Deepseek,
                effort,
                &required_choice
            ));
            assert!(should_send_tool_choice_for_chat(
                ApiProvider::DeepseekCN,
                effort,
                &required_choice
            ));
        }
        for effort in [None, Some("high")] {
            for provider in [ApiProvider::Openrouter, ApiProvider::Openai] {
                assert!(should_send_tool_choice_for_chat(
                    provider,
                    effort,
                    &required_choice
                ));
            }
            assert!(should_send_tool_choice_for_chat(
                ApiProvider::Deepseek,
                effort,
                &json!("none")
            ));
            assert!(should_send_tool_choice_for_chat(
                ApiProvider::Deepseek,
                effort,
                &json!({"type": "none"})
            ));
            assert!(!should_send_tool_choice_for_chat(
                ApiProvider::DeepseekCN,
                effort,
                &json!("auto")
            ));
            assert!(!should_send_tool_choice_for_chat(
                ApiProvider::Deepseek,
                effort,
                &json!({"type": "auto"})
            ));
            assert!(!should_send_tool_choice_for_chat(
                ApiProvider::Deepseek,
                effort,
                &json!({"type": "function", "function": {"name": "probe"}})
            ));
        }
    }

    #[test]
    fn deepseek_tool_choice_wire_matches_explicit_thinking_disable() {
        let request_with_effort = |effort: Option<&str>| MessageRequest {
            model: "deepseek-chat".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "probe".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 64,
            system: None,
            tools: Some(vec![Tool {
                tool_type: Some("function".to_string()),
                name: "probe".to_string(),
                description: "Probe tool.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }),
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: None,
                cache_control: None,
            }]),
            tool_choice: Some(json!("required")),
            metadata: None,
            thinking: None,
            reasoning_effort: effort.map(str::to_owned),
            stream: None,
            temperature: None,
            top_p: None,
        };

        for effort in [None, Some("high"), Some("low"), Some("unknown")] {
            let body = build_chat_wire_body(
                &request_with_effort(effort),
                ApiProvider::Deepseek,
                "https://api.deepseek.com/beta",
                false,
            )
            .expect("DeepSeek wire body")
            .body;
            assert!(body.get("tool_choice").is_none(), "{effort:?}: {body}");
        }

        for effort in [Some("off"), Some("disabled"), Some("none"), Some("false")] {
            let body = build_chat_wire_body(
                &request_with_effort(effort),
                ApiProvider::Deepseek,
                "https://api.deepseek.com/beta",
                false,
            )
            .expect("DeepSeek wire body")
            .body;
            assert_eq!(body["tool_choice"], json!("required"), "{effort:?}");
            assert_eq!(body["thinking"], json!({"type": "disabled"}), "{effort:?}");
            assert!(body.get("reasoning_effort").is_none(), "{effort:?}");
        }

        let request_with = |effort: Option<&str>, choice: serde_json::Value| MessageRequest {
            tool_choice: Some(choice),
            reasoning_effort: effort.map(str::to_owned),
            ..request_with_effort(effort)
        };
        for effort in [None, Some("high")] {
            for choice in [json!("none"), json!({"type": "none"})] {
                let body = build_chat_wire_body(
                    &request_with(effort, choice.clone()),
                    ApiProvider::Deepseek,
                    "https://api.deepseek.com/beta",
                    false,
                )
                .expect("DeepSeek wire body")
                .body;
                assert_eq!(
                    body["tool_choice"],
                    json!("none"),
                    "{effort:?} {choice}: {body}"
                );
            }
            for suppressed in [
                json!("required"),
                json!("auto"),
                json!({"type": "auto"}),
                json!({"type": "function", "function": {"name": "probe"}}),
            ] {
                let body = build_chat_wire_body(
                    &request_with(effort, suppressed.clone()),
                    ApiProvider::Deepseek,
                    "https://api.deepseek.com/beta",
                    false,
                )
                .expect("DeepSeek wire body")
                .body;
                assert!(
                    body.get("tool_choice").is_none(),
                    "{effort:?} {suppressed}: {body}"
                );
            }
        }
        let padded_off = build_chat_wire_body(
            &request_with(Some(" OFF "), json!("required")),
            ApiProvider::Deepseek,
            "https://api.deepseek.com/beta",
            false,
        )
        .expect("DeepSeek wire body")
        .body;
        assert_eq!(padded_off["tool_choice"], json!("required"));
        assert_eq!(padded_off["thinking"], json!({"type": "disabled"}));
    }

    #[test]
    fn format_stream_headers_renders_all_fields_when_present() {
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", HeaderValue::from_static("gzip"));
        headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        headers.insert("connection", HeaderValue::from_static("keep-alive"));
        headers.insert("server", HeaderValue::from_static("openresty/1.25.3.1"));

        let rendered = format_stream_headers(&headers);
        // Order is fixed by FIELDS in the helper; assert each field appears.
        assert!(
            rendered.contains("content-encoding=gzip"),
            "got: {rendered}"
        );
        assert!(
            rendered.contains("transfer-encoding=chunked"),
            "got: {rendered}"
        );
        assert!(
            rendered.contains("connection=keep-alive"),
            "got: {rendered}"
        );
        assert!(
            rendered.contains("server=openresty/1.25.3.1"),
            "got: {rendered}"
        );
    }

    #[test]
    fn format_stream_headers_marks_missing_fields_as_absent() {
        // DeepSeek frequently omits content-encoding when not compressing.
        // The diagnostic must still produce a parseable line so log scrapers
        // don't lose the slot.
        let headers = HeaderMap::new();
        let rendered = format_stream_headers(&headers);
        assert!(
            rendered.contains("content-encoding=(absent)"),
            "missing field must be explicitly marked; got: {rendered}"
        );
        assert!(
            rendered.contains("transfer-encoding=(absent)"),
            "missing field must be explicitly marked; got: {rendered}"
        );
    }

    #[test]
    fn format_stream_headers_handles_non_ascii_value_gracefully() {
        // If a header value isn't UTF-8, `.to_str()` fails — we must not panic
        // and should still produce a parseable line.
        let mut headers = HeaderMap::new();
        // 0xFF is a valid byte but invalid UTF-8 start byte.
        headers.insert(
            "server",
            HeaderValue::from_bytes(b"\xff\xfemystery").expect("header value"),
        );
        let rendered = format_stream_headers(&headers);
        assert!(
            rendered.contains("server=(absent)"),
            "non-UTF8 header values fall back to (absent); got: {rendered}"
        );
    }
}

#[cfg(test)]
mod arcee_waf_message_encoding_tests {
    use super::build_chat_messages_for_request_and_provider;
    use crate::config::ApiProvider;
    use crate::models::{MessageRequest, SystemPrompt};
    use serde_json::Value;

    fn request_with_system(system: &str) -> MessageRequest {
        MessageRequest {
            model: "trinity-large-thinking".to_string(),
            messages: Vec::new(),
            max_tokens: 16,
            system: Some(SystemPrompt::Text(system.to_string())),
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

    fn decoded_content(content: &Value) -> String {
        if let Some(text) = content.as_str() {
            return text.to_string();
        }
        content
            .as_array()
            .expect("content parts")
            .iter()
            .map(|part| part.get("text").and_then(Value::as_str).expect("text part"))
            .collect()
    }

    #[test]
    fn arcee_splits_waf_trigger_without_changing_decoded_system_prompt() {
        let system = "Run calculations with `python -c 'print(1)'` when a tool is available.";
        let request = request_with_system(system);

        let messages = build_chat_messages_for_request_and_provider(&request, ApiProvider::Arcee);
        let content = &messages[0]["content"];

        assert!(
            content.is_array(),
            "Arcee system content with a WAF trigger should be encoded as text parts"
        );
        assert_eq!(decoded_content(content), system);
        let serialized = serde_json::to_string(&messages).expect("serialize messages");
        assert!(
            !serialized.contains("python -c"),
            "wire JSON should not contain the Cloudflare trigger contiguously: {serialized}"
        );
    }

    #[test]
    fn non_arcee_providers_keep_system_prompt_as_string() {
        let system = "Run calculations with `python -c 'print(1)'` when a tool is available.";
        let request = request_with_system(system);

        let messages = build_chat_messages_for_request_and_provider(&request, ApiProvider::Openai);

        assert_eq!(messages[0]["content"].as_str(), Some(system));
    }

    #[test]
    fn arcee_keeps_non_triggering_system_prompt_as_string() {
        let system = "Use read-only tools to inspect files before reporting results.";
        let request = request_with_system(system);

        let messages = build_chat_messages_for_request_and_provider(&request, ApiProvider::Arcee);

        assert_eq!(messages[0]["content"].as_str(), Some(system));
    }
}

#[cfg(test)]
mod minimax_reasoning_replay_tests {
    use super::{build_chat_messages_for_request_and_provider_and_route, build_chat_wire_body};
    use crate::config::{
        ApiProvider, DEFAULT_KIMI_CODE_BASE_URL, DEFAULT_MINIMAX_BASE_URL, DEFAULT_MINIMAX_MODEL,
        DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL, DEFAULT_MOONSHOT_BASE_URL, KIMI_CODE_K3_MODEL,
    };
    use crate::models::Role;
    use crate::models::{ContentBlock, Message, MessageRequest};

    fn request_with_assistant_thinking() -> MessageRequest {
        MessageRequest {
            model: DEFAULT_MINIMAX_MODEL.to_string(),
            messages: vec![Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "Inspect tool state".to_string(),
                        signature: None,
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::Text {
                        text: "Done.".to_string(),
                        cache_control: None,
                    },
                ],
            }],
            max_tokens: 16,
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

    #[test]
    fn minimax_official_route_replays_thinking_as_reasoning_content_only() {
        // MiniMax's own API reference (checked 2026-11-04) no longer
        // documents `reasoning_details` anywhere in the Chat Completions
        // request schema; their multi-turn contract is to echo
        // `reasoning_content` (or preserve `<think>` content) alongside
        // role:tool pairing. First-party endpoints must not receive the
        // synthesized field.
        let request = request_with_assistant_thinking();

        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Minimax,
            DEFAULT_MINIMAX_BASE_URL,
        );
        let assistant = &messages[0];

        assert_eq!(
            assistant
                .get("reasoning_content")
                .and_then(|value| value.as_str()),
            Some("Inspect tool state")
        );
        assert!(
            assistant.get("reasoning_details").is_none(),
            "the official endpoint dropped reasoning_details from its documented schema: {assistant}"
        );
    }

    #[test]
    fn minimax_bare_official_host_replays_thinking_as_reasoning_content_only() {
        // A bare official host has no `/v1` in the configured `base_url`, but
        // the transport appends `/v1` before dialing, so it reaches the same
        // first-party endpoint and must not receive the synthesized field
        // through either the prompt builder or the wire-body pass.
        let request = request_with_assistant_thinking();

        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Minimax,
            "https://api.minimax.io",
        );
        let assistant = &messages[0];

        assert_eq!(
            assistant
                .get("reasoning_content")
                .and_then(|value| value.as_str()),
            Some("Inspect tool state")
        );
        assert!(
            assistant.get("reasoning_details").is_none(),
            "the bare official host dials the official /v1 endpoint: {assistant}"
        );

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Minimax,
            "https://api.minimaxi.com/",
            false,
        )
        .expect("MiniMax wire body");
        for message in body.body["messages"].as_array().expect("messages array") {
            assert!(
                message.get("reasoning_details").is_none(),
                "wire body for the bare official host must not gain reasoning_details: {message}"
            );
        }
    }

    #[test]
    fn minimax_repeated_trailing_slash_host_dials_first_party_without_reasoning_details() {
        // The transport trims every trailing slash (`trim_end_matches('/')`)
        // before appending `/v1`, so `https://api.minimax.io//` reaches the
        // official endpoint. The route guards must therefore strip all
        // trailing slashes too (review 4539989149 / 4541485725): stripping
        // only one left this spelling classified as a gateway and mirrored
        // reasoning_details onto the first-party route.
        let request = request_with_assistant_thinking();

        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Minimax,
            "https://api.minimax.io//",
        );
        let assistant = &messages[0];
        assert!(
            assistant.get("reasoning_details").is_none(),
            "the repeated-slash official host dials the official /v1 endpoint: {assistant}"
        );

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Minimax,
            "https://api.minimaxi.com///",
            false,
        )
        .expect("MiniMax wire body");
        for message in body.body["messages"].as_array().expect("messages array") {
            assert!(
                message.get("reasoning_details").is_none(),
                "wire body for the repeated-slash official host must not gain reasoning_details: {message}"
            );
        }
    }

    #[test]
    fn minimax_gateway_route_still_mirrors_thinking_as_reasoning_details() {
        // The route stays user-configurable through the `[providers.minimax]`
        // `base_url` table override (or the global `CODEWHALE_BASE_URL` /
        // `--base-url` flags), so gateway dialects stay reachable through the
        // minimax provider slot; a gateway serving OpenRouter's MiniMax M2
        // page still documents the `reasoning_details` round-trip, so
        // non-official endpoints keep the mirror.
        let request = request_with_assistant_thinking();

        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Minimax,
            "https://gateway.example/v1",
        );
        let assistant = &messages[0];

        assert_eq!(
            assistant
                .get("reasoning_content")
                .and_then(|value| value.as_str()),
            Some("Inspect tool state")
        );
        assert_eq!(
            assistant
                .pointer("/reasoning_details/0/type")
                .and_then(|value| value.as_str()),
            Some("text")
        );
        assert_eq!(
            assistant
                .pointer("/reasoning_details/0/text")
                .and_then(|value| value.as_str()),
            Some("Inspect tool state")
        );
    }

    #[test]
    fn minimax_wire_body_on_official_route_carries_no_reasoning_details() {
        // The wire-body pass mirrors after the prompt builder; it must
        // respect the same first-party-vs-gateway split so a cached or
        // rebuilt body cannot reintroduce the field.
        let request = request_with_assistant_thinking();

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Minimax,
            DEFAULT_MINIMAX_BASE_URL,
            false,
        )
        .expect("MiniMax wire body");

        for message in body.body["messages"].as_array().expect("messages array") {
            assert!(
                message.get("reasoning_details").is_none(),
                "official endpoint must not receive synthesized reasoning_details: {message}"
            );
        }
    }

    #[test]
    fn kimi_code_k3_replays_thinking_only_on_the_exact_membership_route() {
        let mut request = request_with_assistant_thinking();
        request.model = KIMI_CODE_K3_MODEL.to_string();

        let exact = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Moonshot,
            DEFAULT_KIMI_CODE_BASE_URL,
        );
        assert_eq!(
            exact[0]
                .get("reasoning_content")
                .and_then(serde_json::Value::as_str),
            Some("Inspect tool state")
        );

        let neighbor = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Moonshot,
            DEFAULT_MOONSHOT_BASE_URL,
        );
        assert!(
            neighbor[0].get("reasoning_content").is_none(),
            "a generic Moonshot k3 identifier must not inherit Kimi Code replay"
        );
    }

    #[test]
    fn modelstudio_qwen38_wire_body_replays_no_historical_reasoning_across_tool_loop() {
        // One user handoff, one assistant Thinking + Text + ToolUse turn, and
        // its matching ToolResult. On the exact Model Studio route the
        // always-thinking qwen3.8 family must not receive historical
        // `reasoning_content`, while the handoff occurs exactly once and the
        // tool call id, arguments, and result stay intact.
        let mut request = request_with_assistant_thinking();
        request.model = "qwen3.8-max".to_string();
        request.messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "HANDOFF-SENTINEL: fix the widget.".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "stale thinking from the prior turn".to_string(),
                        signature: None,
                        state: None,
                        redacted_data: None,
                        reasoning_details: None,
                    },
                    ContentBlock::Text {
                        text: "I'll read the widget first.".to_string(),
                        cache_control: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_qwen38_001".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({ "path": "widget.rs" }),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_qwen38_001".to_string(),
                    content: "widget.rs: struct Widget { .. }".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];

        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::ModelstudioTokenPlan,
            DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL,
        );

        // The handoff occurs exactly once, as a plain user text message.
        let handoff_carriers: Vec<&serde_json::Value> = messages
            .iter()
            .filter(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("user")
                    && message
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|content| content.contains("HANDOFF-SENTINEL"))
            })
            .collect();
        assert_eq!(
            handoff_carriers.len(),
            1,
            "the handoff must appear in exactly one user message: {messages:?}"
        );

        // The assistant turn keeps its text and tool call, but no historical
        // reasoning_content for qwen3.8.
        let assistant = messages
            .iter()
            .find(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
            .expect("assistant message");
        assert_eq!(
            assistant.get("content").and_then(serde_json::Value::as_str),
            Some("I'll read the widget first.")
        );
        assert!(
            assistant.get("reasoning_content").is_none(),
            "qwen3.8 must not receive historical reasoning_content: {assistant:?}"
        );
        let tool_calls = assistant
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
            .expect("tool_calls array");
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0]["id"], serde_json::json!("call_qwen38_001"));
        assert_eq!(
            tool_calls[0].pointer("/function/name"),
            Some(&serde_json::json!("read"))
        );
        assert_eq!(
            tool_calls[0].pointer("/function/arguments"),
            Some(&serde_json::json!(r#"{"path":"widget.rs"}"#))
        );

        // The matching tool result rides along under its original id.
        let tool_result = messages
            .iter()
            .find(|message| message.get("role").and_then(serde_json::Value::as_str) == Some("tool"))
            .expect("tool result message");
        assert_eq!(
            tool_result.get("tool_call_id"),
            Some(&serde_json::json!("call_qwen38_001"))
        );
        assert_eq!(
            tool_result
                .get("content")
                .and_then(serde_json::Value::as_str),
            Some("widget.rs: struct Widget { .. }")
        );

        // Control: the same handoff/tool loop with a documented
        // preserve-thinking model replays its historical reasoning, proving
        // the strip above is model-gated, not route-gated.
        let mut preserve_request = request;
        preserve_request.model = "qwen3.7-plus".to_string();
        let preserve_messages = build_chat_messages_for_request_and_provider_and_route(
            &preserve_request,
            ApiProvider::ModelstudioTokenPlan,
            DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL,
        );
        let preserve_assistant = preserve_messages
            .iter()
            .find(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
            .expect("assistant message");
        assert_eq!(
            preserve_assistant
                .get("reasoning_content")
                .and_then(serde_json::Value::as_str),
            Some("stale thinking from the prior turn"),
            "documented preserve-thinking models keep replaying history"
        );
    }
}

#[cfg(test)]
mod openrouter_reasoning_details_tests {
    //! OpenRouter structured reasoning round-trip: the `reasoning_details`
    //! sequence is captured verbatim, replayed verbatim, and never leaks to
    //! another dialect (docs/use-cases/reasoning-tokens, re-checked 2026-10-08).

    use super::{build_chat_messages_for_request_and_provider, parse_chat_message_for_route};
    use crate::config::{ApiProvider, DEFAULT_OPENROUTER_MODEL};
    use crate::models::Role;
    use crate::models::{ContentBlock, Message, MessageRequest};
    use serde_json::{Value, json};

    fn details_entries() -> Vec<Value> {
        vec![
            json!({
                "type": "reasoning.text",
                "format": "anthropic-claude-v1",
                "index": 0,
                "text": "step one",
                "signature": "sha256:abc",
            }),
            json!({
                "type": "reasoning.encrypted",
                "format": "openai-responses-v1",
                "index": 1,
                "data": "opaque-blob",
            }),
        ]
    }

    fn request_with_details() -> MessageRequest {
        MessageRequest {
            model: DEFAULT_OPENROUTER_MODEL.to_string(),
            messages: vec![Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "step one".to_string(),
                        signature: None,
                        state: None,
                        redacted_data: None,
                        reasoning_details: Some(details_entries()),
                    },
                    ContentBlock::Text {
                        text: "Done.".to_string(),
                        cache_control: None,
                    },
                ],
            }],
            max_tokens: 16,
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

    #[test]
    fn openrouter_replays_details_verbatim_instead_of_reasoning_content() {
        let messages = build_chat_messages_for_request_and_provider(
            &request_with_details(),
            ApiProvider::Openrouter,
        );
        let assistant = &messages[0];
        assert_eq!(
            assistant.get("reasoning_details"),
            Some(&Value::Array(details_entries())),
            "the structured sequence must round-trip unmodified"
        );
        assert!(
            assistant.get("reasoning_content").is_none(),
            "a parallel reasoning_content field would present the same reasoning twice"
        );
    }

    #[test]
    fn other_routes_never_see_captured_details() {
        for provider in [ApiProvider::Openai, ApiProvider::Deepseek] {
            let messages =
                build_chat_messages_for_request_and_provider(&request_with_details(), provider);
            assert!(
                messages[0].get("reasoning_details").is_none(),
                "{provider:?} must not receive OpenRouter-owned details"
            );
        }
    }

    #[test]
    fn openrouter_effort_off_suppresses_details_replay() {
        let mut request = request_with_details();
        request.reasoning_effort = Some("off".to_string());
        let messages =
            build_chat_messages_for_request_and_provider(&request, ApiProvider::Openrouter);
        assert!(
            messages[0].get("reasoning_details").is_none(),
            "reasoning replay off must also drop structured details"
        );
    }

    #[test]
    fn openrouter_response_captures_details_and_filters_placeholders() {
        let payload = json!({
            "id": "or-1",
            "model": DEFAULT_OPENROUTER_MODEL,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Done.",
                    "reasoning": "step one",
                    "reasoning_details": [
                        {
                            "type": "reasoning.text",
                            "format": "anthropic-claude-v1",
                            "index": 0,
                            "text": "step one",
                            "signature": "sha256:abc",
                        },
                        {
                            "type": "reasoning.encrypted",
                            "format": "openai-responses-v1",
                            "index": 1,
                            "data": "[REDACTED]",
                        },
                        {
                            "type": "reasoning.encrypted",
                            "format": "openai-responses-v1",
                            "index": 2,
                            "data": "opaque-blob",
                        },
                    ],
                },
                "finish_reason": "stop",
            }],
        });
        let response =
            parse_chat_message_for_route(&payload, ApiProvider::Openrouter, "").expect("parse");
        let details = response
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Thinking {
                    reasoning_details, ..
                } => reasoning_details.clone(),
                _ => None,
            })
            .expect("details captured on the thinking block");
        assert_eq!(
            details.len(),
            2,
            "the [REDACTED] placeholder cannot be replayed and must not be stored"
        );
        assert_eq!(details[0]["type"], "reasoning.text");
        assert_eq!(details[1]["index"], 2);
    }

    #[test]
    fn openrouter_encrypted_only_details_materialize_a_block() {
        let payload = json!({
            "id": "or-2",
            "model": DEFAULT_OPENROUTER_MODEL,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Done.",
                    "reasoning_details": [
                        {
                            "type": "reasoning.encrypted",
                            "format": "openai-responses-v1",
                            "index": 0,
                            "data": "opaque-blob",
                        }
                    ],
                },
                "finish_reason": "stop",
            }],
        });
        let response =
            parse_chat_message_for_route(&payload, ApiProvider::Openrouter, "").expect("parse");
        let thinking_blocks: Vec<_> = response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Thinking {
                    thinking,
                    reasoning_details,
                    ..
                } => Some((thinking.clone(), reasoning_details.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            thinking_blocks.len(),
            1,
            "the payload is the only continuity this turn has"
        );
        assert!(thinking_blocks[0].0.is_empty());
        assert!(thinking_blocks[0].1.is_some());
    }

    #[test]
    fn non_openrouter_responses_never_store_details() {
        let payload = json!({
            "id": "mm-1",
            "model": "MiniMax-M3",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Done.",
                    "reasoning_details": [{ "type": "text", "text": "minimax trace" }],
                },
                "finish_reason": "stop",
            }],
        });
        let response =
            parse_chat_message_for_route(&payload, ApiProvider::Minimax, "").expect("parse");
        let stores_details = response.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Thinking {
                    reasoning_details: Some(_),
                    ..
                }
            )
        });
        assert!(
            !stores_details,
            "capture is OpenRouter-only; other providers keep the text-only shape"
        );
    }
}

// === #103 Phase 4: SSE decoder behavior on canned chunk sequences ============

#[cfg(test)]
#[path = "chat/tests/stream_decoder.rs"]
mod stream_decoder_tests;

#[cfg(test)]
mod alias_thinking_detection_tests {
    //! Regression coverage for the DeepSeek public model aliases.
    //!
    //! `deepseek-chat` and `deepseek-reasoner` are the canonical alias names
    //! published in DeepSeek's API docs. Server-side they resolve to V4-flash
    //! and V4-pro respectively, both of which have thinking mode enabled by
    //! default. If the TUI does not classify those aliases as reasoning
    //! models, the sanitizer skips replaying `reasoning_content` on tool-call
    //! assistant messages and DeepSeek returns a 400 ("the `reasoning_content`
    //! in the thinking mode must be passed back to the API") on the second
    //! turn. See upstream API docs:
    //! <https://api-docs.deepseek.com/guides/thinking_mode>
    use super::{
        REASONING_REPLAY_PLACEHOLDER, ReasoningStreamStyle, apply_direct_moonshot_fixed_sampling,
        apply_inkling_reasoning_effort, apply_kimi_code_fixed_sampling,
        apply_kimi_code_k3_reasoning_effort, apply_openai_reasoning_effort,
        apply_provider_token_limit, apply_route_reasoning_controls, build_chat_wire_body,
        is_reasoning_model_for_stream, is_reasoning_model_for_stream_on_route,
        provider_accepts_reasoning_content, reasoning_stream_style_for_route,
        requires_reasoning_content, sanitize_thinking_mode_messages_for_route,
        should_replay_reasoning_content, should_replay_reasoning_content_for_provider,
        should_replay_reasoning_content_for_provider_on_route,
    };
    use crate::config::ApiProvider;
    use crate::models::{ContentBlock, Message, MessageRequest, Role, Tool};
    use serde_json::json;

    #[test]
    fn aliases_routed_to_v4_require_reasoning_content() {
        // Documented public aliases.
        assert!(requires_reasoning_content("deepseek-chat"));
        assert!(requires_reasoning_content("deepseek-reasoner"));
        // The quick-start's current model name (MODEL VERSION
        // DeepSeek-V4.1-Flash).
        assert!(requires_reasoning_content("deepseek-flash"));
        // Case-insensitive: users sometimes copy/paste with capitalisation.
        assert!(requires_reasoning_content("DeepSeek-Chat"));
        assert!(requires_reasoning_content("DEEPSEEK-REASONER"));
        assert!(requires_reasoning_content("DeepSeek-Flash"));
    }

    #[test]
    fn explicit_v4_ids_still_require_reasoning_content() {
        // Direct V4 IDs continue to match (regression guard for the existing
        // `lower.contains("deepseek-v4")` branch).
        assert!(requires_reasoning_content("deepseek-v4-flash"));
        assert!(requires_reasoning_content("deepseek-v4-pro"));
    }

    #[test]
    fn non_thinking_aliases_remain_excluded() {
        // Legacy non-thinking IDs and unrelated provider models must not be
        // misclassified, otherwise we would force a placeholder
        // `reasoning_content` on providers that reject the field.
        assert!(!requires_reasoning_content("deepseek-v3"));
        assert!(!requires_reasoning_content("deepseek-coder"));
        assert!(!requires_reasoning_content("qwen3-coder"));
        assert!(!requires_reasoning_content("claude-sonnet-4-6"));
    }

    #[test]
    fn alias_prefix_handles_suffixed_variants() {
        // OpenRouter / proxy deployments occasionally suffix the canonical
        // alias (e.g. `deepseek-chat:free`). Those routes still hit V4
        // server-side, so they must continue to require reasoning_content.
        assert!(requires_reasoning_content("deepseek-chat:free"));
        assert!(requires_reasoning_content("deepseek-reasoner-2025-05"));
        assert!(requires_reasoning_content("deepseek-flash:free"));
    }

    #[test]
    fn deepseek_flash_replays_and_streams_reasoning_like_the_family() {
        // The quick-start's current model name must behave like the retired
        // aliases end to end: replay policy on, stream classification on,
        // and the standard separate-field reasoning stream.
        let base = crate::config::DEFAULT_DEEPSEEK_BASE_URL;
        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Deepseek,
            base,
            "deepseek-flash",
            None,
        ));
        assert!(is_reasoning_model_for_stream_on_route(
            ApiProvider::Deepseek,
            base,
            "deepseek-flash",
        ));
        assert_eq!(
            reasoning_stream_style_for_route(ApiProvider::Deepseek, base, "deepseek-flash", None,),
            ReasoningStreamStyle::SeparateField
        );
    }

    #[test]
    fn explicit_reasoning_off_overrides_alias_detection() {
        // `reasoning_effort = "off"` is the documented escape hatch: even when
        // the model is in the thinking family, the user can opt out and the
        // sanitizer must respect that choice.
        assert!(!should_replay_reasoning_content(
            "deepseek-chat",
            Some("off")
        ));
        assert!(!should_replay_reasoning_content(
            "deepseek-reasoner",
            Some("disabled")
        ));
        // Without an explicit override, alias models still trigger replay.
        assert!(should_replay_reasoning_content("deepseek-chat", None));
        assert!(should_replay_reasoning_content(
            "deepseek-reasoner",
            Some("medium")
        ));
    }

    #[test]
    fn generic_openai_provider_does_not_accept_reasoning_content_semantics() {
        assert!(!provider_accepts_reasoning_content(ApiProvider::Openai));
        assert!(provider_accepts_reasoning_content(ApiProvider::Deepseek));
        assert!(provider_accepts_reasoning_content(ApiProvider::NvidiaNim));
        assert!(provider_accepts_reasoning_content(ApiProvider::XiaomiMimo));
        assert!(provider_accepts_reasoning_content(ApiProvider::Arcee));
        assert!(provider_accepts_reasoning_content(ApiProvider::Minimax));
        assert!(provider_accepts_reasoning_content(ApiProvider::Zai));
        // #3016: Moonshot's native endpoint streams Kimi thinking as
        // reasoning_content.
        assert!(provider_accepts_reasoning_content(ApiProvider::Moonshot));
    }

    /// Alibaba's classic pay-as-you-go DashScope endpoints are genuine
    /// Alibaba Chat Completions hosts serving the same models; before
    /// 2026-08-04 they were missing from the verifier allowlist, so every
    /// reasoning control was silently stripped there (fail-closed feature
    /// loss, not a leak). The intl spelling matches provider_defaults.
    #[test]
    fn classic_dashscope_hosts_are_verified_modelstudio_chat_routes() {
        for base_url in [
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/",
        ] {
            assert!(
                super::is_exact_modelstudio_chat_route(ApiProvider::ModelstudioTokenPlan, base_url),
                "{base_url}"
            );
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                "qwen3.7-plus",
                Some("off"),
            );
            assert_eq!(body["enable_thinking"], json!(false), "{base_url}: {body}");
        }
        // Lookalike hosts stay unverified — fail closed.
        for base_url in [
            "https://dashscope.aliyuncs.com.evil.example/compatible-mode/v1",
            "https://notdashscope.aliyuncs.com/compatible-mode/v1",
            "https://dashscope.aliyuncs.com/other-path/v1",
        ] {
            assert!(
                !super::is_exact_modelstudio_chat_route(
                    ApiProvider::ModelstudioTokenPlan,
                    base_url
                ),
                "{base_url}"
            );
        }
    }

    #[test]
    fn modelstudio_hybrid_routes_send_documented_thinking_controls() {
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for (effort, enabled) in [
            (None, true),
            (Some("low"), true),
            (Some("high"), true),
            (Some("xhigh"), true),
            (Some("off"), false),
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                "qwen3.7-plus",
                effort,
            );

            assert_eq!(body["enable_thinking"], json!(enabled), "{effort:?}");
            assert_eq!(body["preserve_thinking"], json!(enabled), "{effort:?}");
            assert!(body.get("thinking").is_none(), "{effort:?}: {body}");
            assert!(body.get("reasoning_effort").is_none(), "{effort:?}: {body}");
        }
    }

    #[test]
    fn modelstudio_deepseek_v4_maps_effort_to_documented_values() {
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for (requested, expected) in [("low", "high"), ("high", "high"), ("xhigh", "max")] {
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                "deepseek-v4-pro",
                Some(requested),
            );

            assert_eq!(body["enable_thinking"], json!(true), "{requested}");
            assert_eq!(body["reasoning_effort"], json!(expected), "{requested}");
        }
    }

    #[test]
    fn modelstudio_reasoning_controls_fail_closed_on_custom_gateways() {
        let mut body = json!({
            "enable_thinking": true,
            "preserve_thinking": true,
            "reasoning_effort": "high",
        });
        apply_route_reasoning_controls(
            &mut body,
            ApiProvider::ModelstudioTokenPlan,
            "https://proxy.example/v1",
            "qwen3.7-plus",
            Some("high"),
        );

        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("preserve_thinking").is_none());
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn modelstudio_anthropic_identities_write_nothing_on_the_chat_path() {
        // The Messages adapter owns these two. If `wire = "openai"` ever routes
        // them through Chat Completions, the shaper must strip rather than
        // inherit the OpenAI-dialect fields — there is no provider-enum writer
        // left to re-add them.
        for provider in [
            ApiProvider::ModelstudioTokenPlanAnthropic,
            ApiProvider::ModelstudioCodingPlanAnthropic,
        ] {
            for base_url in [
                crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL,
                crate::config::MODELSTUDIO_TOKEN_PLAN_ANTHROPIC_BASE_URL,
            ] {
                let mut body = json!({ "enable_thinking": true });
                apply_route_reasoning_controls(
                    &mut body,
                    provider,
                    base_url,
                    "qwen3.7-plus",
                    Some("high"),
                );
                assert_eq!(body, json!({}), "{provider:?} {base_url}");
            }
        }
    }

    #[test]
    fn modelstudio_qwen38_route_streams_reasoning_without_replaying_history() {
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for model in ["qwen3.8-max", "qwen3.8-max-preview"] {
            // qwen3.8 is thinking-only. Effort selection must never hide its
            // separate reasoning stream, including the stale `off` state
            // that can arrive before route normalization.
            assert_eq!(
                reasoning_stream_style_for_route(
                    ApiProvider::ModelstudioTokenPlan,
                    base_url,
                    model,
                    None,
                ),
                ReasoningStreamStyle::SeparateField,
                "{model}"
            );
            // ...but Alibaba does not document `preserve_thinking` for the
            // qwen3.8 family, so no historical `reasoning_content` may be
            // replayed — even when a stale effort claims thinking is off.
            // Replaying it feeds the model its own past Thinking blocks and
            // re-triggers them every turn (observed handoff loop).
            for effort in [None, Some("off"), Some("high"), Some("xhigh")] {
                assert!(
                    !should_replay_reasoning_content_for_provider_on_route(
                        ApiProvider::ModelstudioTokenPlan,
                        base_url,
                        model,
                        effort,
                    ),
                    "{model} {effort:?}"
                );
            }
            // ...and no enable/disable or preserve switch is ever sent for
            // them.
            for effort in [None, Some("off"), Some("high")] {
                let mut body = json!({});
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::ModelstudioTokenPlan,
                    base_url,
                    model,
                    effort,
                );
                assert!(body.get("enable_thinking").is_none(), "{model}: {body}");
                assert!(
                    body.get("preserve_thinking").is_none(),
                    "{model} {effort:?}: {body}"
                );
                assert!(body.get("reasoning_effort").is_none(), "{model}: {body}");
            }
        }
    }

    #[test]
    fn modelstudio_hybrid_route_classifies_reasoning_and_replays_history() {
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                "qwen3.7-plus",
                None,
            ),
            ReasoningStreamStyle::SeparateField,
        );
        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::ModelstudioTokenPlan,
            base_url,
            "qwen3.7-plus",
            None,
        ));
        assert!(!should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::ModelstudioTokenPlan,
            base_url,
            "qwen3.7-plus",
            Some("off"),
        ));
    }

    #[test]
    fn modelstudio_replay_stays_narrow_until_a_live_key_confirms_it() {
        // Deliberately narrower than PR #5233: only `preserve_thinking` models
        // replay. GLM and DeepSeek-V3.x on Model Studio stay stripped until
        // someone with a key confirms DashScope accepts `reasoning_content` in
        // input messages. deepseek-v4* is unaffected — it replays through
        // `requires_reasoning_content` on every provider.
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for model in ["glm-5.2", "deepseek-v3.2", "deepseek-v3.1"] {
            assert!(
                !should_replay_reasoning_content_for_provider_on_route(
                    ApiProvider::ModelstudioTokenPlan,
                    base_url,
                    model,
                    None,
                ),
                "{model}"
            );
        }
        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::ModelstudioTokenPlan,
            base_url,
            "deepseek-v4-pro",
            None,
        ));
    }

    #[test]
    fn modelstudio_coding_plan_chat_route_is_classified_for_all_supported_identities() {
        // The picker represents Coding Plan as mode = "coding-plan" under
        // the primary provider id, so the chat client receives
        // ModelstudioTokenPlan with the Coding Plan URL. Direct configuration
        // also retains the legacy ModelstudioCodingPlan identity.
        let base_url = crate::config::DEFAULT_MODELSTUDIO_CODING_PLAN_BASE_URL;
        for provider in [
            ApiProvider::ModelstudioTokenPlan,
            ApiProvider::ModelstudioCodingPlan,
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                provider,
                base_url,
                "qwen3.7-plus",
                Some("high"),
            );

            assert_eq!(body["enable_thinking"], json!(true), "{provider:?}");
            assert_eq!(body["preserve_thinking"], json!(true), "{provider:?}");
            assert_eq!(
                reasoning_stream_style_for_route(provider, base_url, "qwen3.7-plus", None),
                ReasoningStreamStyle::SeparateField,
                "{provider:?}",
            );
            assert!(should_replay_reasoning_content_for_provider_on_route(
                provider,
                base_url,
                "qwen3.7-plus",
                None,
            ));
        }
    }

    #[test]
    fn modelstudio_workspace_scoped_token_plan_route_is_recognized() {
        let workspace_url =
            "https://workspace-123.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1";
        // Stream classification works on the workspace-scoped host...
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::ModelstudioTokenPlan,
                workspace_url,
                "qwen3.8-max",
                None,
            ),
            ReasoningStreamStyle::SeparateField,
        );
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::ModelstudioTokenPlan,
                workspace_url,
                "qwen3.7-plus",
                None,
            ),
            ReasoningStreamStyle::SeparateField,
        );
        // ...and the route gate decides replay the same way it does on the
        // default host: qwen3.8 never replays, documented preserve models do.
        assert!(!should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::ModelstudioTokenPlan,
            workspace_url,
            "qwen3.8-max",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::ModelstudioTokenPlan,
            workspace_url,
            "qwen3.7-plus",
            None,
        ));
        let mut body = json!({});
        apply_route_reasoning_controls(
            &mut body,
            ApiProvider::ModelstudioTokenPlan,
            workspace_url,
            "qwen3.7-plus",
            Some("high"),
        );
        assert_eq!(body["preserve_thinking"], json!(true), "{body}");
    }

    #[test]
    fn modelstudio_thinking_named_unknown_model_cannot_bypass_the_route_gate() {
        // An unknown Model Studio model whose *name* suggests reasoning must
        // not gain replay: only the documented `preserve_thinking` list (plus
        // the concrete DeepSeek V4 family ids) authorizes historical
        // `reasoning_content` on exact Model Studio routes. The generic
        // `-thinking`/`reasoner` heuristics prove nothing about DashScope's
        // request dialect.
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for model in [
            "foo-thinking",
            "foo-reasoner",
            "new-model-reasoning",
            "acme-reasoner-v2",
        ] {
            assert!(
                !should_replay_reasoning_content_for_provider_on_route(
                    ApiProvider::ModelstudioTokenPlan,
                    base_url,
                    model,
                    None,
                ),
                "{model}"
            );
            // The shaper writes no reasoning controls for it either — fail
            // closed on the wire.
            let mut body = json!({ "enable_thinking": true, "preserve_thinking": true });
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                Some("high"),
            );
            assert!(body.get("enable_thinking").is_none(), "{model}: {body}");
            assert!(body.get("preserve_thinking").is_none(), "{model}: {body}");
        }
        // A suggestive name is not a replay contract on any route.
        assert!(!requires_reasoning_content("foo-thinking"));
        assert!(!requires_reasoning_content("foo-reasoner"));
    }

    #[test]
    fn modelstudio_qwen36_flash_preserves_thinking_per_current_documentation() {
        // Current Alibaba documentation explicitly includes qwen3.6-flash
        // (and its documented snapshots) among the `preserve_thinking`
        // models. Keep positive coverage so any future narrowing of the
        // preserve list has to remove it deliberately.
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for model in ["qwen3.6-flash", "qwen3.6-flash-2026-04-16"] {
            assert!(should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                None,
            ));
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                Some("high"),
            );
            assert_eq!(body["enable_thinking"], json!(true), "{model}");
            assert_eq!(body["preserve_thinking"], json!(true), "{model}: {body}");
            // Hybrid semantics: an explicit off disables both, and replay
            // follows the effort gate.
            assert!(!should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                Some("off"),
            ));
            let mut off_body = json!({});
            apply_route_reasoning_controls(
                &mut off_body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                Some("off"),
            );
            assert_eq!(off_body["enable_thinking"], json!(false), "{model}");
            assert_eq!(off_body["preserve_thinking"], json!(false), "{model}");
        }

        for invented in [
            "qwen3.6-flash-future",
            "qwen3.7-plus-proxy",
            "kimi-k2.7-code-unverified",
        ] {
            assert!(
                !should_replay_reasoning_content_for_provider_on_route(
                    ApiProvider::ModelstudioTokenPlan,
                    base_url,
                    invented,
                    None,
                ),
                "prefix lookalikes must fail closed: {invented}"
            );
        }
    }

    #[test]
    fn modelstudio_kimi_k27_code_is_thinking_only_and_preserves_trace() {
        // NOTE: unlike the qwen3.8 pair, this classification is asserted by
        // PR #5233 rather than corroborated by models_dev.bundled.json, which
        // lists kimi-k2.7-code with `reasoning: true` and no `always_on`.
        let base_url = crate::config::DEFAULT_MODELSTUDIO_TOKEN_PLAN_BASE_URL;
        for model in [
            "kimi-k2.7-code",
            "kimi/kimi-k2.7-code",
            "kimi/kimi-k2.7-code-highspeed",
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                Some("off"),
            );

            assert!(body.get("enable_thinking").is_none(), "{model}: {body}");
            assert_eq!(body["preserve_thinking"], json!(true), "{model}");
            assert_eq!(
                reasoning_stream_style_for_route(
                    ApiProvider::ModelstudioTokenPlan,
                    base_url,
                    model,
                    None,
                ),
                ReasoningStreamStyle::SeparateField,
                "{model}",
            );
            assert!(should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::ModelstudioTokenPlan,
                base_url,
                model,
                Some("off"),
            ));
        }
    }

    #[test]
    fn stream_classifies_moonshot_kimi_as_reasoning() {
        // #3016: without this, Kimi thinking leaked into answer text.
        assert!(is_reasoning_model_for_stream(
            ApiProvider::Moonshot,
            "kimi-k2.6"
        ));
        assert!(
            is_reasoning_model_for_stream(ApiProvider::Moonshot, "kimi-for-coding"),
            "Kimi Code's stable model id now maps to K2.7 Code and streams reasoning_content"
        );
    }

    #[test]
    fn moonshot_and_minimax_replay_reasoning_content_for_supported_models() {
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Moonshot,
            "kimi-k2.7-code",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Moonshot,
            "kimi-for-coding",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Minimax,
            "MiniMax-M3",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Zai,
            "GLM-5.2",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Zai,
            "GLM-5.3",
            None,
        ));
        assert!(!should_replay_reasoning_content_for_provider(
            ApiProvider::Moonshot,
            "kimi-for-coding",
            Some("off"),
        ));
    }

    #[test]
    fn bare_k3_reasoning_semantics_are_scoped_to_exact_kimi_code_route() {
        let kimi_code = crate::config::DEFAULT_KIMI_CODE_BASE_URL;
        let direct_moonshot = crate::config::DEFAULT_MOONSHOT_BASE_URL;

        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Moonshot,
            kimi_code,
            crate::config::KIMI_CODE_K3_MODEL,
            Some("high"),
        ));
        assert!(is_reasoning_model_for_stream_on_route(
            ApiProvider::Moonshot,
            kimi_code,
            crate::config::KIMI_CODE_K3_MODEL,
        ));
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Moonshot,
                kimi_code,
                crate::config::KIMI_CODE_K3_MODEL,
                None,
            ),
            ReasoningStreamStyle::SeparateField
        );

        assert!(!should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Moonshot,
            direct_moonshot,
            crate::config::KIMI_CODE_K3_MODEL,
            Some("high"),
        ));
        assert!(!is_reasoning_model_for_stream_on_route(
            ApiProvider::Moonshot,
            direct_moonshot,
            crate::config::KIMI_CODE_K3_MODEL,
        ));
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Moonshot,
                direct_moonshot,
                crate::config::KIMI_CODE_K3_MODEL,
                None,
            ),
            ReasoningStreamStyle::None
        );
        // An explicit off is HONOURED on the membership K3 series, so thinking
        // is genuinely disabled there and replay must follow that effective
        // state — the same rule the membership K2.8 ids already follow through
        // `is_moonshot_legacy_disableable_thinking_route`. An omitted effort
        // still leaves the vendor default (thinking on) in control.
        assert!(
            !should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::Moonshot,
                kimi_code,
                crate::config::KIMI_CODE_K3_MODEL,
                Some("off"),
            ),
            "an honoured off disables thinking on membership K3, so the trace must not replay"
        );
        assert!(
            should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::Moonshot,
                kimi_code,
                crate::config::KIMI_CODE_K3_MODEL,
                None,
            ),
            "an omitted effort leaves the vendor default (thinking on) in control"
        );
    }

    /// An explicit off on the membership K3 series now reaches the wire as a
    /// genuinely disabled payload, and the vendor serves such a request from
    /// K2.8 Preview WITHOUT thinking (models.html, "Before you switch -> Check
    /// thinking behavior", fetched 2026-12-07). Replay must follow that
    /// effective state instead of firing unconditionally — the same rule the
    /// membership K2.8 ids already follow through
    /// `is_moonshot_legacy_disableable_thinking_route`, whose raw-off
    /// requests fall through to the effort gate. Every route that is NOT the
    /// exact membership K3 route keeps its current behaviour.
    #[test]
    fn membership_k3_replay_follows_the_effective_thinking_state() {
        for model in [
            crate::config::KIMI_CODE_K3_MODEL,
            crate::config::KIMI_CODE_K3_256K_MODEL,
        ] {
            for base_url in [
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                "https://api.kimi.ai/coding/v1",
            ] {
                // Explicit off: thinking is disabled, so replay is suppressed.
                for requested in ["off", "none", "disabled", "false", " OFF ", "None"] {
                    assert!(
                        !should_replay_reasoning_content_for_provider_on_route(
                            ApiProvider::Moonshot,
                            base_url,
                            model,
                            Some(requested),
                        ),
                        "{base_url} {model} requested {requested}: an honoured off must not replay"
                    );
                }

                // Omitted or thinking-enabling effort: still always-thinking.
                for requested in [None, Some("low"), Some("high"), Some("max")] {
                    assert!(
                        should_replay_reasoning_content_for_provider_on_route(
                            ApiProvider::Moonshot,
                            base_url,
                            model,
                            requested,
                        ),
                        "{base_url} {model} {requested:?}: thinking is on, so replay stays"
                    );
                }
            }
        }

        // The direct-platform K3 route is genuinely always-thinking and keeps
        // replaying even for a raw off.
        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            crate::config::MOONSHOT_KIMI_K3_MODEL,
            Some("off"),
        ));

        // K3.1 membership refuses a disabled payload, so its defensive
        // enabled/low mapping keeps thinking on and replay must stay.
        assert!(should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            crate::config::KIMI_CODE_K31_PRO_MODEL,
            Some("off"),
        ));

        // A custom gateway and a non-Moonshot provider pointed at the
        // membership host never inherit the vendor replay contract.
        assert!(!should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Moonshot,
            "https://gateway.example/v1",
            crate::config::KIMI_CODE_K3_MODEL,
            Some("high"),
        ));
        assert!(!should_replay_reasoning_content_for_provider_on_route(
            ApiProvider::Openai,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            crate::config::KIMI_CODE_K3_MODEL,
            Some("high"),
        ));
    }

    #[test]
    fn direct_moonshot_k3_is_always_thinking_and_replays_reasoning() {
        let direct = crate::config::DEFAULT_MOONSHOT_BASE_URL;
        let model = crate::config::MOONSHOT_KIMI_K3_MODEL;

        for effort in [Some("off"), Some("low"), Some("high"), Some("max"), None] {
            assert!(should_replay_reasoning_content_for_provider_on_route(
                ApiProvider::Moonshot,
                direct,
                model,
                effort,
            ));
        }
        assert_eq!(
            reasoning_stream_style_for_route(ApiProvider::Moonshot, direct, model, None),
            ReasoningStreamStyle::SeparateField
        );
    }

    #[test]
    fn kimi_k31_reasoning_streams_as_thinking_on_the_vendor_routes() {
        for (label, base_url, model) in [
            (
                "membership",
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
            (
                "membership overseas highspeed",
                "https://api.kimi.ai/coding/v1",
                crate::config::KIMI_CODE_K31_PRO_HIGHSPEED_MODEL,
            ),
            (
                "direct",
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            ),
            (
                "direct cn highspeed",
                "https://api.moonshot.cn/v1",
                crate::config::MOONSHOT_KIMI_K31_PRO_HIGHSPEED_MODEL,
            ),
        ] {
            assert!(
                is_reasoning_model_for_stream_on_route(ApiProvider::Moonshot, base_url, model),
                "{label}: K3.1 is always-reasoning; deltas must classify as thinking"
            );
            assert_eq!(
                reasoning_stream_style_for_route(ApiProvider::Moonshot, base_url, model, None),
                ReasoningStreamStyle::SeparateField,
                "{label}: reasoning_content deltas must not inline as answer text"
            );
        }

        // Outside the vendor's own routes the dialect stays generic: a
        // custom Moonshot-compatible gateway keeps its own stream shape, and
        // so does a different provider that happens to point at the
        // membership host.
        for (label, provider, base_url, model) in [
            (
                "custom gateway",
                ApiProvider::Moonshot,
                "https://gateway.example/v1",
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
            (
                "non-moonshot provider",
                ApiProvider::Openai,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
            (
                "non-moonshot provider on the direct platform",
                ApiProvider::Openai,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            ),
        ] {
            assert!(
                !is_reasoning_model_for_stream_on_route(provider, base_url, model),
                "{label}: must not gain the vendor stream dialect"
            );
        }
    }

    /// The K3.1 membership dialect must survive the full route-control
    /// pipeline, not just the unit shaper: the generic Moonshot layer runs
    /// first and would leave `thinking: {type: disabled}` — the payload the
    /// API rejects for this always-reasoning family — if the route shaper
    /// ever stopped overwriting it.
    #[test]
    fn kimi_k31_membership_effort_ladder_survives_route_controls() {
        for base_url in [
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            "https://api.kimi.ai/coding/v1",
        ] {
            for (requested, expected) in [
                ("off", "low"),
                ("none", "low"),
                ("low", "low"),
                ("medium", "high"),
                ("high", "high"),
                ("max", "max"),
            ] {
                let mut body = json!({ "reasoning_effort": "stale" });
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Moonshot,
                    base_url,
                    crate::config::KIMI_CODE_K31_PRO_MODEL,
                    Some(requested),
                );

                assert_eq!(
                    body["thinking"],
                    json!({ "type": "enabled", "effort": expected }),
                    "{base_url} requested {requested}"
                );
                assert!(
                    body.get("reasoning_effort").is_none(),
                    "{requested}: {body}"
                );
            }

            // An omitted effort keeps the body untouched: the endpoint owns
            // its documented default (high for K3.1).
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Moonshot,
                base_url,
                crate::config::KIMI_CODE_K31_PRO_MODEL,
                None,
            );
            assert_eq!(body, json!({}), "{base_url}: no effort injected");
        }
    }

    #[test]
    fn xiaomi_mimo_uses_max_completion_tokens_payload_key() {
        let mut body = json!({
            "model": "mimo-v2.5-pro",
            "messages": [],
            "max_tokens": 8192,
        });

        apply_provider_token_limit(
            &mut body,
            ApiProvider::XiaomiMimo,
            "https://api.xiaomimimo.com/v1",
            "mimo-v2.5-pro",
            8192,
        );

        assert!(body.get("max_tokens").is_none());
        assert_eq!(
            body.get("max_completion_tokens")
                .and_then(serde_json::Value::as_u64),
            Some(8192)
        );
    }

    #[test]
    fn openai_reasoning_model_uses_completion_token_limit_and_effort_field() {
        let mut body = json!({
            "model": "gpt-5.5",
            "messages": [],
            "max_tokens": 4096,
        });

        apply_provider_token_limit(
            &mut body,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            "gpt-5.5",
            4096,
        );
        apply_openai_reasoning_effort(&mut body, ApiProvider::Openai, "gpt-5.5", Some("high"));

        assert!(body.get("max_tokens").is_none());
        assert_eq!(
            body.get("max_completion_tokens")
                .and_then(serde_json::Value::as_u64),
            Some(4096)
        );
        assert_eq!(
            body.get("reasoning_effort")
                .and_then(serde_json::Value::as_str),
            Some("high")
        );
    }

    #[test]
    fn gpt_56_uses_documented_max_reasoning_effort() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "messages": [],
            "max_tokens": 8192,
        });

        apply_provider_token_limit(
            &mut body,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            8192,
        );
        apply_openai_reasoning_effort(&mut body, ApiProvider::Openai, "gpt-5.6-sol", Some("max"));

        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], json!(8192));
        assert_eq!(body["reasoning_effort"], json!("max"));
    }

    #[test]
    fn grok_46_uses_exact_first_party_reasoning_effort_ladder() {
        for (requested, expected) in [
            ("off", "high"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "xhigh"),
            ("max", "xhigh"),
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Xai,
                crate::config::DEFAULT_XAI_BASE_URL,
                crate::config::XAI_GROK_4_6_MODEL,
                Some(requested),
            );
            assert_eq!(body, json!({ "reasoning_effort": expected }), "{requested}");
        }

        let mut provider_default = json!({});
        apply_route_reasoning_controls(
            &mut provider_default,
            ApiProvider::Xai,
            crate::config::DEFAULT_XAI_BASE_URL,
            crate::config::XAI_GROK_4_6_MODEL,
            Some("auto"),
        );
        assert_eq!(provider_default, json!({}));

        let mut custom = json!({});
        apply_route_reasoning_controls(
            &mut custom,
            ApiProvider::Xai,
            "https://gateway.example/v1",
            crate::config::XAI_GROK_4_6_MODEL,
            Some("medium"),
        );
        assert_eq!(custom, json!({}));
    }

    #[test]
    fn grok_45_uses_first_party_ladder_and_maps_xhigh_to_high() {
        for (requested, expected) in [
            ("off", "high"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "high"),
            ("max", "high"),
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Xai,
                crate::config::DEFAULT_XAI_BASE_URL,
                crate::config::XAI_GROK_4_5_MODEL,
                Some(requested),
            );
            assert_eq!(body, json!({ "reasoning_effort": expected }), "{requested}");
        }
    }

    #[test]
    fn inkling_uses_its_exact_reasoning_vocabulary_without_thinking_extension() {
        for (requested, expected) in [
            ("off", "none"),
            ("minimal", "minimal"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("max", "max"),
            ("xhigh", "max"),
        ] {
            let mut body = json!({
                "thinking": { "type": "enabled" },
                "reasoning_effort": "xhigh",
            });

            apply_inkling_reasoning_effort(
                &mut body,
                ApiProvider::Together,
                "thinkingmachines/inkling",
                Some(requested),
            );

            assert_eq!(body["reasoning_effort"], json!(expected));
            assert!(body.get("thinking").is_none());
        }
    }

    #[test]
    fn inkling_reasoning_override_is_scoped_to_the_exact_together_route() {
        let mut other_model = json!({ "thinking": { "type": "enabled" } });
        apply_inkling_reasoning_effort(
            &mut other_model,
            ApiProvider::Together,
            "deepseek-ai/DeepSeek-V4-Pro",
            Some("max"),
        );
        assert_eq!(other_model["thinking"]["type"], json!("enabled"));
        assert!(other_model.get("reasoning_effort").is_none());

        let mut other_provider = json!({ "thinking": { "type": "enabled" } });
        apply_inkling_reasoning_effort(
            &mut other_provider,
            ApiProvider::Openrouter,
            "thinkingmachines/inkling",
            Some("max"),
        );
        assert_eq!(other_provider["thinking"]["type"], json!("enabled"));
        assert!(other_provider.get("reasoning_effort").is_none());
    }

    #[test]
    fn kimi_code_k3_uses_documented_nested_thinking_effort() {
        for (requested, expected) in [
            ("low", json!({ "type": "enabled", "effort": "low" })),
            ("minimum", json!({ "type": "enabled", "effort": "low" })),
            ("light", json!({ "type": "enabled", "effort": "low" })),
            ("medium", json!({ "type": "enabled", "effort": "high" })),
            ("high", json!({ "type": "enabled", "effort": "high" })),
            ("xhigh", json!({ "type": "enabled", "effort": "max" })),
            ("ultra", json!({ "type": "enabled", "effort": "max" })),
            ("max", json!({ "type": "enabled", "effort": "max" })),
            // An explicit off is HONOURED on the membership K3 series: the
            // Kimi Code model table routes it to K2.8 Preview without
            // thinking. Only the K3.1 family keeps the defensive
            // enabled/low mapping (see
            // `kimi_k31_membership_keeps_the_defensive_enabled_low_mapping`).
            ("none", json!({ "type": "disabled" })),
            ("off", json!({ "type": "disabled" })),
            ("disabled", json!({ "type": "disabled" })),
            ("false", json!({ "type": "disabled" })),
        ] {
            let mut body = json!({ "reasoning_effort": "stale" });
            apply_kimi_code_k3_reasoning_effort(
                &mut body,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K3_MODEL,
                Some(requested),
            );

            assert_eq!(body["thinking"], expected, "requested {requested}");
            assert!(body.get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn kimi_k31_membership_uses_the_k3_nested_thinking_dialect() {
        for base_url in [
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            "https://api.kimi.ai/coding/v1",
        ] {
            for model in [
                crate::config::KIMI_CODE_K31_PRO_MODEL,
                crate::config::KIMI_CODE_K31_PRO_HIGHSPEED_MODEL,
            ] {
                for (requested, expected) in [
                    ("off", json!({ "type": "enabled", "effort": "low" })),
                    ("none", json!({ "type": "enabled", "effort": "low" })),
                    ("low", json!({ "type": "enabled", "effort": "low" })),
                    ("medium", json!({ "type": "enabled", "effort": "high" })),
                    ("high", json!({ "type": "enabled", "effort": "high" })),
                    ("max", json!({ "type": "enabled", "effort": "max" })),
                ] {
                    let mut body = json!({ "reasoning_effort": "stale" });
                    apply_kimi_code_k3_reasoning_effort(
                        &mut body,
                        ApiProvider::Moonshot,
                        base_url,
                        model,
                        Some(requested),
                    );

                    assert_eq!(
                        body["thinking"], expected,
                        "{base_url} {model} requested {requested}"
                    );
                    assert!(body.get("reasoning_effort").is_none());
                }
            }
        }

        // A custom gateway keeps its own dialect: no nested effort is
        // injected there, and a stale disabled payload is left alone.
        let mut gateway = json!({ "thinking": { "type": "disabled" } });
        apply_kimi_code_k3_reasoning_effort(
            &mut gateway,
            ApiProvider::Moonshot,
            "https://gateway.example/v1",
            crate::config::KIMI_CODE_K31_PRO_MODEL,
            Some("off"),
        );
        assert_eq!(gateway["thinking"], json!({ "type": "disabled" }));
    }

    /// The membership K3 series is documented as honouring a disabled
    /// thinking request (the Kimi Code model table routes it to K2.8 Preview
    /// without thinking), so an explicit off must reach the wire as the
    /// generic disabled payload rather than be upgraded to `enabled`/`low`.
    #[test]
    fn membership_k3_explicit_off_disables_thinking() {
        for base_url in [
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            "https://api.kimi.ai/coding/v1",
        ] {
            for model in [
                crate::config::KIMI_CODE_K3_MODEL,
                crate::config::KIMI_CODE_K3_256K_MODEL,
            ] {
                for requested in ["off", "none", "disabled", "false", " OFF ", "None"] {
                    let mut body = json!({ "reasoning_effort": "stale" });
                    apply_kimi_code_k3_reasoning_effort(
                        &mut body,
                        ApiProvider::Moonshot,
                        base_url,
                        model,
                        Some(requested),
                    );

                    assert_eq!(
                        body["thinking"],
                        json!({ "type": "disabled" }),
                        "{base_url} {model} requested {requested}"
                    );
                    assert!(
                        body.get("reasoning_effort").is_none(),
                        "the nested dialect owns this route; no OpenAI-style effort leaks"
                    );
                }

                // Every other tier keeps its pre-existing mapping.
                for (requested, expected) in [
                    ("low", json!({ "type": "enabled", "effort": "low" })),
                    ("minimal", json!({ "type": "enabled", "effort": "low" })),
                    ("medium", json!({ "type": "enabled", "effort": "high" })),
                    ("max", json!({ "type": "enabled", "effort": "max" })),
                ] {
                    let mut body = json!({ "reasoning_effort": "stale" });
                    apply_kimi_code_k3_reasoning_effort(
                        &mut body,
                        ApiProvider::Moonshot,
                        base_url,
                        model,
                        Some(requested),
                    );
                    assert_eq!(
                        body["thinking"], expected,
                        "{base_url} {model} requested {requested}"
                    );
                }

                // An omitted effort leaves the route alone: the vendor default
                // (thinking on) stays in control.
                let mut untouched = json!({ "reasoning_effort": "stale" });
                apply_kimi_code_k3_reasoning_effort(
                    &mut untouched,
                    ApiProvider::Moonshot,
                    base_url,
                    model,
                    None,
                );
                assert!(untouched.get("thinking").is_none(), "{base_url} {model}");
            }
        }
    }

    /// K3.1 Pro is thinking-only and refuses a disabled payload with HTTP 400,
    /// so the defensive `enabled`/`low` mapping stays load-bearing there.
    #[test]
    fn kimi_k31_membership_keeps_the_defensive_enabled_low_mapping() {
        for model in [
            crate::config::KIMI_CODE_K31_PRO_MODEL,
            crate::config::KIMI_CODE_K31_PRO_HIGHSPEED_MODEL,
        ] {
            for requested in ["off", "none", "disabled", "false"] {
                let mut body = json!({ "reasoning_effort": "stale" });
                apply_kimi_code_k3_reasoning_effort(
                    &mut body,
                    ApiProvider::Moonshot,
                    crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                    model,
                    Some(requested),
                );

                assert_eq!(
                    body["thinking"],
                    json!({ "type": "enabled", "effort": "low" }),
                    "{model} requested {requested} must not disable thinking"
                );
                assert!(body.get("reasoning_effort").is_none());
            }
        }
    }

    /// The honoured-off arm is scoped to the exact membership K3 route: the
    /// direct-platform K3 id, a custom gateway, and a non-Moonshot provider
    /// pointed at the membership host all keep their current behaviour.
    #[test]
    fn membership_k3_off_does_not_leak_to_neighbor_routes() {
        // Direct-platform K3 keeps its own top-level `reasoning_effort`
        // dialect (the shaper here must stay inert).
        let mut direct = json!({ "reasoning_effort": "stale" });
        apply_kimi_code_k3_reasoning_effort(
            &mut direct,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            crate::config::MOONSHOT_KIMI_K3_MODEL,
            Some("off"),
        );
        assert!(direct.get("thinking").is_none());
        assert_eq!(direct["reasoning_effort"], json!("stale"));

        // Custom gateway: no nested payload is invented for an unknown dialect.
        let mut gateway = json!({ "thinking": { "type": "enabled", "effort": "low" } });
        apply_kimi_code_k3_reasoning_effort(
            &mut gateway,
            ApiProvider::Moonshot,
            "https://gateway.example/v1",
            crate::config::KIMI_CODE_K3_MODEL,
            Some("off"),
        );
        assert_eq!(
            gateway["thinking"],
            json!({ "type": "enabled", "effort": "low" })
        );

        // Non-Moonshot provider on the membership host: untouched.
        let mut other = json!({ "reasoning_effort": "stale" });
        apply_kimi_code_k3_reasoning_effort(
            &mut other,
            ApiProvider::Openrouter,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            crate::config::KIMI_CODE_K3_MODEL,
            Some("off"),
        );
        assert!(other.get("thinking").is_none());
        assert_eq!(other["reasoning_effort"], json!("stale"));

        // Near-miss spelling: not a membership K3 id.
        let mut near_miss = json!({ "reasoning_effort": "stale" });
        apply_kimi_code_k3_reasoning_effort(
            &mut near_miss,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            "k3-256k-preview",
            Some("off"),
        );
        assert!(near_miss.get("thinking").is_none());
        assert_eq!(near_miss["reasoning_effort"], json!("stale"));
    }

    #[test]
    fn kimi_code_k3_256k_uses_k3_reasoning_and_membership_sampling_contracts() {
        let mut body = json!({
            "reasoning_effort": "stale",
            "temperature": 0.3,
            "top_p": 0.8,
        });
        apply_kimi_code_k3_reasoning_effort(
            &mut body,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            crate::config::KIMI_CODE_K3_256K_MODEL,
            Some("max"),
        );
        apply_kimi_code_fixed_sampling(
            &mut body,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            crate::config::KIMI_CODE_K3_256K_MODEL,
        );

        assert_eq!(
            body["thinking"],
            json!({ "type": "enabled", "effort": "max" })
        );
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn kimi_code_fixed_sampling_does_not_leak_to_neighbor_routes() {
        for (provider, base_url, model) in [
            (
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::KIMI_CODE_K3_256K_MODEL,
            ),
            (
                ApiProvider::Openrouter,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K3_256K_MODEL,
            ),
            (
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                "k3-256k-preview",
            ),
        ] {
            let mut body = json!({ "temperature": 0.3, "top_p": 0.8 });
            apply_kimi_code_fixed_sampling(&mut body, provider, base_url, model);
            assert_eq!(body["temperature"], json!(0.3));
            assert_eq!(body["top_p"], json!(0.8));
        }
    }

    /// The K3.1 membership spellings inherit the membership sampling
    /// contract (models-overview lists them in the K3-series parameter
    /// column; the route rejects sampling parameters for its membership
    /// models), so the strip must ride the family matcher and not wait on
    /// the picker rosters.
    #[test]
    fn kimi_code_k31_membership_owns_fixed_sampling() {
        for base_url in [
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            "https://api.kimi.ai/coding/v1",
        ] {
            for model in [
                crate::config::KIMI_CODE_K31_PRO_MODEL,
                crate::config::KIMI_CODE_K31_PRO_HIGHSPEED_MODEL,
            ] {
                let mut body = json!({ "temperature": 0.3, "top_p": 0.8 });
                apply_kimi_code_fixed_sampling(&mut body, ApiProvider::Moonshot, base_url, model);
                assert!(body.get("temperature").is_none(), "{base_url} {model}");
                assert!(body.get("top_p").is_none(), "{base_url} {model}");
            }
        }

        // Neighboring routes keep their own wire contract: a custom gateway,
        // a non-Moonshot provider pointed at the membership host, and an
        // unknown near-miss spelling must retain the caller's sampling.
        for (provider, base_url, model) in [
            (
                ApiProvider::Moonshot,
                "https://gateway.example/v1",
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
            (
                ApiProvider::Openai,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
            (
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                "k3.1-pro-preview",
            ),
        ] {
            let mut body = json!({ "temperature": 0.3, "top_p": 0.8 });
            apply_kimi_code_fixed_sampling(&mut body, provider, base_url, model);
            assert_eq!(
                body["temperature"],
                json!(0.3),
                "{provider:?} {base_url} {model}"
            );
            assert_eq!(body["top_p"], json!(0.8), "{provider:?} {base_url} {model}");
        }
    }

    /// The direct-platform K3.1 spellings share the bare `kimi-k3` wire
    /// contract: the modern `max_completion_tokens` field and the
    /// fixed-sampling schema (no `temperature`/`top_p`), on the exact
    /// first-party route only.
    #[test]
    fn direct_moonshot_k31_uses_modern_token_field_and_fixed_sampling_only_on_exact_route() {
        for model in [
            crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            crate::config::MOONSHOT_KIMI_K31_PRO_HIGHSPEED_MODEL,
        ] {
            // Both direct-platform hosts ride the same exact-route gate.
            for base_url in [
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                "https://api.moonshot.cn/v1",
            ] {
                let mut direct = json!({
                    "max_tokens": 64,
                    "temperature": 0.2,
                    "top_p": 0.9,
                });
                apply_provider_token_limit(&mut direct, ApiProvider::Moonshot, base_url, model, 64);
                apply_direct_moonshot_fixed_sampling(
                    &mut direct,
                    ApiProvider::Moonshot,
                    base_url,
                    model,
                );
                assert_eq!(
                    direct["max_completion_tokens"],
                    json!(64),
                    "{model} {base_url}"
                );
                assert!(direct.get("max_tokens").is_none(), "{model} {base_url}");
                assert!(direct.get("temperature").is_none(), "{model} {base_url}");
                assert!(direct.get("top_p").is_none(), "{model} {base_url}");
            }
        }

        let mut neighbor = json!({
            "max_tokens": 64,
            "temperature": 0.2,
            "top_p": 0.9,
        });
        apply_provider_token_limit(
            &mut neighbor,
            ApiProvider::Moonshot,
            "https://proxy.example/v1",
            crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            64,
        );
        apply_direct_moonshot_fixed_sampling(
            &mut neighbor,
            ApiProvider::Moonshot,
            "https://proxy.example/v1",
            crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
        );
        assert_eq!(neighbor["max_tokens"], json!(64));
        assert!(neighbor.get("max_completion_tokens").is_none());
        assert_eq!(neighbor["temperature"], json!(0.2));
        assert_eq!(neighbor["top_p"], json!(0.9));
    }

    /// The membership endpoint keeps the legacy `max_tokens` field for the
    /// K3.1 family: only the exact direct route switches to
    /// `max_completion_tokens`, so a predicate swap between the two route
    /// gates would silently rewrite membership requests to a wire field the
    /// membership API does not document.
    #[test]
    fn kimi_k31_membership_keeps_the_legacy_max_tokens_field() {
        for model in [
            crate::config::KIMI_CODE_K31_PRO_MODEL,
            crate::config::KIMI_CODE_K31_PRO_HIGHSPEED_MODEL,
        ] {
            for base_url in [
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                "https://api.kimi.ai/coding/v1",
            ] {
                let mut body = json!({ "max_tokens": 64 });
                apply_provider_token_limit(&mut body, ApiProvider::Moonshot, base_url, model, 64);
                assert_eq!(body["max_tokens"], json!(64), "{model} {base_url}");
                assert!(
                    body.get("max_completion_tokens").is_none(),
                    "{model} {base_url}"
                );
            }
        }
    }

    #[test]
    fn direct_moonshot_k3_uses_top_level_effort_and_never_disables_thinking() {
        for (requested, expected) in [
            ("off", "low"),
            ("none", "low"),
            ("low", "low"),
            ("medium", "high"),
            ("high", "high"),
            ("xhigh", "max"),
            ("max", "max"),
        ] {
            let mut body = json!({
                "model": crate::config::MOONSHOT_KIMI_K3_MODEL,
                "thinking": { "type": "disabled" },
            });
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K3_MODEL,
                Some(requested),
            );

            assert_eq!(body["reasoning_effort"], json!(expected), "{requested}");
            assert!(body.get("thinking").is_none(), "{requested}: {body}");
        }

        let mut provider_default = json!({ "thinking": { "type": "enabled" } });
        apply_route_reasoning_controls(
            &mut provider_default,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            crate::config::MOONSHOT_KIMI_K3_MODEL,
            Some("auto"),
        );
        assert!(provider_default.get("thinking").is_none());
        assert!(provider_default.get("reasoning_effort").is_none());
    }

    #[test]
    fn direct_moonshot_k31_uses_top_level_effort_and_never_disables_thinking() {
        for model in [
            crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            crate::config::MOONSHOT_KIMI_K31_PRO_HIGHSPEED_MODEL,
        ] {
            for (requested, expected) in [
                ("off", "low"),
                ("none", "low"),
                ("low", "low"),
                ("medium", "high"),
                ("high", "high"),
                ("max", "max"),
            ] {
                let mut body = json!({
                    "model": model,
                    "thinking": { "type": "disabled" },
                });
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Moonshot,
                    crate::config::DEFAULT_MOONSHOT_BASE_URL,
                    model,
                    Some(requested),
                );

                assert_eq!(body["reasoning_effort"], json!(expected), "{requested}");
                assert!(body.get("thinking").is_none(), "{requested}: {body}");
            }
        }

        // Both direct-platform hosts at effort off specifically: the generic
        // Moonshot disabled payload must be replaced, never kept alongside —
        // the API rejects disabled-thinking requests for the K3.1 family.
        for base_url in [
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            "https://api.moonshot.cn/v1",
        ] {
            let mut body = json!({ "thinking": { "type": "disabled" } });
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Moonshot,
                base_url,
                crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
                Some("off"),
            );
            assert_eq!(body["reasoning_effort"], json!("low"), "{base_url}");
            assert!(body.get("thinking").is_none(), "{base_url}: {body}");
        }

        // An omitted effort leaves the provider default in control: a stale
        // generic `thinking` payload is still stripped, but no tier is
        // injected (the bare-K3 twin pins the same shape).
        let mut stale = json!({ "thinking": { "type": "disabled" } });
        apply_route_reasoning_controls(
            &mut stale,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            None,
        );
        assert_eq!(stale, json!({}), "omitted effort: {stale}");
    }

    #[test]
    fn kimi_k31_tool_round_gets_the_replay_placeholder_when_trace_was_dropped() {
        let body = || {
            json!({
                "model": "k3.1-pro",
                "messages": [
                    { "role": "user", "content": "Need the date" },
                    { "role": "assistant", "content": null, "tool_calls": [
                        { "id": "tool-1", "type": "function",
                          "function": { "name": "get_date", "arguments": "{}" } }
                    ] },
                    { "role": "user", "content": "2026-04-23" },
                ],
            })
        };

        for (base_url, model) in [
            (crate::config::DEFAULT_KIMI_CODE_BASE_URL, "k3.1-pro"),
            ("https://api.kimi.ai/coding/v1", "k3.1-pro"),
            (crate::config::DEFAULT_MOONSHOT_BASE_URL, "kimi-k3.1-pro"),
        ] {
            let mut wire = body();
            wire["model"] = json!(model);
            let sanitized = sanitize_thinking_mode_messages_for_route(
                &mut wire,
                model,
                Some("off"),
                ApiProvider::Moonshot,
                base_url,
            );
            assert!(sanitized.is_some(), "{base_url}: K3.1 is a replay gate");
            assert_eq!(
                wire["messages"][1]["reasoning_content"],
                json!(REASONING_REPLAY_PLACEHOLDER),
                "{base_url}: a dropped trace must replay as the placeholder"
            );
        }

        // Cross-product spellings do not inherit the other endpoint's replay
        // contract, even before config pairing validation runs.
        let mut crossed = body();
        assert!(
            sanitize_thinking_mode_messages_for_route(
                &mut crossed,
                "k3.1-pro",
                Some("off"),
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
            )
            .is_none()
        );

        // A custom gateway is not a replay gate: the trace stays absent.
        let mut gateway = body();
        assert!(
            sanitize_thinking_mode_messages_for_route(
                &mut gateway,
                "k3.1-pro",
                Some("off"),
                ApiProvider::Moonshot,
                "https://gateway.example/v1",
            )
            .is_none()
        );
        assert!(gateway["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn direct_moonshot_k3_uses_modern_token_field_and_fixed_sampling_only_on_exact_route() {
        let mut direct = json!({
            "max_tokens": 64,
            "temperature": 0.2,
            "top_p": 0.9,
        });
        apply_provider_token_limit(
            &mut direct,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            crate::config::MOONSHOT_KIMI_K3_MODEL,
            64,
        );
        apply_direct_moonshot_fixed_sampling(
            &mut direct,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            crate::config::MOONSHOT_KIMI_K3_MODEL,
        );
        assert_eq!(direct["max_completion_tokens"], json!(64));
        assert!(direct.get("max_tokens").is_none());
        assert!(direct.get("temperature").is_none());
        assert!(direct.get("top_p").is_none());

        let mut neighbor = json!({
            "max_tokens": 64,
            "temperature": 0.2,
            "top_p": 0.9,
        });
        apply_provider_token_limit(
            &mut neighbor,
            ApiProvider::Moonshot,
            "https://proxy.example/v1",
            crate::config::MOONSHOT_KIMI_K3_MODEL,
            64,
        );
        apply_direct_moonshot_fixed_sampling(
            &mut neighbor,
            ApiProvider::Moonshot,
            "https://proxy.example/v1",
            crate::config::MOONSHOT_KIMI_K3_MODEL,
        );
        assert_eq!(neighbor["max_tokens"], json!(64));
        assert!(neighbor.get("max_completion_tokens").is_none());
        assert_eq!(neighbor["temperature"], json!(0.2));
        assert_eq!(neighbor["top_p"], json!(0.9));
    }

    #[test]
    fn kimi_k31_direct_prepared_request_carries_an_explicit_override_cap() {
        // Review 5927442709: the resolved-route budget for K3.1 ids is the
        // documented maximum, so an operator override above the 131,072
        // default (here 262,144, under the 1M direct-route maximum) must
        // reach the wire as `max_completion_tokens` rather than being
        // silently clamped to the family default.
        let mut direct = json!({
            "temperature": 0.2,
        });
        apply_provider_token_limit(
            &mut direct,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            "kimi-k3.1-pro",
            262_144,
        );
        assert_eq!(direct["max_completion_tokens"], json!(262_144));
        assert!(direct.get("max_tokens").is_none());
    }

    #[test]
    fn direct_and_membership_k3_reasoning_dialects_do_not_cross_routes() {
        let mut membership = json!({});
        apply_route_reasoning_controls(
            &mut membership,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            crate::config::KIMI_CODE_K3_MODEL,
            Some("max"),
        );
        assert_eq!(
            membership["thinking"],
            json!({ "type": "enabled", "effort": "max" })
        );
        assert!(membership.get("reasoning_effort").is_none());

        for (base_url, model) in [
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::MOONSHOT_KIMI_K3_MODEL,
            ),
            (
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::KIMI_CODE_K3_MODEL,
            ),
            (
                "https://proxy.example/v1",
                crate::config::MOONSHOT_KIMI_K3_MODEL,
            ),
        ] {
            let mut neighbor = json!({});
            apply_route_reasoning_controls(
                &mut neighbor,
                ApiProvider::Moonshot,
                base_url,
                model,
                Some("max"),
            );
            assert_eq!(
                neighbor["thinking"],
                json!({ "type": "enabled" }),
                "{base_url} / {model}"
            );
            assert!(neighbor.get("reasoning_effort").is_none());
            assert!(neighbor.pointer("/thinking/effort").is_none());
        }
    }

    #[test]
    fn kimi_code_k3_effort_override_never_leaks_to_neighbor_routes() {
        for (base_url, model) in [
            (crate::config::DEFAULT_KIMI_CODE_BASE_URL, "kimi-k3"),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::DEFAULT_KIMI_CODE_MODEL,
            ),
            (crate::config::DEFAULT_MOONSHOT_BASE_URL, "k3"),
        ] {
            let mut body = json!({ "thinking": { "type": "enabled" } });
            apply_kimi_code_k3_reasoning_effort(
                &mut body,
                ApiProvider::Moonshot,
                base_url,
                model,
                Some("max"),
            );

            assert_eq!(body["thinking"], json!({ "type": "enabled" }));
            assert!(
                body.pointer("/thinking/effort").is_none(),
                "{base_url} / {model}"
            );
            assert!(body.get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn muse_spark_uses_meta_reasoning_effort_without_openai_token_rewrite() {
        let mut body = json!({
            "model": "muse-spark-1.1",
            "messages": [],
            "max_tokens": 8192,
        });

        apply_provider_token_limit(
            &mut body,
            ApiProvider::Meta,
            "https://api.meta.ai/v1",
            "muse-spark-1.1",
            8192,
        );
        apply_openai_reasoning_effort(&mut body, ApiProvider::Meta, "muse-spark-1.1", Some("max"));

        assert_eq!(body["max_tokens"], json!(8192));
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["reasoning_effort"], json!("xhigh"));
    }

    #[test]
    fn provider_regression_5853_muse_family_preserves_reasoning_effort() {
        for model in [
            "muse-spark-1.2",
            "muse-spark-1.3",
            "muse-spark-1.3-contributor",
            " MUSE-SPARK-1.3 ",
        ] {
            for (effort, wire) in [
                ("low", "low"),
                ("medium", "medium"),
                ("high", "high"),
                ("xhigh", "xhigh"),
                ("max", "xhigh"),
                ("ultra", "xhigh"),
            ] {
                let mut body = json!({"model": model});
                apply_openai_reasoning_effort(&mut body, ApiProvider::Meta, model, Some(effort));
                assert_eq!(body["reasoning_effort"], wire, "{model}, effort={effort}");
            }
        }
        for (provider, model, effort) in [
            (ApiProvider::Openai, "muse-spark-1.3", Some("high")),
            (ApiProvider::Meta, "muse-glimmer-fixture", Some("high")),
            (ApiProvider::Meta, "muse-sparks-fixture", Some("high")),
            (ApiProvider::Meta, "muse-spark-1.3", None),
        ] {
            let mut body = json!({"model": model});
            apply_openai_reasoning_effort(&mut body, provider, model, effort);
            assert!(
                body.get("reasoning_effort").is_none(),
                "{provider:?}, {model}"
            );
        }
    }

    #[test]
    fn openai_non_reasoning_model_omits_reasoning_only_fields() {
        let mut body = json!({
            "model": "gpt-4o",
            "messages": [],
            "max_tokens": 4096,
        });

        apply_provider_token_limit(
            &mut body,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            "gpt-4o",
            4096,
        );
        apply_openai_reasoning_effort(&mut body, ApiProvider::Openai, "gpt-4o", Some("high"));

        assert_eq!(
            body.get("max_tokens").and_then(serde_json::Value::as_u64),
            Some(4096)
        );
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn openai_provider_deepseek_compatible_model_keeps_chat_token_field() {
        let mut body = json!({
            "model": "deepseek-v4-pro",
            "messages": [],
            "max_tokens": 4096,
        });

        apply_provider_token_limit(
            &mut body,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            "deepseek-v4-pro",
            4096,
        );
        apply_openai_reasoning_effort(
            &mut body,
            ApiProvider::Openai,
            "deepseek-v4-pro",
            Some("high"),
        );

        assert_eq!(
            body.get("max_tokens").and_then(serde_json::Value::as_u64),
            Some(4096)
        );
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn deepseek_model_on_openai_provider_still_replays_reasoning_content() {
        // #1739 / #1694: a DeepSeek thinking model pointed at a
        // DeepSeek-compatible endpoint via the generic `openai` provider must
        // still replay reasoning_content, even though the provider itself does
        // not accept the field. Otherwise the thinking-mode API returns 400.
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Openai,
            "deepseek-v4-flash",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Openai,
            "deepseek-v4-pro",
            None,
        ));
        assert!(should_replay_reasoning_content_for_provider(
            ApiProvider::Openai,
            "deepseek-reasoner",
            Some("medium"),
        ));
        // The documented escape hatch still wins over model detection.
        assert!(!should_replay_reasoning_content_for_provider(
            ApiProvider::Openai,
            "deepseek-v4-flash",
            Some("off"),
        ));
    }

    #[test]
    fn generic_model_on_openai_provider_still_strips_reasoning_content() {
        // #1542 no-regression guard: a genuine non-DeepSeek model on the
        // openai provider must continue to have reasoning_content stripped.
        assert!(!should_replay_reasoning_content_for_provider(
            ApiProvider::Openai,
            "qwen3-coder",
            None,
        ));
        assert!(!should_replay_reasoning_content_for_provider(
            ApiProvider::Openai,
            "claude-sonnet-4-6",
            None,
        ));
    }

    #[test]
    fn suggestive_unknown_model_names_never_authorize_reasoning_replay() {
        for provider in [
            ApiProvider::Openai,
            ApiProvider::Deepseek,
            ApiProvider::Openrouter,
            ApiProvider::Moonshot,
            ApiProvider::Zai,
        ] {
            for model in [
                "foo-thinking",
                "foo-reasoner",
                "acme-reasoning",
                "future-reasoner-v9",
            ] {
                assert!(
                    !should_replay_reasoning_content_for_provider(provider, model, None),
                    "{provider:?} {model}"
                );
                assert!(
                    !is_reasoning_model_for_stream(provider, model),
                    "stream classification must fail closed too: {provider:?} {model}"
                );
            }
        }
    }

    #[test]
    fn stream_classifies_deepseek_model_on_openai_provider_as_reasoning() {
        // #1739: the SSE parser must treat a DeepSeek thinking model on the
        // generic `openai` provider (DeepSeek-compatible endpoint) as a
        // reasoning model, or incoming `reasoning_content` tokens are stored
        // as answer text and the subsequent replay still 400s.
        assert!(is_reasoning_model_for_stream(
            ApiProvider::Openai,
            "deepseek-v4-flash"
        ));
        assert!(is_reasoning_model_for_stream(
            ApiProvider::Openai,
            "deepseek-v4-pro"
        ));
        assert!(is_reasoning_model_for_stream(
            ApiProvider::Openai,
            "deepseek-reasoner"
        ));
        // Native DeepSeek provider was already correct; stays correct.
        assert!(is_reasoning_model_for_stream(
            ApiProvider::Deepseek,
            "deepseek-v4-pro"
        ));
    }

    #[test]
    fn zai_tiered_effort_applies_to_glm_5_2_and_glm_5_3_but_not_5_1() {
        let zai = crate::config::DEFAULT_ZAI_BASE_URL;
        // GLM-5.3 and GLM-5.3-Flash inherit GLM-5.2's reasoning_options
        // (effort high/max), so they must take the same tiered wire path.
        for model in [
            crate::config::ZAI_GLM_5_2_MODEL,
            crate::config::ZAI_GLM_5_3_MODEL,
            crate::config::ZAI_GLM_5_3_FLASH_MODEL,
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(&mut body, ApiProvider::Zai, zai, model, Some("max"));
            assert_eq!(body["reasoning_effort"], json!("max"), "{model} at max");

            let mut body = json!({});
            apply_route_reasoning_controls(&mut body, ApiProvider::Zai, zai, model, Some("high"));
            assert_eq!(body["reasoning_effort"], json!("high"), "{model} at high");
        }

        // GLM-5.1 and GLM-5-Turbo keep only the generic thinking control.
        for model in [
            crate::config::ZAI_GLM_5_1_MODEL,
            crate::config::ZAI_GLM_5_TURBO_MODEL,
        ] {
            let mut body = json!({});
            apply_route_reasoning_controls(&mut body, ApiProvider::Zai, zai, model, Some("max"));
            assert!(
                body.get("reasoning_effort").is_none(),
                "{model} must not receive tiered effort"
            );
        }

        // A compatible gateway is not evidence of the Z.ai dialect, for 5.3
        // exactly as for 5.2.
        let mut body = json!({"thinking": {"type": "enabled"}});
        apply_route_reasoning_controls(
            &mut body,
            ApiProvider::Zai,
            "https://gateway.example.com/v1",
            crate::config::ZAI_GLM_5_3_MODEL,
            Some("max"),
        );
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn zai_forced_thinking_models_never_send_thinking_disabled() {
        // BigModel and Z.ai document GLM-5.3 / GLM-5.3-Flash as forced-thinking:
        // `thinking.type: "disabled"` errors, effort accepts only low/high/max,
        // and the migration note for a former `disabled` payload is
        // `enabled` + `reasoning_effort: "low"`. Both hosts of the first-party
        // open platform — api.z.ai and open.bigmodel.cn — get the rewrite.
        for zai in [
            crate::config::DEFAULT_ZAI_BASE_URL,
            "https://open.bigmodel.cn/api/paas/v4",
        ] {
            for model in [
                crate::config::ZAI_GLM_5_3_MODEL,
                crate::config::ZAI_GLM_5_3_FLASH_MODEL,
            ] {
                let mut body = json!({});
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Zai,
                    zai,
                    model,
                    Some("off"),
                );
                assert_eq!(
                    body["thinking"]["type"],
                    json!("enabled"),
                    "{model} must not send the rejected disabled toggle"
                );
                assert_eq!(
                    body["reasoning_effort"],
                    json!("low"),
                    "{model} off becomes low"
                );

                let mut body = json!({});
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Zai,
                    zai,
                    model,
                    Some("low"),
                );
                assert_eq!(
                    body["reasoning_effort"],
                    json!("low"),
                    "{model} low is native"
                );

                let mut body = json!({});
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Zai,
                    zai,
                    model,
                    Some("medium"),
                );
                assert_eq!(
                    body["reasoning_effort"],
                    json!("high"),
                    "{model} medium maps to high"
                );

                let mut body = json!({});
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Zai,
                    zai,
                    model,
                    Some("max"),
                );
                assert_eq!(
                    body["reasoning_effort"],
                    json!("max"),
                    "{model} max stays max"
                );

                // Unknown legacy values leave the field omitted so the API keeps
                // its documented default; nothing may reintroduce `disabled`.
                let mut body = json!({});
                apply_route_reasoning_controls(
                    &mut body,
                    ApiProvider::Zai,
                    zai,
                    model,
                    Some("auto"),
                );
                assert!(
                    body.get("reasoning_effort").is_none(),
                    "{model} auto stays omitted"
                );
                assert_ne!(body["thinking"]["type"], json!("disabled"));
            }

            // GLM-5.2 honours the generic disabled toggle on both hosts. On
            // BigModel that toggle now reaches the API (its docs still list
            // `disabled` for GLM-5.2) instead of being stripped by the
            // fail-closed gateway path.
            let mut body = json!({});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Zai,
                zai,
                crate::config::ZAI_GLM_5_2_MODEL,
                Some("off"),
            );
            assert_eq!(body["thinking"]["type"], json!("disabled"));
            assert!(body.get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn zai_bigmodel_adjacent_routes_stay_fail_closed() {
        // BigModel's `/preview` product and a plain-http neighbor are not the
        // documented Chat dialect, so they keep the gateway treatment: no
        // Z.ai reasoning fields, including on a forced-thinking model.
        for neighboring_route in [
            "https://open.bigmodel.cn/api/paas/v4/preview",
            "http://open.bigmodel.cn/api/paas/v4",
        ] {
            let mut body = json!({"thinking": {"type": "enabled"}});
            apply_route_reasoning_controls(
                &mut body,
                ApiProvider::Zai,
                neighboring_route,
                crate::config::ZAI_GLM_5_3_MODEL,
                Some("max"),
            );
            assert!(
                body.get("reasoning_effort").is_none(),
                "{neighboring_route} must not gain tiered effort"
            );
            assert!(
                body.get("thinking").is_none(),
                "{neighboring_route} must not keep the Z.ai thinking object"
            );
        }
    }

    #[test]
    fn stream_classifies_known_large_reasoning_models_as_reasoning() {
        // Xiaomi MiMo and OpenRouter/Qwen/Trinity can stream private reasoning through a
        // `reasoning` delta without using a DeepSeek-looking model name. The
        // renderer must still route that field into Thinking cells instead
        // of plain assistant prose.
        assert!(
            is_reasoning_model_for_stream(ApiProvider::XiaomiMimo, "mimo-v2.5-pro"),
            "mimo-v2.5-pro should stream reasoning as thinking on Xiaomi MiMo"
        );
        assert!(
            is_reasoning_model_for_stream(ApiProvider::Arcee, "trinity-large-thinking"),
            "trinity-large-thinking should stream reasoning as thinking on direct Arcee"
        );
        assert!(
            is_reasoning_model_for_stream(ApiProvider::Zai, "GLM-5.2"),
            "GLM-5.2 should stream reasoning_content as thinking on direct Z.ai"
        );
        assert!(
            is_reasoning_model_for_stream(ApiProvider::Zai, "GLM-5.3"),
            "GLM-5.3 inherits GLM-5.2's reasoning capability on direct Z.ai"
        );
        for model in [
            "arcee-ai/trinity-large-thinking",
            "minimax/minimax-m3",
            "xiaomi/mimo-v2.5-pro",
        ] {
            assert!(
                is_reasoning_model_for_stream(ApiProvider::Openrouter, model),
                "{model} should stream reasoning as thinking on OpenRouter"
            );
        }
    }

    #[test]
    fn stream_does_not_classify_generic_model_as_reasoning() {
        // #1542 no-regression guard: a genuine non-DeepSeek model on the
        // openai provider must NOT be treated as a reasoning model, so the
        // parser keeps inlining any `reasoning_content` it emits as text.
        assert!(!is_reasoning_model_for_stream(
            ApiProvider::Openai,
            "qwen3-coder"
        ));
        assert!(!is_reasoning_model_for_stream(
            ApiProvider::Openai,
            "claude-sonnet-4-6"
        ));
        // Non-DeepSeek model on a reasoning-aware provider is also unchanged.
        assert!(!is_reasoning_model_for_stream(
            ApiProvider::Deepseek,
            "qwen3-coder"
        ));
    }

    #[test]
    fn stream_classification_matches_replay_predicate() {
        // The streaming classifier and the replay predicate must agree on
        // model identity, or stream parsing and message sanitisation disagree
        // about where reasoning tokens live. Effort=None isolates the
        // model/provider dimension shared by both.
        for model in ["deepseek-v4-pro", "deepseek-reasoner", "qwen3-coder"] {
            for provider in [ApiProvider::Openai, ApiProvider::Deepseek] {
                assert_eq!(
                    is_reasoning_model_for_stream(provider, model),
                    should_replay_reasoning_content_for_provider(provider, model, None),
                    "stream vs replay disagree for {model} on {provider:?}"
                );
            }
        }
    }

    fn single_tool_request(name: &str, schema: serde_json::Value) -> MessageRequest {
        MessageRequest {
            model: crate::config::KIMI_CODE_K3_MODEL.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "probe".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![Tool {
                tool_type: None,
                name: name.to_string(),
                description: "Probe the route's schema whitelist.".to_string(),
                input_schema: schema,
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: None,
                cache_control: None,
            }]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        }
    }

    fn digit_led_name_probe_tool(name: &str) -> crate::models::Tool {
        crate::models::Tool {
            tool_type: None,
            name: name.to_string(),
            description: "probe".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }
    }

    #[test]
    fn moonshot_wire_prefixes_digit_led_tool_names_to_the_documented_pattern() {
        // Kimi's function-call name pattern is
        // `^[a-zA-Z_][a-zA-Z0-9-_]{0,127}$` (platform.kimi.ai tool-use
        // documents, fetched 2026-11-05): a leading digit sits outside the
        // supported set and `to_api_tool_name` only escapes characters the
        // pattern cannot express anywhere. The Moonshot path gives such a
        // name a `_` prefix; every other provider keeps the name unmodified.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            digit_led_name_probe_tool("mcp__server__tool"),
        ]);
        request.tool_choice = Some(json!({"type": "tool", "name": "3d_render"}));

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        let tools = body.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(tools[0]["function"]["name"], json!("_3d_render"));
        assert_eq!(
            tools[1]["function"]["name"],
            json!("mcp__server__tool"),
            "names already inside the pattern stay untouched"
        );
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("_3d_render"),
            "a forced call must name the same wire spelling the tools array carries"
        );

        // A non-Moonshot provider has no documented leading-character ban and
        // keeps the raw name.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool("3d_render")]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("OpenAI wire body");
        assert_eq!(
            body.body["tools"][0]["function"]["name"],
            json!("3d_render"),
            "other providers are not touched"
        );
    }

    #[test]
    fn moonshot_wire_drops_the_digit_led_tool_when_its_wire_name_collides() {
        // Registry keys `3d_render` and `_3d_render` are distinct and can
        // coexist; minting both onto `_3d_render` would advertise two
        // schemas under one wire name, and dispatch's exact-match precedence
        // would then route every `_3d_render` call onto the underscore
        // sibling regardless of which description the model read (review
        // 5886233560). The digit-led tool is dropped from THIS request
        // instead: the array carries only the genuine underscore tool, the
        // drop is reported like the schema drops, and forcing either
        // spelling bails instead of dispatching ambiguously.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        let mut underscore_probe = digit_led_name_probe_tool("_3d_render");
        underscore_probe.description = "underscore probe".to_string();
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            underscore_probe,
        ]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        let tools = body.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(
            tools.len(),
            1,
            "the colliding digit-led tool must be dropped: {tools:?}"
        );
        assert_eq!(tools[0]["function"]["name"], json!("_3d_render"));
        assert_eq!(
            tools[0]["function"]["description"],
            json!("underscore probe"),
            "the surviving entry must be the genuine underscore tool: {tools:?}"
        );
        assert_eq!(
            body.omitted_tool_names,
            vec!["3d_render".to_string()],
            "the drop must be reported under its registry spelling so forced \
             choice can refuse the shadowed name"
        );
    }

    #[test]
    fn moonshot_wire_keeps_a_hyphenated_mint_whose_raw_twin_encodes_away() {
        // Review 4604994816: the reserved-name wall must compare the
        // registry's names in the SAME encoding as the mint. Raw
        // `3d-render` encodes to `3d--render` and mints to `_3d--render`;
        // raw `_3d--render` encodes to `_3d----render`. Comparing the
        // minted spelling against the RAW registry name `_3d--render`
        // falsely collided a pair that stays distinct on the wire and
        // dropped the digit-led tool (and refused its forced choice) for a
        // custom catalog.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut hyphen_probe = digit_led_name_probe_tool("3d-render");
        hyphen_probe.description = "hyphen probe".to_string();
        request.tools = Some(vec![hyphen_probe, digit_led_name_probe_tool("_3d--render")]);
        request.tool_choice = Some(json!({"type": "tool", "name": "3d-render"}));

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        let tools = body.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(
            tools.len(),
            2,
            "the encoded forms are distinct, so nothing is dropped: {tools:?}"
        );
        assert_eq!(
            tools[0]["function"]["name"],
            json!("_3d--render"),
            "the digit-led tool carries its minted wire spelling"
        );
        assert_eq!(
            tools[1]["function"]["name"],
            json!("_3d----render"),
            "the raw underscore tool keeps its own encoded spelling"
        );
        assert!(
            body.omitted_tool_names.is_empty(),
            "no name pair collides after encoding: {:?}",
            body.omitted_tool_names
        );
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("_3d--render"),
            "the forced choice survives for the minted tool"
        );
    }

    #[test]
    fn moonshot_mint_owners_reflect_the_post_filtered_wire_exactly() {
        // The ownership map dispatch resolves through must be the mapping
        // the OUTGOING request actually advertised (review 5915692444): a
        // live mint lists its owner; a collision- or projection-dropped
        // digit-led tool lists nothing, so dispatch can never claim its
        // spelling through the engine's active set.
        // Live mint: `3d_render` survives and owns `_3d_render`.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("3d_render")]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");
        assert_eq!(
            body.moonshot_mint_owners
                .get("3d_render")
                .map(String::as_str),
            Some("_3d_render"),
            "a surviving digit-led tool owns its mint in the post-filter map"
        );

        // Collision drop: the raw `_3d_render` twin wins the spelling, so
        // the digit-led tool went out on NO wire name and owns no mint —
        // the map must be empty for it even though it stayed active.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            digit_led_name_probe_tool("_3d_render"),
        ]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");
        assert!(
            !body.moonshot_mint_owners.contains_key("3d_render"),
            "a collision-dropped tool owns no mint: {:?}",
            body.moonshot_mint_owners
        );

        // Length drop: a 128-character digit-led name mints past the cap
        // and is dropped whole — no mint, no owner.
        let long_name = format!("3{}", "a".repeat(127));
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool(&long_name)]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");
        assert!(
            !body.moonshot_mint_owners.contains_key(&long_name),
            "a length-dropped tool owns no mint"
        );

        // Non-Moonshot routes never mint: the map stays empty.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("3d_render")]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("OpenAI wire body");
        assert!(body.moonshot_mint_owners.is_empty());
    }

    #[test]
    fn moonshot_mint_owners_survive_the_response_codec_for_hyphenated_names() {
        // Review 5916467676: the wire mint rides on the ENCODED name —
        // registry `3d-render` encodes to `3d--render` and mints to
        // `_3d--render` — but dispatch receives response names AFTER
        // from_api_tool_name turns `_3d--render` back into `_3d-render`.
        // The ownership map must therefore store the DECODED minted
        // identity, or its reverse lookup misses exactly the names the
        // codec changed.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("3d-render")]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        // The wire body carries the encoded+minted spelling...
        assert_eq!(
            body.body["tools"][0]["function"]["name"],
            json!("_3d--render"),
            "a hyphenated digit-led name encodes before the mint"
        );
        // ...while the ownership map carries the DECODED identity the
        // response decoder will hand dispatch.
        assert_eq!(
            body.moonshot_mint_owners
                .get("3d-render")
                .map(String::as_str),
            Some("_3d-render"),
            "the map must store the post-codec minted identity"
        );
        assert_eq!(
            crate::client::from_api_tool_name("_3d--render"),
            "_3d-render",
            "codec premise: the wire spelling decodes past the raw map value"
        );
    }

    #[test]
    fn moonshot_wire_refuses_forcing_the_shadowed_name_but_allows_the_survivor() {
        // With the digit-led twin dropped for the collision, the wire name
        // `_3d_render` stays advertised by the surviving underscore tool, so
        // forcing THAT spelling proceeds unambiguously. Forcing the dropped
        // digit-led registry name bails: it would map onto a wire name this
        // request's drop shadows (review 5886233560).
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut underscore_probe = digit_led_name_probe_tool("_3d_render");
        underscore_probe.description = "underscore probe".to_string();
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            underscore_probe,
        ]);
        request.tool_choice = Some(json!({"type": "tool", "name": "3d_render"}));

        let error = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("forcing the shadowed registry spelling must bail");
        let message = error.to_string();
        assert!(
            message.contains("_3d_render"),
            "the bail must name the shadowed wire spelling: {message}"
        );

        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut underscore_probe = digit_led_name_probe_tool("_3d_render");
        underscore_probe.description = "underscore probe".to_string();
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            underscore_probe,
        ]);
        request.tool_choice = Some(json!({"type": "tool", "name": "_3d_render"}));

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("forcing the surviving underscore tool must proceed");
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("_3d_render"),
            "the surviving tool stays forceable under its own spelling"
        );
        assert!(
            body.body["tools"]
                .as_array()
                .expect("tools on the wire")
                .len()
                == 1,
            "only the underscore tool is advertised"
        );
    }

    #[test]
    fn moonshot_wire_advertises_the_survivor_when_a_schema_dropped_sibling_held_the_minted_name() {
        // Registry keys `3d_render` and `_3d_render` can coexist while the
        // underscore sibling's schema drops it from THIS request. The
        // collision check counts only the tools this request still carries,
        // so the valid digit-led tool keeps its minted spelling instead of
        // being suppressed by a sibling that is not on the wire.
        //
        // This test previously pinned the opposite (review 5910671961): the
        // collision set was the PRE-sanitize registry catalog, so the
        // schema-dropped `_3d_render` matched the mint and the LIVE
        // `3d_render` was deleted too — leaving the request with no tools at
        // all. Nothing can misroute in the new shape: the response owner map
        // is built from the advertised tools array and
        // `resolve_tool_definition` claims a request-owned mint before the
        // raw exact lookup, so `_3d_render` always answers for `3d_render`.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut invalid_underscore = digit_led_name_probe_tool("_3d_render");
        invalid_underscore.description = "invalid sibling".to_string();
        // A non-object parameters root is rejected outright by the Kimi
        // candidate validator, so this sibling cannot survive sanitization.
        invalid_underscore.input_schema = json!({"type": "string"});
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            invalid_underscore,
        ]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        let tools = body
            .body
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            tools.len(),
            1,
            "the live digit-led tool survives its schema-dropped sibling: {tools:?}"
        );
        assert_eq!(
            tools[0]["function"]["name"],
            json!("_3d_render"),
            "the survivor is advertised under its minted spelling"
        );
        assert_eq!(
            body.omitted_tool_names,
            vec!["_3d_render".to_string()],
            "only the schema drop is reported, under its registry spelling"
        );
        assert_eq!(
            body.moonshot_mint_owners
                .get("3d_render")
                .map(String::as_str),
            Some("_3d_render"),
            "the survivor owns its mint in the post-filter map"
        );

        // Forcing the surviving digit-led registry name maps onto its minted
        // wire spelling...
        let mut forced_request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        forced_request.reasoning_effort = Some("off".to_string());
        let mut invalid_underscore = digit_led_name_probe_tool("_3d_render");
        invalid_underscore.input_schema = json!({"type": "string"});
        forced_request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            invalid_underscore,
        ]);
        forced_request.tool_choice = Some(json!({"type": "tool", "name": "3d_render"}));
        let forced_body = crate::client::chat::build_chat_wire_body(
            &forced_request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("forcing the surviving digit-led tool must proceed");
        assert_eq!(
            forced_body.body["tool_choice"]["function"]["name"],
            json!("_3d_render"),
            "the forced choice rides the same minted wire spelling"
        );

        // ...while forcing the schema-dropped underscore registry spelling
        // still fails: it is not offered and no minted alias answers for it
        // (review 5897491074).
        let mut refused_request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        refused_request.reasoning_effort = Some("off".to_string());
        let mut invalid_underscore = digit_led_name_probe_tool("_3d_render");
        invalid_underscore.input_schema = json!({"type": "string"});
        refused_request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            invalid_underscore,
        ]);
        refused_request.tool_choice = Some(json!({"type": "tool", "name": "_3d_render"}));
        let error = crate::client::chat::build_chat_wire_body(
            &refused_request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("forcing the schema-dropped sibling must bail");
        assert!(
            error.to_string().contains("not offered"),
            "the bail must name the offered predicate: {error}"
        );
    }

    #[test]
    fn schema_dropped_sibling_never_suppresses_or_lends_to_a_live_digit_led_tool() {
        // Regression: the mint collision check must read the tools THIS
        // request carries, never the pre-sanitize registry catalog. A
        // sibling that schema sanitization already removed must not delete a
        // live tool, and must not lend its handler to the minted spelling
        // either — the response owner map is built from the advertised tools
        // array and `moonshot_response_tool_name` resolves through it, so
        // `_3d_render` answers for `3d_render` and nothing else.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut invalid_underscore = digit_led_name_probe_tool("_3d_render");
        invalid_underscore.input_schema = json!({"type": "string"});
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            invalid_underscore,
        ]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        let advertised = body
            .body
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            advertised.len(),
            1,
            "a schema-dropped sibling must not suppress a live tool: {advertised:?}"
        );

        let owners = super::moonshot_response_tool_owners(&body.body, &body.moonshot_mint_owners)
            .expect("the advertised tools array must map to owners");
        assert_eq!(
            super::moonshot_response_tool_name("_3d_render", &owners)
                .expect("the minted spelling must resolve to this request's owner"),
            "3d_render",
            "the minted spelling must resolve to the survivor, never to the removed sibling"
        );
    }

    #[test]
    fn moonshot_wire_drops_a_digit_led_tool_whose_minted_name_exceeds_the_maximum() {
        // The documented pattern caps names at 128 characters and minting
        // adds one, so a 127-character digit-led name survives at the exact
        // boundary (minted = 128) and a 128-character name would mint to 129
        // — that tool is dropped instead of baiting a whole-request 400
        // (review thread on 5896144003).
        let name_127 = format!("3{}", "a".repeat(126));
        let name_128 = format!("3{}", "a".repeat(127));
        assert_eq!(name_127.len(), 127);
        assert_eq!(name_128.len(), 128);
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut overlong = digit_led_name_probe_tool(&name_128);
        overlong.description = "overlong".to_string();
        request.tools = Some(vec![digit_led_name_probe_tool(&name_127), overlong]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("Moonshot wire body");

        let tools = body.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(
            tools.len(),
            1,
            "only the boundary-surviving tool is advertised: {tools:?}"
        );
        let minted = format!("_{name_127}");
        assert_eq!(minted.len(), 128, "the survivor mints to exactly the cap");
        assert_eq!(tools[0]["function"]["name"], json!(minted));
        assert_eq!(
            body.omitted_tool_names,
            vec![name_128.clone()],
            "the overlong tool is dropped under its registry spelling"
        );

        // Forcing the dropped tool fails fast; forcing the survivor
        // proceeds.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut overlong = digit_led_name_probe_tool(&name_128);
        overlong.description = "overlong".to_string();
        request.tools = Some(vec![digit_led_name_probe_tool(&name_127), overlong]);
        request.tool_choice = Some(json!({"type": "tool", "name": name_128}));
        let error = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("forcing the overlong-dropped tool must bail");
        assert!(
            error.to_string().contains("not offered"),
            "the bail must name the offered predicate: {error}"
        );

        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool(&name_127)]);
        request.tool_choice = Some(json!({"type": "tool", "name": name_127}));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("forcing the boundary survivor must proceed");
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!(minted),
            "the forced call names the minted wire spelling"
        );
    }

    fn sampling_probe_request(model: &str) -> crate::models::MessageRequest {
        crate::models::MessageRequest {
            model: model.to_string(),
            messages: vec![crate::models::Message {
                role: crate::models::Role::User,
                content: vec![crate::models::ContentBlock::Text {
                    text: "probe sampling".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 64,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: Some(0.3),
            top_p: Some(0.8),
        }
    }

    // Round-11 review (test teeth): "reasoning_effort is removed on every
    // legacy route" was only observable through the explicit-`off` path —
    // every existing legacy-route test sends effort None or "off", so
    // moving the `remove` below the off early-return stayed green while a
    // `high` selection leaked the generic field onto a route whose contract
    // omits it. This pin sends a concrete tier and asserts the field never
    // reaches the wire, on every legacy id.
    #[test]
    fn legacy_routes_strip_a_concrete_reasoning_effort_selection() {
        for model in [
            crate::config::MOONSHOT_KIMI_K2_6_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_HIGHSPEED_MODEL,
        ] {
            let mut request = sampling_probe_request(model);
            request.reasoning_effort = Some("high".to_string());
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                false,
            )
            .unwrap_or_else(|error| panic!("legacy route {model} must build: {error}"));
            assert!(
                body.body.get("reasoning_effort").is_none(),
                "{model}: the legacy route must not carry a reasoning_effort field"
            );
        }
    }

    #[test]
    fn moonshot_replay_rewrites_owned_and_passes_through_unowned_identities() {
        use crate::models::{ContentBlock, Message, Role};

        let request_for = |name: &str, tools: Vec<crate::models::Tool>| {
            let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
            request.messages = vec![
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call-probe".to_string(),
                        name: name.to_string(),
                        input: json!({"path": "scene.glb"}),
                        caller: None,
                        thought_signature: None,
                    }],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-probe".to_string(),
                        content: "rendered".to_string(),
                        is_error: None,
                        content_blocks: None,
                    }],
                },
            ];
            request.tools = Some(tools);
            request
        };

        let minted = crate::client::chat::build_chat_wire_body(
            &request_for("3d_render", vec![digit_led_name_probe_tool("3d_render")]),
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the request owner permits this mint");
        assert_eq!(
            minted.body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!("_3d_render")
        );

        let raw = crate::client::chat::build_chat_wire_body(
            &request_for("_3d_render", vec![digit_led_name_probe_tool("_3d_render")]),
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("a raw underscore owner keeps its identity");
        assert_eq!(
            raw.body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!("_3d_render")
        );

        let wedged = crate::client::chat::build_chat_wire_body(
            &request_for(
                "3d_render",
                vec![
                    digit_led_name_probe_tool("3d_render"),
                    digit_led_name_probe_tool("_3d_render"),
                ],
            ),
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("an unownable history name must not wedge the request build (review 6061318874)");
        // The `3d_render` history call has no mint owner (its mint collides
        // with the raw `_3d_render` sibling and the digit-led spelling lost),
        // but digit-led identities re-mint for HISTORY unconditionally
        // (round-14 review): the entry is inert replay context, and the
        // re-mint keeps the replayed name pattern-valid and byte-stable
        // instead of shipping the raw pattern-violating spelling.
        assert_eq!(
            wedged.body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!("_3d_render")
        );

        // Owner-vanished (round-14 review): the digit-led tool is entirely
        // absent from this request — an MCP disconnect — and the replayed
        // call still re-mints to the same pattern-valid wire form it had
        // when it was offered, so provider-visible history bytes do not
        // flip between requests.
        let vanished = crate::client::chat::build_chat_wire_body(
            &request_for("3d_render", vec![digit_led_name_probe_tool("plain_tool")]),
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("a vanished mint owner must not wedge the request build");
        assert_eq!(
            vanished.body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!("_3d_render")
        );

        // Note on the canonical-decode failure branch: the outbound builder
        // canonical-encodes history tool-call names before identity
        // application, so a decode failure is not reachable through this
        // seam (an earlier draft of this test tried `foo.bar` and the wire
        // carried its canonical `foo-x00002E-bar` spelling). The pass-through
        // branch stays as defense for any future name source that is not
        // pre-encoded.
    }

    #[test]
    fn direct_current_models_share_the_strict_sampling_and_tool_choice_intersection() {
        for model in [
            crate::config::MOONSHOT_KIMI_K3_MODEL,
            crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            crate::config::MOONSHOT_KIMI_K31_PRO_HIGHSPEED_MODEL,
            crate::config::MOONSHOT_KIMI_K2_6_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_HIGHSPEED_MODEL,
        ] {
            let mut request = sampling_probe_request(model);
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                false,
            )
            .expect("supported direct model");
            assert!(body.body.get("temperature").is_none(), "{model}");
            assert!(body.body.get("top_p").is_none(), "{model}");
            assert!(body.body.get("max_tokens").is_none(), "{model}");
            assert_eq!(body.body["max_completion_tokens"], json!(64), "{model}");

            let required_supported =
                crate::client::chat::moonshot_route_supports_required_tool_choice(
                    ApiProvider::Moonshot,
                    crate::config::DEFAULT_MOONSHOT_BASE_URL,
                    model,
                );
            if required_supported {
                // models-overview's K3-series column documents
                // auto/none/required, and strict_tool_mode itself emits
                // `required`: the K3 routes must carry it (review
                // 4689524065). Anthropic-shaped `any` maps onto `required`
                // rather than degrading to `auto`.
                for (choice, expected) in [
                    (json!("required"), json!("required")),
                    (json!({"type": "any"}), json!("required")),
                ] {
                    request.tool_choice = Some(choice);
                    let body = crate::client::chat::build_chat_wire_body(
                        &request,
                        ApiProvider::Moonshot,
                        crate::config::DEFAULT_MOONSHOT_BASE_URL,
                        false,
                    )
                    .unwrap_or_else(|error| panic!("K3 route must accept forced choice: {error}"));
                    assert_eq!(body.body["tool_choice"], expected, "{model}");
                }
            } else {
                for choice in [json!("required"), json!({"type": "any"})] {
                    request.tool_choice = Some(choice);
                    let error = crate::client::chat::build_chat_wire_body(
                        &request,
                        ApiProvider::Moonshot,
                        crate::config::DEFAULT_MOONSHOT_BASE_URL,
                        false,
                    )
                    .err()
                    .expect("forced semantics must not degrade to auto");
                    assert!(
                        error.to_string().contains("will not be weakened"),
                        "{error}"
                    );
                }
            }
            for choice in [json!("auto"), json!("none")] {
                request.tool_choice = Some(choice.clone());
                let body = crate::client::chat::build_chat_wire_body(
                    &request,
                    ApiProvider::Moonshot,
                    crate::config::DEFAULT_MOONSHOT_BASE_URL,
                    false,
                )
                .expect("auto/none remain expressible");
                assert_eq!(body.body["tool_choice"], choice);
            }
        }

        let mut other = sampling_probe_request("gpt-5.5");
        other.tools = Some(vec![digit_led_name_probe_tool("probe")]);
        other.tool_choice = Some(json!({"type": "any"}));
        let body = crate::client::chat::build_chat_wire_body(
            &other,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("other providers keep their existing mapping");
        assert_eq!(body.body["tool_choice"], json!("auto"));
    }

    #[test]
    fn tool_choice_is_refused_only_when_it_would_reach_the_wire() {
        // Round-9 review (P3, routes): `strict_tool_mode` passes `required`
        // on every tool-bearing turn. When the strict projection drops every
        // tool of a legacy route's request, the body carries neither `tools`
        // nor `tool_choice`; refusing the choice there failed the request
        // locally where base simply sent it without the field.
        for model in [
            crate::config::MOONSHOT_KIMI_K2_6_MODEL,
            crate::config::MOONSHOT_KIMI_K2_7_CODE_MODEL,
        ] {
            let mut request = sampling_probe_request(model);
            let mut dropped = digit_led_name_probe_tool("probe");
            // A bound is outside the strict intersection: the tool is
            // dropped individually and the body ends up tool-less.
            dropped.input_schema = json!({
                "type": "object",
                "properties": {"path": {"type": "string", "minLength": 1}},
                "required": ["path"]
            });
            request.tools = Some(vec![dropped]);
            request.tool_choice = Some(json!("required"));
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                false,
            )
            .expect("a tool-less body carries no tool_choice to refuse");
            assert!(body.body.get("tools").is_none(), "{model}");
            assert!(body.body.get("tool_choice").is_none(), "{model}");
            assert_eq!(body.omitted_tool_names, ["probe"], "{model}");

            // Control: the same choice beside a surviving tool is still
            // refused on this route rather than weakened to `auto`.
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            let error = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                false,
            )
            .err()
            .expect("forced semantics must not degrade to auto");
            assert!(
                error.to_string().contains("will not be weakened"),
                "{model}: {error}"
            );
        }
    }

    #[test]
    fn membership_k3_routes_carry_required_and_map_any_onto_it() {
        // The membership endpoint serves the same underlying K3 family the
        // direct models-overview column documents, so `required` — and the
        // Anthropic-shaped `any` — must survive there too (review
        // 4689524065). The fixed-thinking membership K2.7 highspeed id keeps
        // the K2 restriction instead.
        for (base_url, model) in [
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K3_MODEL,
            ),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K3_256K_MODEL,
            ),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
        ] {
            let mut request = sampling_probe_request(model);
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            for (choice, expected) in [
                (json!("required"), json!("required")),
                (json!({"type": "any"}), json!("required")),
            ] {
                request.tool_choice = Some(choice);
                let body = crate::client::chat::build_chat_wire_body(
                    &request,
                    ApiProvider::Moonshot,
                    base_url,
                    false,
                )
                .unwrap_or_else(|error| panic!("membership K3 must carry forced choice: {error}"));
                assert_eq!(body.body["tool_choice"], expected, "{model}");
            }
        }

        // Round-13 coverage: the membership DEFAULT id (`kimi-for-coding`)
        // is the route `strict_tool_mode`'s auto-`required` hits on every
        // tool-bearing turn — the exact conflict the CONFIGURATION
        // disclosure describes — and both membership legacy ids keep the
        // K2 restriction, refusing exactly like the direct K2 ids.
        for model in [
            crate::config::DEFAULT_KIMI_CODE_MODEL,
            crate::config::KIMI_CODE_HIGHSPEED_MODEL,
        ] {
            let mut request = sampling_probe_request(model);
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            request.tool_choice = Some(json!("required"));
            let error = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                false,
            )
            .err()
            .unwrap_or_else(|| panic!("{model} must refuse required"));
            let error = error.to_string();
            assert!(error.contains("will not be weakened"), "{model}: {error}");
        }
    }

    #[test]
    fn membership_k3_thinking_disabled_refuses_forced_choice_at_the_request_boundary() {
        // Round-19 review P2 (request boundary): the engine's turn selector
        // downgrades the forced choice for a membership K3 route whose
        // thinking is explicitly disabled (the Kimi Code table serves K2.8
        // Preview there), but the wire validator judged by the nominal K3
        // spelling, so a direct `MessageRequest` call could still ship
        // `required`/`any` to a route that cannot express it. The validator
        // now consults the same shared route predicate the engine uses.
        for model in [
            crate::config::KIMI_CODE_K3_MODEL,
            crate::config::KIMI_CODE_K3_256K_MODEL,
        ] {
            let mut request = sampling_probe_request(model);
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            request.tool_choice = Some(json!("required"));
            request.reasoning_effort = Some("off".to_string());
            let error = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                false,
            )
            .err()
            .unwrap_or_else(|| panic!("{model} must refuse the forced choice"));
            let error = error.to_string();
            assert!(error.contains("will not be weakened"), "{model}: {error}");
        }

        // Control: an OMITTED effort is not a disable — the vendor default
        // (thinking on) keeps the route on the K3 row, so `required` still
        // rides the wire verbatim. This is the boundary the refusal must not
        // over-close.
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
        request.tool_choice = Some(json!("required"));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("an omitted effort keeps the membership K3 forced-choice contract");
        assert_eq!(body.body["tool_choice"], json!("required"));
    }

    #[test]
    fn forced_choice_refuses_a_tool_dropped_by_final_wire_validation() {
        // Review 4689524191: the offered-name predicate must exclude tools
        // dropped by the FINAL wire-name filtering, not only schema drops —
        // otherwise tool_choice names a tool the request does not carry and
        // the provider rejects the whole request.
        let overlong_raw = format!("read_{}", "a".repeat(130));
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut overlong = digit_led_name_probe_tool(&overlong_raw);
        overlong.description = "overlong".to_string();
        request.tools = Some(vec![digit_led_name_probe_tool("probe"), overlong]);
        request.tool_choice = Some(json!({"type": "tool", "name": overlong_raw}));
        let error = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("forcing a final-validation-dropped tool must bail");
        assert!(
            error.to_string().contains("not offered"),
            "the bail must name the offered predicate: {error}"
        );

        // The valid sibling still forces cleanly on the same request shape.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        let mut overlong = digit_led_name_probe_tool(&overlong_raw);
        overlong.description = "overlong".to_string();
        request.tools = Some(vec![digit_led_name_probe_tool("probe"), overlong]);
        request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the surviving tool forces cleanly");
        assert_eq!(body.body["tool_choice"]["function"]["name"], json!("probe"));
    }

    #[test]
    fn relaxed_lane_admits_singleton_object_type_arrays() {
        // Review 4689524176: the registry deliberately preserves an original
        // strict:false schema, so `type: ["object"]` must prove an object
        // root in the relaxed lane instead of dropping the tool.
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut tool = digit_led_name_probe_tool("probe");
        tool.strict = Some(false);
        tool.input_schema = json!({
            "type": ["object"],
            "properties": {"path": {"type": "string", "minLength": 1}},
            "required": ["path"]
        });
        request.tools = Some(vec![tool]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("a singleton object type array proves an object root");
        let function = &body.body["tools"][0]["function"];
        assert_eq!(function["strict"], json!(false));
        assert_eq!(function["parameters"]["type"], json!(["object"]));
        assert_eq!(function["parameters"]["required"], json!(["path"]));

        // A mixed array admits non-object instances and must not prove
        // anything.
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut tool = digit_led_name_probe_tool("probe");
        tool.strict = Some(false);
        tool.input_schema = json!({
            "type": ["object", "string"],
            "properties": {"path": {"type": "string"}}
        });
        request.tools = Some(vec![tool]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("mixed arrays degrade the tool without failing the request");
        assert!(
            body.body
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .is_none_or(Vec::is_empty),
            "the mixed-type tool must be dropped: {}",
            body.body
        );
    }

    /// Round-19 review: a node that declares a `type` which cannot admit only
    /// objects must NEVER prove an object root through a `$ref` or
    /// composition sibling. Each shape below shipped on the relaxed lane
    /// before the fix (`prove_object == true`, tool not dropped).
    #[test]
    fn moonshot_object_proof_fails_closed_on_a_non_object_declared_type() {
        for (label, schema) in [
            (
                "scalar type with an object anyOf sibling",
                json!({"type": "string", "anyOf": [{"type": "object"}]}),
            ),
            (
                "scalar null type with an object anyOf sibling",
                json!({"type": "null", "anyOf": [{"type": "object"}]}),
            ),
            (
                "scalar type with an object allOf sibling",
                json!({"type": "number", "allOf": [{"type": "object"}]}),
            ),
            (
                "mixed type array with an object anyOf sibling",
                json!({"type": ["object", "string"], "anyOf": [{"type": "object"}]}),
            ),
            (
                "boolean type with an object anyOf sibling",
                json!({"type": true, "anyOf": [{"type": "object"}]}),
            ),
            (
                "scalar type beside an object $ref",
                json!({"type": "string", "$ref": "#/$defs/a", "$defs": {"a": {"type": "object"}}}),
            ),
            (
                "scalar type with an object oneOf sibling",
                json!({"type": "string", "oneOf": [{"type": "object"}]}),
            ),
            (
                "type array with no object member",
                json!({"type": ["string", "null"], "anyOf": [{"type": "object"}]}),
            ),
            (
                "numeric type value",
                json!({"type": 5, "anyOf": [{"type": "object"}]}),
            ),
        ] {
            assert!(
                !super::moonshot_parameters_prove_object(&schema),
                "{label} must not prove an object root: {schema}"
            );
        }

        // Controls: the shapes that genuinely prove an object root, and the
        // shapes that already failed closed, must be unchanged.
        for (label, schema) in [
            ("plain object root", json!({"type": "object"})),
            (
                "nullable object root",
                json!({"type": "object", "nullable": true}),
            ),
            ("singleton object type array", json!({"type": ["object"]})),
            (
                "object $ref with no sibling type",
                json!({"$ref": "#/$defs/a", "$defs": {"a": {"type": "object"}}}),
            ),
            ("object anyOf union", json!({"anyOf": [{"type": "object"}]})),
            (
                "object allOf composition",
                json!({"allOf": [{"type": "object"}]}),
            ),
        ] {
            assert!(
                super::moonshot_parameters_prove_object(&schema),
                "{label} must still prove an object root: {schema}"
            );
        }
        assert!(!super::moonshot_parameters_prove_object(
            &json!({"type": "string"})
        ));
        assert!(!super::moonshot_parameters_prove_object(&json!({})));
    }

    /// End-to-end: a relaxed tool whose root declares a non-object `type`
    /// drops per-tool with the standard omitted-tool receipt.
    #[test]
    fn moonshot_relaxed_lane_drops_a_non_object_declared_type() {
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut hostile = digit_led_name_probe_tool("hostile_type");
        hostile.strict = Some(false);
        hostile.input_schema = json!({
            "type": "string",
            "anyOf": [{"type": "object", "properties": {"path": {"type": "string"}}}]
        });
        let mut clean = digit_led_name_probe_tool("probe");
        clean.strict = Some(false);
        clean.input_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        });
        request.tools = Some(vec![hostile, clean]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("the hostile tool drops per-tool; the clean sibling survives");
        assert_eq!(
            body.omitted_tool_names,
            vec!["hostile_type".to_string()],
            "the non-object-typed relaxed tool surfaces in the drop receipt"
        );
        let tools = body.body["tools"].as_array().expect("the clean tool ships");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], json!("probe"));
    }

    /// Round-19 review: the relaxed lane had no keyword containment at all, so
    /// a server-owned schema could ship `not`, `if`/`then`/`else`,
    /// `unevaluatedProperties`, `contains`, `propertyNames`,
    /// `patternProperties`, `uniqueItems`, `multipleOf` — and any other
    /// keyword outside the supported set — verbatim to a provider that may
    /// reject the whole request.
    #[test]
    fn moonshot_relaxed_keyword_gate_drops_unsupported_keywords() {
        for (label, schema) in [
            ("not", json!({"type": "object", "not": {"type": "string"}})),
            (
                "if/then/else",
                json!({"type": "object", "if": {"type": "object"}, "then": {"type": "object"}, "else": {"type": "object"}}),
            ),
            (
                "unevaluatedProperties",
                json!({"type": "object", "unevaluatedProperties": false}),
            ),
            (
                "unevaluatedItems",
                json!({"type": "object", "unevaluatedItems": false}),
            ),
            (
                "propertyNames",
                json!({"type": "object", "propertyNames": {"type": "string"}}),
            ),
            (
                "contains",
                json!({"type": "object", "contains": {"type": "string"}}),
            ),
            (
                "patternProperties",
                json!({"type": "object", "patternProperties": {"^a": {"type": "string"}}}),
            ),
            (
                "uniqueItems",
                json!({"type": "object", "properties": {"a": {"type": "array", "uniqueItems": true}}}),
            ),
            (
                "multipleOf",
                json!({"type": "object", "properties": {"a": {"type": "number", "multipleOf": 2}}}),
            ),
            (
                "definitions",
                json!({"type": "object", "definitions": {"a": {"type": "string"}}}),
            ),
            (
                "dependencies",
                json!({"type": "object", "dependencies": {"a": ["b"]}}),
            ),
            (
                "unsupported keyword nested under a supported branch",
                json!({"type": "object", "properties": {"a": {"anyOf": [{"not": {"type": "string"}}]}}}),
            ),
            (
                // `examples` carries instance data, but the KEY itself is
                // outside the supported set, so it drops exactly like it does
                // in the strict lane — only its payload is exempt from the
                // walk, never its spelling.
                "instance-data keyword outside the supported set",
                json!({"type": "object", "examples": [{"not": 1}]}),
            ),
        ] {
            assert!(
                !super::moonshot_relaxed_schema_keywords_are_supported(&schema),
                "{label} must not reach the relaxed wire: {schema}"
            );
        }

        // The MFJS set plus the reviewed relaxed extras still pass, and the
        // walk is position-aware in both directions.
        for (label, schema) in [
            ("plain object", json!({"type": "object"})),
            (
                "reviewed relaxed extras",
                json!({
                    "type": "object",
                    "title": "T",
                    "$id": "#x",
                    "$schema": "https://example.invalid/s",
                    "$comment": "c",
                    "properties": {
                        "a": {"type": "string", "minLength": 1, "maxLength": 2, "pattern": "^a$", "format": "email"},
                        "b": {"type": "number", "minimum": 1, "maximum": 2, "exclusiveMinimum": 0, "exclusiveMaximum": 3},
                        "c": {"type": "array", "minItems": 1, "maxItems": 2, "prefixItems": [{"type": "string"}]},
                        "d": {"const": "x"}
                    },
                    "minProperties": 1,
                    "maxProperties": 4,
                    "oneOf": [{"required": ["a"]}],
                    "dependentSchemas": {"a": {"required": ["b"]}},
                    "dependentRequired": {"a": ["b"]}
                }),
            ),
            (
                "a property literally NAMED not is a name, not a keyword",
                json!({"type": "object", "properties": {"not": {"type": "string"}, "if": {"type": "string"}}}),
            ),
            (
                "instance-data payloads are not walked as schemas",
                json!({
                    "type": "object",
                    "default": {"not": 1, "if": 2},
                    "enum": [{"not": 1}],
                    "const": {"not": 1}
                }),
            ),
        ] {
            assert!(
                super::moonshot_relaxed_schema_keywords_are_supported(&schema),
                "{label} must still reach the relaxed wire: {schema}"
            );
        }
    }

    /// End-to-end: a relaxed tool carrying an unsupported keyword drops
    /// per-tool with the bounded omitted-tool receipt; the clean sibling and
    /// the reviewed relaxed extras keep shipping.
    #[test]
    fn moonshot_relaxed_lane_drops_a_tool_carrying_an_unsupported_keyword() {
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut hostile = digit_led_name_probe_tool("hostile_not");
        hostile.strict = Some(false);
        hostile.input_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "not": {"required": ["path"]}
        });
        let mut reviewed = digit_led_name_probe_tool("probe");
        reviewed.strict = Some(false);
        reviewed.input_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string", "minLength": 1}},
            "required": ["path"]
        });
        request.tools = Some(vec![hostile, reviewed]);

        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("the hostile tool drops per-tool; the reviewed sibling survives");
        assert_eq!(
            body.omitted_tool_names,
            vec!["hostile_not".to_string()],
            "the unsupported-keyword relaxed tool surfaces in the drop receipt"
        );
        let tools = body.body["tools"].as_array().expect("the clean tool ships");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], json!("probe"));
        assert_eq!(
            tools[0]["function"]["parameters"]["properties"]["path"]["minLength"],
            json!(1),
            "a reviewed relaxed keyword still ships verbatim"
        );
    }

    /// Round-19 review P2: an existing MCP tool declaring `dependentRequired`
    /// must keep reaching the Moonshot catalog on this route. The provider
    /// guide documents the conditional-requirement pair as reaching the wire,
    /// but the reviewed-keyword gate admitted only the `dependentSchemas`
    /// spelling, so a tool carrying `dependentRequired` vanished per-tool
    /// while an identically configured tool kept shipping on the base branch.
    /// Registry-shaped tool → request boundary: the constraint ships verbatim
    /// (never silently widened), and the strict kill switch keeps failing the
    /// declaration closed.
    #[test]
    fn moonshot_relaxed_lane_keeps_a_dependent_required_tool_and_its_constraint() {
        let schema = json!({
            "type": "object",
            "properties": {"mode": {"type": "string"}},
            "required": ["mode"],
            "dependentRequired": {"mode": ["confirm"]}
        });
        assert!(
            super::moonshot_relaxed_schema_keywords_are_supported(&schema),
            "the guide-documented conditional requirement stays inside the reviewed set"
        );

        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut tool = digit_led_name_probe_tool("probe");
        tool.strict = Some(false);
        tool.input_schema = schema;
        request.tools = Some(vec![tool]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("the declared tool must not vanish from this route's catalog");
        assert!(
            body.omitted_tool_names.is_empty(),
            "{:?}",
            body.omitted_tool_names
        );
        let tools = body.body["tools"].as_array().expect("the tool ships");
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0]["function"]["parameters"]["dependentRequired"],
            json!({"mode": ["confirm"]}),
            "the constraint reaches the wire verbatim instead of being dropped"
        );

        // The strict kill switch keeps the other direction: the same
        // declaration behind `moonshot_strict_tool_elimination` still fails
        // closed on the strict path, exactly as the guide describes: the
        // declaration fails `sanitize_for_kimi_parameters`, and the strict
        // path drops the tool PER-TOOL with the standard receipt instead of
        // failing the whole request.
        let body = crate::client::chat::build_chat_wire_body_with_policy(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
            true,
        )
        .expect("the strict path drops the tool instead of failing the request");
        assert_eq!(
            body.omitted_tool_names,
            ["probe"],
            "the conditional requirement fails the tool closed on the strict path: {:?}",
            body.omitted_tool_names
        );
        assert!(
            body.body.get("tools").is_none(),
            "the only tool failed closed, so the body carries no tools: {:?}",
            body.body.get("tools")
        );
    }

    // Round-10 review disposition, landed in round 13: the kill switch
    // restores per-tool strict elimination. With
    // `moonshot_strict_tool_elimination` on, an explicit `strict: false`
    // tool loses the relaxed lane — its schema runs through the strict
    // sanitizer and a schema the strict intersection cannot represent
    // drops per-tool (recorded in `omitted_tool_names` like a schema
    // drop), so the relaxed lane's whole-request-400 residual cannot fire.
    #[test]
    fn moonshot_strict_elimination_drops_relaxed_builtins_per_tool() {
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut relaxed = digit_led_name_probe_tool("relaxed_one_of");
        relaxed.strict = Some(false);
        relaxed.input_schema = json!({
            "type": "object",
            "properties": {"patch": {"type": "string"}},
            "oneOf": [{"required": ["patch"]}, {"required": ["replace"]}]
        });
        let mut clean = digit_led_name_probe_tool("probe");
        clean.input_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        });
        request.tools = Some(vec![relaxed, clean]);

        let body = crate::client::chat::build_chat_wire_body_with_policy(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
            true,
        )
        .expect(
            "the incompatible relaxed tool drops per-tool; the clean \
                 sibling survives",
        );
        assert_eq!(
            body.omitted_tool_names,
            vec!["relaxed_one_of".to_string()],
            "the eliminated relaxed tool surfaces in the drop receipt"
        );
        let tools = body.body["tools"].as_array().expect("the clean tool ships");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], json!("probe"));
        assert_ne!(
            tools[0]["function"]["strict"],
            json!(false),
            "no eliminated tool may still carry the relaxed flag on the wire"
        );
    }

    #[test]
    fn moonshot_strict_elimination_sanitizes_a_surviving_relaxed_tool() {
        // A `strict: false` tool whose schema IS MFJS-representable
        // survives elimination, but it ships the STRICT-SANITIZED schema
        // (annotations stripped), not the declared verbatim form — and it
        // keeps its own non-strict declaration on the wire.
        let mut request = sampling_probe_request(crate::config::KIMI_CODE_K3_MODEL);
        let mut relaxed = digit_led_name_probe_tool("probe");
        relaxed.strict = Some(false);
        relaxed.input_schema = json!({
            "type": "object",
            "title": "Probe",
            "properties": {"path": {"type": "string", "title": "Path"}},
            "required": ["path"]
        });
        request.tools = Some(vec![relaxed]);

        let body = crate::client::chat::build_chat_wire_body_with_policy(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
            true,
        )
        .expect("a strict-representable relaxed tool survives elimination");
        let function = &body.body["tools"][0]["function"];
        assert_eq!(
            function["strict"],
            json!(false),
            "the tool's own non-strict declaration stays on the wire"
        );
        assert!(
            function["parameters"].get("title").is_none(),
            "the schema must be the strict-sanitized form, not the declared \
             verbatim form: {}",
            function["parameters"]
        );
        assert_eq!(function["parameters"]["type"], json!("object"));
        assert_eq!(function["parameters"]["required"], json!(["path"]));
    }

    #[test]
    fn moonshot_named_choice_is_rejected_when_thinking_is_active() {
        for (base_url, model) in [
            (
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K2_7_CODE_MODEL,
            ),
            (
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K2_7_CODE_HIGHSPEED_MODEL,
            ),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_HIGHSPEED_MODEL,
            ),
            (
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K3_MODEL,
            ),
            (
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K31_PRO_MODEL,
            ),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K3_MODEL,
            ),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::KIMI_CODE_K31_PRO_MODEL,
            ),
        ] {
            let mut request = sampling_probe_request(model);
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
            let error = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                base_url,
                false,
            )
            .err()
            .expect("always-thinking models cannot express named choice");
            // Content discrimination (round-13 review): polarity alone
            // cannot tell a thinking-keyed refusal from an unrelated build
            // failure on these routes, so pin the actual diagnosis like the
            // sibling loop below does.
            let error = error.to_string();
            assert!(
                error.contains("thinking is enabled"),
                "named choice must be refused by the effective-thinking predicate, not an unrelated failure: {error}"
            );
        }

        for (base_url, model) in [
            (
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                crate::config::MOONSHOT_KIMI_K2_6_MODEL,
            ),
            (
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                crate::config::DEFAULT_KIMI_CODE_MODEL,
            ),
        ] {
            let mut request = sampling_probe_request(model);
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            // Omitted effort leaves the provider's default-on thinking in
            // control on the disableable legacy routes, so named choice is
            // unavailable there (review 4689524097).
            request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
            let error = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                base_url,
                false,
            )
            .err()
            .expect("omitted effort leaves thinking on by default; named choice is unavailable");
            assert!(error.to_string().contains("thinking is enabled"), "{error}");

            // An explicit off disables thinking on these routes, which makes
            // the named choice expressible — the opposite of the shared
            // legacy rewrite this pair must not follow.
            request.reasoning_effort = Some("off".to_string());
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                base_url,
                false,
            )
            .expect("off disables thinking on the disableable legacy routes");
            assert_eq!(body.body["thinking"]["type"], json!("disabled"));
            assert!(body.body.get("reasoning_effort").is_none());

            request.tool_choice = Some(json!("auto"));
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                base_url,
                false,
            )
            .expect("auto remains valid with disabled thinking");
            assert_eq!(body.body["thinking"]["type"], json!("disabled"));
            assert!(body.body.get("reasoning_effort").is_none());
        }
    }

    /// Once an explicit off actually disables thinking on the membership K3
    /// series, the named-choice guard must stop keying on "always-thinking"
    /// there: a named choice is expressible with thinking off and stays
    /// refused while thinking is really enabled.
    #[test]
    fn membership_k3_named_choice_follows_the_effective_thinking_state() {
        for model in [
            crate::config::KIMI_CODE_K3_MODEL,
            crate::config::KIMI_CODE_K3_256K_MODEL,
        ] {
            // Explicit off: thinking is disabled, so the named choice rides
            // the wire.
            let mut request = sampling_probe_request(model);
            request.reasoning_effort = Some("off".to_string());
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                false,
            )
            .unwrap_or_else(|error| panic!("{model} off must admit a named choice: {error}"));
            assert_eq!(
                body.body["thinking"],
                json!({ "type": "disabled" }),
                "{model}"
            );
            assert!(body.body.get("reasoning_effort").is_none(), "{model}");
            assert_eq!(
                body.body["tool_choice"]["function"]["name"],
                json!("probe"),
                "{model}"
            );

            // Thinking really enabled: the refusal stands.
            for effort in [None, Some("low".to_string()), Some("high".to_string())] {
                let mut request = sampling_probe_request(model);
                request.reasoning_effort = effort.clone();
                request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
                request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
                let error = crate::client::chat::build_chat_wire_body(
                    &request,
                    ApiProvider::Moonshot,
                    crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                    false,
                )
                .err()
                .unwrap_or_else(|| panic!("{model} {effort:?} must refuse a named choice"));
                let error = error.to_string();
                assert!(
                    error.contains("thinking is enabled"),
                    "{model} {effort:?} must be refused by the effective-thinking predicate: {error}"
                );
            }
        }

        // K3.1 membership keeps the defensive enabled/low mapping, so it
        // stays always-thinking and must keep refusing a named choice even
        // with an explicit off.
        for model in [
            crate::config::KIMI_CODE_K31_PRO_MODEL,
            crate::config::KIMI_CODE_K31_PRO_HIGHSPEED_MODEL,
        ] {
            let mut request = sampling_probe_request(model);
            request.reasoning_effort = Some("off".to_string());
            request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
            request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
            let error = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_KIMI_CODE_BASE_URL,
                false,
            )
            .err()
            .unwrap_or_else(|| {
                panic!("{model} off stays thinking-enabled; named choice is refused")
            });
            assert!(
                error.to_string().contains("thinking is enabled"),
                "{model}: {error}"
            );
        }

        // The direct-platform K3 route is unchanged: it is genuinely
        // always-thinking, so an explicit off still refuses a named choice.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K3_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
        request.tool_choice = Some(json!({"type": "tool", "name": "probe"}));
        let error = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("direct K3 remains always-thinking");
        assert!(
            error.to_string().contains("thinking is enabled"),
            "direct K3: {error}"
        );
    }

    #[test]
    fn moonshot_rejects_every_invalid_final_wire_name() {
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![
            digit_led_name_probe_tool(""),
            digit_led_name_probe_tool("-leading-hyphen"),
            digit_led_name_probe_tool(".leading-dot"),
            digit_led_name_probe_tool(&"a".repeat(129)),
            digit_led_name_probe_tool(&"a".repeat(128)),
        ]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("invalid tools degrade closed while the valid tool survives");
        let tools = body.body["tools"].as_array().expect("one valid tool");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], json!("a".repeat(128)));
        // Exact decoded receipts: a codec-affected name (`.leading-dot`
        // encoded `-leading-x00002E-dot`) must report its registry spelling,
        // not the encoding a full revert of the decode pass would leak
        // (round-16 review).
        let mut reported = body.omitted_tool_names.clone();
        reported.sort();
        assert_eq!(
            reported,
            vec![
                "".to_string(),
                "-leading-hyphen".to_string(),
                ".leading-dot".to_string(),
                "a".repeat(129),
            ],
            "every drop path reports the registry spelling"
        );
    }

    /// The response owner map must stay correct across a MIXED strict /
    /// relaxed tool set: the strict lane sanitizes schemas and the relaxed
    /// (`strict:false`) lane ships them verbatim, but both must land their
    /// DECODED wire identity on the exact registry owner — including the
    /// digit-led registry names that only reach the wire through minting.
    /// Pins `moonshot_response_tool_owners` against any refactor that
    /// computes it once and reuses it, or that changes its key domain.
    #[test]
    fn moonshot_response_owners_stay_correct_for_a_mixed_strict_relaxed_tool_set() {
        let mut strict_tool = digit_led_name_probe_tool("3d_render");
        strict_tool.strict = Some(true);
        strict_tool.input_schema = json!({
            "type": "object",
            "title": "Strict",
            "properties": {"path": {"type": "string", "title": "Path"}},
            "required": ["path"]
        });
        let mut relaxed_tool = digit_led_name_probe_tool("2d-trace");
        relaxed_tool.strict = Some(false);
        relaxed_tool.input_schema = json!({
            "type": "object",
            "title": "Relaxed",
            "properties": {"patch": {"type": "string", "title": "Patch"}},
            "required": ["patch"]
        });
        let plain_tool = digit_led_name_probe_tool("read_file");

        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![strict_tool, relaxed_tool, plain_tool]);

        let wire = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("mixed strict/relaxed wire body");

        assert!(
            wire.omitted_tool_names.is_empty(),
            "no tool may drop from a mixed lane set: {:?}",
            wire.omitted_tool_names
        );
        let tools = wire.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(tools.len(), 3, "all three lanes survive: {tools:?}");

        // The mixed lanes really did diverge, so the map below is exercised
        // across both of them rather than one lane three times.
        let strict_parameters = &tools[0]["function"]["parameters"];
        let relaxed_parameters = &tools[1]["function"]["parameters"];
        assert!(
            relaxed_parameters.get("title").is_some(),
            "the relaxed lane ships its declared schema verbatim: {relaxed_parameters}"
        );
        assert!(
            strict_parameters.get("title").is_none(),
            "the strict lane ships the sanitized schema: {strict_parameters}"
        );

        let owners = super::moonshot_response_tool_owners(&wire.body, &wire.moonshot_mint_owners)
            .expect("response owners for a mixed lane set");
        assert_eq!(
            owners.len(),
            3,
            "one entry per advertised tool, keyed by decoded wire identity: {owners:?}"
        );

        // Every advertised wire spelling resolves back to ITS OWN registry
        // owner, whichever lane produced it.
        let mut resolved: Vec<String> = tools
            .iter()
            .map(|tool| {
                let wire_name = tool["function"]["name"]
                    .as_str()
                    .expect("each tool carries a wire name");
                super::moonshot_response_tool_name(wire_name, &owners)
                    .unwrap_or_else(|error| panic!("{wire_name} must resolve: {error}"))
            })
            .collect();
        resolved.sort();
        assert_eq!(
            resolved,
            vec![
                "2d-trace".to_string(),
                "3d_render".to_string(),
                "read_file".to_string(),
            ],
            "each mixed-lane tool must resolve to its own registry owner"
        );
    }

    #[test]
    fn moonshot_responses_use_request_owners_on_both_transports() {
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d-render"),
            digit_led_name_probe_tool("foo_x00002Ebar"),
        ]);
        let wire = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("wire body");
        let owners = super::moonshot_response_tool_owners(&wire.body, &wire.moonshot_mint_owners)
            .expect("response owners");
        let payload = json!({
            "id": "chatcmpl-test",
            "model": request.model,
            "choices": [{"message": {"role": "assistant", "tool_calls": [
                {"id": "call-1", "function": {"name": "_3d--render", "arguments": "{}"}},
                {"id": "call-2", "function": {"name": "foo_x00002Ebar", "arguments": "{}"}}
            ]}, "finish_reason": "tool_calls"}]
        });
        let parsed = super::parse_chat_message_for_route_with_owners(
            &payload,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            Some(&owners),
        )
        .expect("offered response identities");
        let names: Vec<_> = parsed
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolUse { name, .. } => name.as_str(),
                _ => panic!("unexpected block"),
            })
            .collect();
        assert_eq!(names, ["3d-render", "foo_x00002Ebar"]);

        // An unoffered identity is INBOUND-resilient per tool: the block
        // survives with the RAW wire name (no decode) so dispatch yields the
        // standard unknown-tool error and the model recovers same-turn. The
        // old whole-response failure here wedged the turn one hop after the
        // replay pass-through re-sent a stale name (P1).
        let unknown = json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-x", "function": {"name": "_3d_render", "arguments": "{}"}}
            ]}}]
        });
        let parsed = super::parse_chat_message_for_route_with_owners(
            &unknown,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            Some(&owners),
        )
        .expect("an unoffered identity passes through per-tool with its raw name");
        assert!(
            matches!(&parsed.content[0], ContentBlock::ToolUse { name, .. } if name == "_3d_render"),
            "the raw unoffered name is kept verbatim: {:?}",
            parsed.content[0]
        );

        let malformed = json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-x", "function": {"name": "_3d--render-x00002E", "arguments": "{}"}}
            ]}}]
        });
        let parsed = super::parse_chat_message_for_route_with_owners(
            &malformed,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            Some(&owners),
        )
        .expect("a non-canonical codec identity also passes through per-tool");
        assert!(
            matches!(
                &parsed.content[0],
                ContentBlock::ToolUse { name, .. } if name == "_3d--render-x00002E"
            ),
            "the raw non-canonical spelling is kept verbatim: {:?}",
            parsed.content[0]
        );

        for raw in ["[]", "1", "null", "\"text\"", "{"] {
            // One malformed call no longer aborts the whole blocking
            // response: it is carried as the shared malformed-arguments
            // sentinel so the per-tool error path can surface it and the
            // model can recover (review 4689524205).
            let malformed_arguments = json!({
                "choices": [{"message": {"tool_calls": [
                    {"id": "call-x", "function": {"name": "foo_x00002Ebar", "arguments": raw}}
                ]}}]
            });
            let parsed = super::parse_chat_message_for_route_with_owners(
                &malformed_arguments,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                Some(&owners),
            )
            .expect("a malformed call is carried per-tool instead of failing the response");
            let ContentBlock::ToolUse { name, input, .. } = &parsed.content[0] else {
                panic!("expected the malformed tool call to survive: {parsed:?}");
            };
            assert_eq!(name, "foo_x00002Ebar");
            assert_eq!(
                input["raw_arguments"].as_str(),
                Some(raw),
                "non-object Moonshot arguments must carry the raw payload: {input}"
            );
        }

        // A valid sibling must survive a malformed call in the same response.
        let mixed = json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-x", "function": {"name": "foo_x00002Ebar", "arguments": "{}"}},
                {"id": "call-y", "function": {"name": "_3d--render", "arguments": "["}}
            ]}}]
        });
        let parsed = super::parse_chat_message_for_route_with_owners(
            &mixed,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            Some(&owners),
        )
        .expect("the valid sibling call must survive the malformed one");
        assert_eq!(parsed.content.len(), 2);
        assert!(
            matches!(&parsed.content[0], ContentBlock::ToolUse { input, .. } if input.is_object() && !input.get("raw_arguments").is_some()),
            "the valid call keeps its parsed object: {:?}",
            parsed.content[0]
        );
        assert!(
            matches!(&parsed.content[1], ContentBlock::ToolUse { input, .. } if input.get("raw_arguments").is_some()),
            "the malformed call carries the sentinel: {:?}",
            parsed.content[1]
        );

        let other_provider = super::parse_chat_message(&json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-x", "function": {"name": "foo", "arguments": "[]"}}
            ]}}]
        }))
        .expect("other providers keep their existing argument contract");
        assert!(matches!(
            &other_provider.content[0],
            ContentBlock::ToolUse { input, .. } if input.is_array()
        ));

        let chunk = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call-1", "function": {"name": "_3d--render", "arguments": ""}}
        ]}}]});
        let events = super::parse_sse_chunk_with_reasoning_style_and_owners(
            &chunk,
            &mut 0,
            &mut false,
            &mut false,
            &mut std::collections::HashMap::new(),
            &mut std::collections::HashMap::new(),
            &mut super::ReasoningDetailsBuffer::default(),
            false,
            &mut super::InlineReasoningTagState::default(),
            super::ReasoningStreamStyle::None,
            Some(&owners),
        );
        assert!(matches!(
            &events[0],
            crate::models::StreamEvent::ContentBlockStart {
                content_block: crate::models::ContentBlockStart::ToolUse { name, .. },
                ..
            } if name == "3d-render"
        ));
    }

    /// An unowned Moonshot RESPONSE tool name is INBOUND-resilient per tool
    /// on both transports: the block survives with the RAW wire name, the
    /// owned sibling is unaffected, and the turn reaches dispatch where the
    /// standard unknown-tool error lets the model recover same-turn. The
    /// whole-turn failure the early `?` (blocking) and the early Error event
    /// (streaming) produced used to wedge the conversation one hop after the
    /// replay pass-through re-sent a stale name.
    #[test]
    fn moonshot_response_passes_unowned_tool_names_per_tool_on_both_transports() {
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d-render"),
            digit_led_name_probe_tool("foo_x00002Ebar"),
        ]);
        let wire = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("wire body");
        let owners = super::moonshot_response_tool_owners(&wire.body, &wire.moonshot_mint_owners)
            .expect("response owners");

        // Blocking transport: one UNOFFERED name plus one valid owned sibling.
        let payload = json!({
            "id": "chatcmpl-ghost",
            "model": request.model,
            "choices": [{"message": {"role": "assistant", "tool_calls": [
                {"id": "call-ghost", "function": {"name": "ghost_tool", "arguments": "{\"path\":\"scene.glb\"}"}},
                {"id": "call-owned", "function": {"name": "_3d--render", "arguments": "{}"}}
            ]}, "finish_reason": "tool_calls"}]
        });
        let parsed = super::parse_chat_message_for_route_with_owners(
            &payload,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            Some(&owners),
        )
        .expect("an unoffered sibling must not fail the whole blocking response");
        assert_eq!(parsed.content.len(), 2, "the owned sibling must survive");
        let names: Vec<_> = parsed
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolUse { name, .. } => name.as_str(),
                _ => panic!("unexpected block"),
            })
            .collect();
        assert_eq!(
            names,
            ["ghost_tool", "3d-render"],
            "the ghost call carries the raw wire name and the sibling resolves to its owner"
        );
        assert!(
            matches!(&parsed.content[0], ContentBlock::ToolUse { input, .. }
                if input.get("path").and_then(|value| value.as_str()) == Some("scene.glb")),
            "the ghost call keeps its parsed arguments for dispatch: {:?}",
            parsed.content[0]
        );

        // Streaming transport: the same unoffered name in an SSE tool-call
        // flow (frame construction mirrors the owners test above).
        let chunk = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call-ghost", "function": {"name": "ghost_tool", "arguments": "{\"path\":\"sc"}},
            {"index": 1, "id": "call-owned", "function": {"name": "_3d--render", "arguments": ""}}
        ]}}]});
        let continuation = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "ene.glb\"}"}}
        ]}}]});
        let finish = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]});
        let mut unowned = 0usize;
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_detail_buffers = std::collections::HashMap::new();
        let mut events = Vec::new();
        for frame in [&chunk, &continuation, &finish] {
            events.extend(super::parse_sse_chunk_with_reasoning_style_owners_counted(
                frame,
                &mut content_index,
                &mut text_started,
                &mut thinking_started,
                &mut tool_indices,
                &mut reasoning_detail_buffers,
                &mut super::ReasoningDetailsBuffer::default(),
                false,
                &mut super::InlineReasoningTagState::default(),
                super::ReasoningStreamStyle::None,
                Some(&owners),
                &mut unowned,
            ));
        }
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, crate::models::StreamEvent::Error { .. })),
            "an unoffered name must not fail the stream: {events:?}"
        );
        assert_eq!(
            unowned, 1,
            "one unoffered call is counted once across the whole stream"
        );
        let starts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                crate::models::StreamEvent::ContentBlockStart {
                    index,
                    content_block,
                } => Some((
                    *index,
                    match content_block {
                        crate::models::ContentBlockStart::ToolUse { name, .. } => name.as_str(),
                        _ => panic!("unexpected start: {content_block:?}"),
                    },
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            [(0, "ghost_tool"), (1, "3d-render")],
            "the ghost block opens with the raw wire name next to its owned sibling"
        );
        // Arguments flow into the ghost block across both argument chunks.
        let ghost_arguments: String = events
            .iter()
            .filter_map(|event| match event {
                crate::models::StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: crate::models::Delta::InputJsonDelta { partial_json },
                } => Some(partial_json.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ghost_arguments, "{\"path\":\"scene.glb\"}",
            "arguments must flow into the ghost block: {events:?}"
        );
        let stops: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                crate::models::StreamEvent::ContentBlockStop { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(stops, [0, 1], "both tool blocks must close exactly once");
    }

    /// Round-10 review (thread r4728181982): a dash-carrying raw wire name
    /// that misses the owner map must not reach dispatch verbatim —
    /// `foo--bar` is a legal REGISTRY identity whose own wire spelling is
    /// `foo----bar`, so storing the raw spelling let an unowned echo
    /// exact-match a different handler. The block now carries the canonical
    /// decode (`foo-bar`); only a non-canonical spelling keeps its raw form.
    /// Base's dispatch saw exactly the decoded identity (it decoded
    /// unconditionally), so this restores base-equivalent binding while
    /// keeping the round-3 per-tool degrade.
    #[test]
    fn moonshot_owner_miss_stores_the_decoded_identity_not_the_raw_twin() {
        // Only `foo--bar` is offered this request; its registry twin
        // `foo-bar` was dropped (a schema failure or an MCP disconnect), so
        // the owners map holds the surviving identity alone.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("foo--bar")]);
        let wire = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("wire body");
        let owners = super::moonshot_response_tool_owners(&wire.body, &wire.moonshot_mint_owners)
            .expect("response owners");

        // Blocking transport: the model echoes the DROPPED twin's wire
        // spelling. The decoded identity is stored, not the raw spelling.
        let payload = json!({
            "id": "chatcmpl-twin",
            "model": request.model,
            "choices": [{"message": {"role": "assistant", "tool_calls": [
                {"id": "call-twin", "function": {"name": "foo--bar", "arguments": "{}"}},
                {"id": "call-raw", "function": {"name": "-xZZZZ-", "arguments": "{}"}}
            ]}, "finish_reason": "tool_calls"}]
        });
        let parsed = super::parse_chat_message_for_route_with_owners(
            &payload,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            Some(&owners),
        )
        .expect("an unowned echo must not fail the whole blocking response");
        let names: Vec<_> = parsed
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolUse { name, .. } => name.as_str(),
                _ => panic!("unexpected block"),
            })
            .collect();
        assert_eq!(
            names,
            ["foo-bar", "-xZZZZ-"],
            "the decodeable twin echo stores its canonical identity `foo-bar`; \
             only the non-canonical spelling keeps its raw form"
        );

        // Streaming transport: the same echo in an SSE tool-call flow.
        let chunk = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call-twin", "function": {"name": "foo--bar", "arguments": "{}"}}
        ]}}]});
        let finish = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]});
        let mut unowned = 0usize;
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_detail_buffers = std::collections::HashMap::new();
        let mut events = Vec::new();
        for frame in [&chunk, &finish] {
            events.extend(super::parse_sse_chunk_with_reasoning_style_owners_counted(
                frame,
                &mut content_index,
                &mut text_started,
                &mut thinking_started,
                &mut tool_indices,
                &mut reasoning_detail_buffers,
                &mut super::ReasoningDetailsBuffer::default(),
                false,
                &mut super::InlineReasoningTagState::default(),
                super::ReasoningStreamStyle::None,
                Some(&owners),
                &mut unowned,
            ));
        }
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, crate::models::StreamEvent::Error { .. })),
            "the unowned twin echo must not fail the stream: {events:?}"
        );
        let streamed_names: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                crate::models::StreamEvent::ContentBlockStart {
                    content_block: crate::models::ContentBlockStart::ToolUse { name, .. },
                    ..
                } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            streamed_names,
            ["foo-bar"],
            "the streaming twin stores the same canonical identity"
        );
        assert_eq!(unowned, 1, "the stream counts its one unowned call once");
    }

    /// Replayed history names that cannot satisfy the final wire contract are
    /// INBOUND-resilient per call: an over-length name passes through
    /// untouched (end-to-end through the request builder), a call missing its
    /// name is skipped, and a mixed owned/stale history is handled in one
    /// request — none of them bails the whole build the way this PR's own
    /// intermediate-round `bail!`s did (the pre-PR build never failed the
    /// history-replay pass; it re-minted digit-led names unconditionally).
    #[test]
    fn moonshot_history_passes_through_contract_violating_and_missing_names() {
        use crate::models::{ContentBlock, Message, Role};

        // End-to-end: a replayed name that decodes but exceeds the documented
        // 128-character wire contract passes through instead of failing the
        // request build (the intermediate-round bail! is gone).
        let long_name = "a".repeat(130);
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("3d_render")]);
        request.messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call-long".to_string(),
                    name: long_name.clone(),
                    input: json!({"path": "scene.glb"}),
                    caller: None,
                    thought_signature: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-long".to_string(),
                    content: "rendered".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];
        let wire = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("an over-length replayed name must not wedge the request build");
        assert_eq!(
            wire.body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!(long_name),
            "the over-length name is inert replay context and stays untouched"
        );

        // Mixed history in one request: an owned digit-led call with a live
        // mint owner is rewritten, a stale unowned digit-led call stays
        // untouched, and the build succeeds for both. (Each result follows
        // its own call — the natural turn shape; back-to-back assistant
        // batches are already rejected by the request builder's orphan
        // safety net for unrelated reasons.)
        let mut mixed = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        mixed.tools = Some(vec![digit_led_name_probe_tool("3d_render")]);
        mixed.messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call-live".to_string(),
                    name: "3d_render".to_string(),
                    input: json!({"path": "scene.glb"}),
                    caller: None,
                    thought_signature: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-live".to_string(),
                    content: "rendered".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call-stale".to_string(),
                    name: "9lives".to_string(),
                    input: json!({"path": "old.glb"}),
                    caller: None,
                    thought_signature: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-stale".to_string(),
                    content: "gone".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];
        let wire = crate::client::chat::build_chat_wire_body(
            &mixed,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("mixed owned/stale history must build");
        assert_eq!(
            wire.body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!("_3d_render"),
            "the live mint owner rewrites its digit-led history call"
        );
        assert_eq!(
            wire.body["messages"][2]["tool_calls"][0]["function"]["name"],
            json!("_9lives"),
            "the stale unowned digit-led call re-mints to the pattern-valid wire form"
        );

        // Direct-function contract for the shapes the request builder cannot
        // produce: a call missing its name is skipped, and a non-digit-led
        // name violating the wire pattern stays untouched — both counted in
        // the single bounded warn instead of failing the build.
        let mut body = json!({
            "tools": [{"type": "function", "function": {"name": "probe", "parameters": {"type": "object"}}}],
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call-a", "type": "function", "function": {"arguments": "{}"}},
                    {"id": "call-b", "type": "function", "function": {"name": "bad.name", "arguments": "{}"}},
                    {"id": "call-c", "type": "function", "function": {"name": "probe", "arguments": "{}"}}
                ]}
            ]
        });
        let mint_owners = std::collections::HashMap::new();
        super::apply_moonshot_history_tool_call_identities(&mut body, &mint_owners)
            .expect("contract-violating history names are per-tool pass-throughs");
        let calls = body["messages"][0]["tool_calls"].as_array().unwrap();
        assert_eq!(
            calls[0]["function"].get("name"),
            None,
            "the missing name stays missing (the call is skipped, not fatal)"
        );
        assert_eq!(
            calls[1]["function"]["name"],
            json!("bad.name"),
            "the pattern-violating name stays untouched"
        );
        assert_eq!(
            calls[2]["function"]["name"],
            json!("probe"),
            "a valid history name decodes and re-encodes identically"
        );

        // A digit-led history name whose MINT spelling would exceed the
        // 128-character wire contract used to bail the whole build; it now
        // passes through with its original spelling (the over-length case
        // above takes the earlier pattern gate, so this exercises the
        // final-wire gate directly).
        let digit_led_128 = format!("7{}", "b".repeat(127));
        let mut minted_body = json!({
            "tools": [],
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call-mint", "type": "function", "function": {"name": digit_led_128, "arguments": "{}"}}
                ]}
            ]
        });
        let mut mint_owners = std::collections::HashMap::new();
        mint_owners.insert(digit_led_128.clone(), format!("_{digit_led_128}"));
        super::apply_moonshot_history_tool_call_identities(&mut minted_body, &mint_owners)
            .expect("a mint that would exceed the wire contract passes through instead");
        assert_eq!(
            minted_body["messages"][0]["tool_calls"][0]["function"]["name"],
            json!(digit_led_128),
            "the unmintable history name stays untouched"
        );
    }

    /// A stale non-digit-led history name that decodes, passes the wire
    /// pattern, and re-encodes to itself used to pass through with NO
    /// accounting, unlike the missing-name, decode-failure, pattern-violation,
    /// and digit-led classes which all fed the bounded warn. It stays inert —
    /// the untouched pass-through is byte-identical — but now feeds the same
    /// one-warn-per-build counter (round-4 review P3-10).
    #[test]
    fn moonshot_stale_valid_history_name_counts_into_the_bounded_pass_through() {
        let mut body = json!({
            "tools": [{"type": "function", "function": {"name": "probe", "parameters": {"type": "object"}}}],
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call-owned", "type": "function", "function": {"name": "probe", "arguments": "{}"}},
                    {"id": "call-stale", "type": "function", "function": {"name": "old_tool", "arguments": "{}"}}
                ]}
            ]
        });
        let mint_owners = std::collections::HashMap::new();
        let passed = super::apply_moonshot_history_tool_call_identities(&mut body, &mint_owners)
            .expect("a stale valid name is inert replay context, not a build failure");
        assert_eq!(
            passed, 1,
            "exactly the stale entry counts into the single bounded warn"
        );
        let calls = body["messages"][0]["tool_calls"].as_array().unwrap();
        assert_eq!(
            calls[0]["function"]["name"],
            json!("probe"),
            "the owned history call resolves to its owner"
        );
        assert_eq!(
            calls[1]["function"]["name"],
            json!("old_tool"),
            "the stale name passes through untouched (its re-encoding is byte-identical)"
        );
    }

    /// Two tools whose DECODED identities collide used to ship together and
    /// make `moonshot_response_tool_owners` bail the WHOLE request. The
    /// builder now degrades per tool: the LATER duplicate is dropped through
    /// the same `omitted_tool_names` machinery as the schema and collision
    /// drops, the first survivor keeps the wire, and owner resolution stays
    /// unambiguous (round-4 review P2-5).
    #[test]
    fn moonshot_duplicate_decoded_identities_degrade_per_tool() {
        // Two same-named digit-led entries mint to ONE wire spelling.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            digit_led_name_probe_tool("3d_render"),
        ]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("a decoded-identity collision must degrade per tool, not sink the request");
        let tools = body.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(
            tools.len(),
            1,
            "the later duplicate must be dropped: {tools:?}"
        );
        assert_eq!(
            tools[0]["function"]["name"],
            json!("_3d_render"),
            "the first survivor keeps the minted wire spelling"
        );
        assert_eq!(
            body.omitted_tool_names,
            vec!["3d_render".to_string()],
            "the dropped duplicate is reported under its registry spelling"
        );

        // Forcing the survivor's identity still ships: the dedupe drop
        // reports on the receipt without revoking the identity the first
        // survivor owns.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![
            digit_led_name_probe_tool("3d_render"),
            digit_led_name_probe_tool("3d_render"),
        ]);
        request.tool_choice = Some(json!({"type": "tool", "name": "3d_render"}));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("forcing the surviving identity ships");
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("_3d_render")
        );

        // Two same-named non-digit-led entries collide trivially and keep
        // the identity live for the forced-choice check.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![
            digit_led_name_probe_tool("shared_tool"),
            digit_led_name_probe_tool("shared_tool"),
        ]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("same-named entries degrade per tool");
        let tools = body.body["tools"].as_array().expect("tools on the wire");
        assert_eq!(tools.len(), 1, "only the first entry ships: {tools:?}");
        assert_eq!(
            body.omitted_tool_names,
            vec!["shared_tool".to_string()],
            "the second entry is reported like any other drop"
        );
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![
            digit_led_name_probe_tool("shared_tool"),
            digit_led_name_probe_tool("shared_tool"),
        ]);
        request.tool_choice = Some(json!({"type": "tool", "name": "shared_tool"}));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the first survivor keeps the shared identity live for forced choice");
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("shared_tool")
        );
    }

    /// Forced named choice must compare the RAW registry spelling the caller
    /// speaks, not the encoded wire spelling. A `type:"tool"` choice was
    /// already encoded by the mapper, but an OpenAI-shaped `type:"function"`
    /// choice passes through verbatim in its RAW spelling and used to bail
    /// the whole request even though the hyphenated tool was on the wire
    /// (round-4 review P2-6); a genuinely absent name must still refuse the
    /// whole request, and a schema-dropped hyphenated tool is not offered.
    #[test]
    fn moonshot_forced_named_choice_compares_canonical_registry_spellings() {
        // (a) type:"tool" forced choice on a hyphenated tool ships with the
        // encoded tool_choice spelling the tools array carries.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool("get-latest")]);
        request.tool_choice = Some(json!({"type": "tool", "name": "get-latest"}));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("forcing an offered hyphenated tool must ship");
        assert_eq!(
            body.body["tools"][0]["function"]["name"],
            json!("get--latest")
        );
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("get--latest")
        );

        // (b) OpenAI-shaped type:"function" choice arrives in its RAW
        // registry spelling and still ships, now canonicalized onto the wire.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool("get-latest")]);
        request.tool_choice = Some(json!({
            "type": "function",
            "function": {"name": "get-latest"}
        }));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the raw forced spelling must compare like-for-like (round-4 P2-6)");
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("get--latest"),
            "the raw forced name is rewritten to the wire spelling"
        );

        // (c) A forced name that is genuinely absent still rejects the whole
        // request.
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool("get-latest")]);
        request.tool_choice = Some(json!({"type": "tool", "name": "ghost_tool"}));
        let error = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("a genuinely absent forced name must refuse");
        assert!(error.to_string().contains("not offered"), "{error}");

        // (d) A schema-dropped hyphenated tool is absent from the offered
        // set: the request without forcing builds per-tool, and forcing the
        // dropped name refuses instead of emitting a tool_choice the
        // provider would reject wholesale.
        let mut dropped = digit_led_name_probe_tool("get-latest");
        dropped.input_schema = json!({
            "anyOf": [
                {"type": "object", "properties": {"value": {"type": "string"}}},
                {"type": "string"}
            ]
        });
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![dropped, digit_led_name_probe_tool("probe")]);
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the schema drop stays per-tool");
        assert_eq!(
            body.omitted_tool_names,
            vec!["get-latest".to_string()],
            "the schema drop report carries the registry spelling like every \
             other drop path (round-16 review: the encoded wire spelling was \
             the round-4 decision until the drop paths were harmonized)"
        );
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![{
            let mut dropped = digit_led_name_probe_tool("get-latest");
            dropped.input_schema = json!({
                "anyOf": [
                    {"type": "object", "properties": {"value": {"type": "string"}}},
                    {"type": "string"}
                ]
            });
            dropped
        }]);
        request.tool_choice = Some(json!({"type": "tool", "name": "get-latest"}));
        let error = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .err()
        .expect("forcing a schema-dropped tool must refuse");
        assert!(error.to_string().contains("not offered"), "{error}");

        // (e) A dropped sibling whose REGISTRY spelling canonically decodes
        // to a LIVE tool's name must not shrink the offered set. The drop
        // reports are already registry spellings (rounds 15-16); re-decoding
        // `get--latest` here erased the live `get-latest` from the offered
        // set, and a legitimate forced choice of the live tool then bailed
        // the whole request (round-17 review).
        let mut dropped_twin = digit_led_name_probe_tool("get--latest");
        dropped_twin.input_schema = json!({
            "anyOf": [
                {"type": "object", "properties": {"value": {"type": "string"}}},
                {"type": "string"}
            ]
        });
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.reasoning_effort = Some("off".to_string());
        request.tools = Some(vec![digit_led_name_probe_tool("get-latest"), dropped_twin]);
        request.tool_choice = Some(json!({"type": "tool", "name": "get-latest"}));
        let body = crate::client::chat::build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the dropped twin must not erase the live tool from the offered set");
        assert_eq!(
            body.omitted_tool_names,
            vec!["get--latest".to_string()],
            "the twin's drop report carries its own registry spelling"
        );
        assert_eq!(
            body.body["tools"][0]["function"]["name"],
            json!("get--latest"),
            "the live tool ships"
        );
        assert_eq!(
            body.body["tool_choice"]["function"]["name"],
            json!("get--latest"),
            "the forced choice of the live tool ships with the wire spelling"
        );
    }

    /// The forced-choice refusal must enumerate every per-tool drop path —
    /// schema sanitization, unnamed entries, wire-name pattern and mint
    /// collisions, duplicate decoded identities, plus the forced spelling
    /// itself failing canonical decode — instead of naming two of them, and
    /// must carry the same bounded omitted receipt the projection warn uses
    /// (round-5 review C1-F1).
    #[test]
    fn moonshot_forced_choice_refusal_enumerates_drop_causes_and_the_omitted_receipt() {
        let build_error = |tool_choice: serde_json::Value, tools: Vec<crate::models::Tool>| {
            let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
            // An explicit off keeps the named choice away from the
            // thinking-mode refusal so the request reaches the offered-tool
            // predicate this test pins (mirrors the neighboring test).
            request.reasoning_effort = Some("off".to_string());
            request.tools = Some(tools);
            request.tool_choice = Some(tool_choice);
            crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                crate::config::DEFAULT_MOONSHOT_BASE_URL,
                false,
            )
            .err()
            .expect("forcing an unoffered tool must refuse")
            .to_string()
        };
        let mut dropped = digit_led_name_probe_tool("schema_dropped");
        dropped.input_schema = json!({
            "anyOf": [
                {"type": "object", "properties": {"value": {"type": "string"}}},
                {"type": "string"}
            ]
        });
        let error = build_error(
            json!({"type": "tool", "name": "schema_dropped"}),
            vec![dropped, digit_led_name_probe_tool("probe")],
        );
        assert!(error.contains("not offered"), "{error}");
        assert!(error.contains("schema-incompatible"), "{error}");
        assert!(error.contains("unnamed"), "{error}");
        assert!(error.contains("wire-name-pattern-violating"), "{error}");
        assert!(error.contains("mint-colliding"), "{error}");
        assert!(error.contains("duplicate decoded identity"), "{error}");
        assert!(error.contains("fails canonical decode"), "{error}");
        assert!(
            error.contains("tools omitted from this request: schema_dropped"),
            "the refusal carries the bounded omitted receipt: {error}"
        );
        // A forced name that was never in the catalog refuses with the same
        // cause enumeration and an explicit empty receipt instead of
        // implying an unnamed drop.
        let error = build_error(
            json!({"type": "tool", "name": "never_offered"}),
            vec![digit_led_name_probe_tool("probe")],
        );
        assert!(error.contains("not offered"), "{error}");
        assert!(
            error.contains("no catalog tools were dropped from this request"),
            "{error}"
        );
    }

    /// A blocked Moonshot cache hit returns before the parse that counts
    /// unowned response tools, so a replayed response carrying raw unowned
    /// names used to lose the bounded diagnostic entirely. The hit path now
    /// counts the cached blocks against the same owner map with the same
    /// semantics (round-4 review P3) — without changing the cache entry
    /// type.
    #[test]
    fn moonshot_cached_response_unowned_tool_count_matches_the_parse_path() {
        let owners = std::collections::HashMap::from([("probe".to_string(), "probe".to_string())]);
        let response_with = |names: &[&str]| crate::models::MessageResponse {
            malformed_tool_arguments: None,
            id: "chatcmpl-cache".to_string(),
            r#type: "message".to_string(),
            role: "assistant".to_string(),
            content: names
                .iter()
                .map(|name| crate::models::ContentBlock::ToolUse {
                    id: format!("call-{name}"),
                    name: (*name).to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                })
                .collect(),
            model: "probe".to_string(),
            stop_reason: Some("tool_calls".to_string()),
            stop_sequence: None,
            container: None,
            usage: crate::models::Usage::default(),
        };
        assert_eq!(
            super::moonshot_cached_response_unowned_tool_count(
                &response_with(&["ghost_tool", "probe"]),
                &owners
            ),
            1,
            "one unowned raw-name block is counted once, next to its owned sibling"
        );
        assert_eq!(
            super::moonshot_cached_response_unowned_tool_count(&response_with(&["probe"]), &owners),
            0,
            "owned blocks are never counted"
        );
        // A minted digit-led tool's cache-hit blocks store the REGISTRY
        // spelling the fresh parse resolved into (the owner map's value).
        // Re-running the wire-pattern check on that post-resolution name
        // misread it as a pattern violation and warned on every replay of an
        // owned call; the identity comparison keeps it owned (round-5 review
        // C2-F1).
        let minted_owners =
            std::collections::HashMap::from([("_3d_render".to_string(), "3d_render".to_string())]);
        assert_eq!(
            super::moonshot_cached_response_unowned_tool_count(
                &response_with(&["3d_render"]),
                &minted_owners
            ),
            0,
            "a minted tool's stored registry spelling stays owned on replay"
        );
        assert_eq!(
            super::moonshot_cached_response_unowned_tool_count(
                &response_with(&["3d_render", "ghost_tool"]),
                &minted_owners
            ),
            1,
            "a genuinely unowned name still counts exactly once next to an owned minted sibling"
        );
    }

    /// End-to-end: a seeded cache entry answers the blocking request without
    /// transport, and the hit path counts its unowned blocks with the same
    /// owner map the fresh parse would have used.
    #[tokio::test]
    async fn moonshot_cache_hit_replays_and_counts_unowned_tools() {
        let client = crate::client::DeepSeekClient::new(&crate::config::Config {
            provider: Some("moonshot".into()),
            providers: Some(crate::config::ProvidersConfig {
                moonshot: crate::config::ProviderConfig {
                    api_key: Some("cache-hit-unowned-fixture-key".to_string()),
                    base_url: Some(crate::config::DEFAULT_MOONSHOT_BASE_URL.to_string()),
                    model: Some(crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string()),
                    ..crate::config::ProviderConfig::default()
                },
                ..crate::config::ProvidersConfig::default()
            }),
            ..Default::default()
        })
        .expect("fixture client");
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("probe")]);
        let prepared = client
            .prepare_outbound_request(request, false)
            .expect("fixture prepared request");
        let owners =
            super::moonshot_response_tool_owners(&prepared.body, &prepared.moonshot_mint_owners)
                .expect("fixture owners");
        let wire_body = serde_json::to_vec(&prepared.body).expect("serialize fixture wire body");
        let key = crate::llm_response_cache::ResponseCache::make_key(
            client.api_provider.as_str(),
            &client.base_url,
            client.path_suffix.as_deref(),
            &client.api_key,
            &wire_body,
        );
        let cached = crate::models::MessageResponse {
            malformed_tool_arguments: None,
            id: "chatcmpl-cache-hit".to_string(),
            r#type: "message".to_string(),
            role: "assistant".to_string(),
            content: vec![
                crate::models::ContentBlock::ToolUse {
                    id: "call-ghost".to_string(),
                    name: "ghost_tool".to_string(),
                    input: json!({"path": "scene.glb"}),
                    caller: None,
                    thought_signature: None,
                },
                crate::models::ContentBlock::Text {
                    text: "done".to_string(),
                    cache_control: None,
                },
            ],
            model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
            stop_reason: Some("tool_calls".to_string()),
            stop_sequence: None,
            container: None,
            usage: crate::models::Usage::default(),
        };
        crate::llm_response_cache::response_cache().put(key, cached);
        let replayed = client
            .create_message_chat(&prepared, true)
            .await
            .expect("the seeded cache entry must answer without transport");
        assert_eq!(
            super::moonshot_cached_response_unowned_tool_count(&replayed, &owners),
            1,
            "the replayed response carries one unowned raw-name block, so the hit path emits the bounded warn"
        );
        assert!(
            replayed.content.iter().any(|block| matches!(
                block,
                crate::models::ContentBlock::ToolUse { name, .. } if name == "ghost_tool"
            )),
            "the cache hit replays the stored blocks verbatim: {:?}",
            replayed.content
        );
    }

    /// End-to-end: a cache hit for a request that minted a digit-led tool
    /// keeps the owned call's stored REGISTRY spelling (`3d_render` — the
    /// fresh parse's Ok replacement value) owned, so the replay emits no
    /// unowned-tools warn, while a genuinely unowned sibling name still
    /// counts exactly once. Re-running the wire-pattern check on the stored
    /// name used to misread every owned minted replay as unknown-tool
    /// (round-5 review C2-F1).
    #[tokio::test]
    async fn moonshot_cache_hit_keeps_minted_tool_calls_owned() {
        let client = crate::client::DeepSeekClient::new(&crate::config::Config {
            provider: Some("moonshot".into()),
            providers: Some(crate::config::ProvidersConfig {
                moonshot: crate::config::ProviderConfig {
                    api_key: Some("cache-hit-minted-fixture-key".to_string()),
                    base_url: Some(crate::config::DEFAULT_MOONSHOT_BASE_URL.to_string()),
                    model: Some(crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string()),
                    ..crate::config::ProviderConfig::default()
                },
                ..crate::config::ProvidersConfig::default()
            }),
            ..Default::default()
        })
        .expect("fixture client");
        let mut request = sampling_probe_request(crate::config::MOONSHOT_KIMI_K2_6_MODEL);
        request.tools = Some(vec![digit_led_name_probe_tool("3d_render")]);
        let prepared = client
            .prepare_outbound_request(request, false)
            .expect("fixture prepared request");
        assert_eq!(
            prepared.body["tools"][0]["function"]["name"],
            json!("_3d_render"),
            "the fixture wire carries the minted spelling"
        );
        let owners =
            super::moonshot_response_tool_owners(&prepared.body, &prepared.moonshot_mint_owners)
                .expect("fixture owners");
        assert_eq!(
            owners.get("_3d_render").map(String::as_str),
            Some("3d_render"),
            "the owner map is keyed by the decoded minted wire spelling and valued by the registry owner"
        );
        let wire_body = serde_json::to_vec(&prepared.body).expect("serialize fixture wire body");
        let key = crate::llm_response_cache::ResponseCache::make_key(
            client.api_provider.as_str(),
            &client.base_url,
            client.path_suffix.as_deref(),
            &client.api_key,
            &wire_body,
        );
        // The seeded entry mirrors a fresh parse's storage: the owned call's
        // name was replaced with the registry owner, the unowned call kept
        // its raw wire spelling.
        let cached = crate::models::MessageResponse {
            malformed_tool_arguments: None,
            id: "chatcmpl-cache-minted".to_string(),
            r#type: "message".to_string(),
            role: "assistant".to_string(),
            content: vec![
                crate::models::ContentBlock::ToolUse {
                    id: "call-minted".to_string(),
                    name: "3d_render".to_string(),
                    input: json!({"path": "scene.glb"}),
                    caller: None,
                    thought_signature: None,
                },
                crate::models::ContentBlock::ToolUse {
                    id: "call-ghost".to_string(),
                    name: "ghost_tool".to_string(),
                    input: json!({}),
                    caller: None,
                    thought_signature: None,
                },
            ],
            model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
            stop_reason: Some("tool_calls".to_string()),
            stop_sequence: None,
            container: None,
            usage: crate::models::Usage::default(),
        };
        crate::llm_response_cache::response_cache().put(key, cached);
        let replayed = client
            .create_message_chat(&prepared, true)
            .await
            .expect("the seeded cache entry must answer without transport");
        assert_eq!(
            super::moonshot_cached_response_unowned_tool_count(&replayed, &owners),
            1,
            "only the genuinely unowned name counts, so the minted sibling emits no warn"
        );
        assert!(
            replayed.content.iter().any(|block| matches!(
                block,
                crate::models::ContentBlock::ToolUse { name, .. } if name == "3d_render"
            )),
            "the owned minted call replays verbatim: {:?}",
            replayed.content
        );
    }

    #[test]
    fn overseas_kimi_ai_endpoint_keeps_the_document_parameter_whitelist() {
        // Widening the sampling strip to the overseas host must NOT widen the
        // tool-schema contract: both Kimi Code hosts serve the same MFJS
        // specification, so a keyword the specification does not list
        // (`pattern`) degrades the tool on both, while the sampling strip
        // (document-backed: "omit them from requests") covers both hosts.
        let patterned_tool = crate::models::Tool {
            tool_type: None,
            name: "patterned".to_string(),
            description: "Find a label.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "label": {"type": "string", "pattern": "^[a-z]+$"}
                },
                "required": ["label"]
            }),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };
        let mut request = sampling_probe_request("k3.1-pro");
        request.tools = Some(vec![patterned_tool]);

        for base_url in [
            "https://api.kimi.ai/coding/v1",
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
        ] {
            let body = crate::client::chat::build_chat_wire_body(
                &request,
                ApiProvider::Moonshot,
                base_url,
                false,
            )
            .expect("Kimi Code wire body");
            assert_eq!(
                body.omitted_tool_names,
                vec!["patterned".to_string()],
                "the document-absent keyword drops the tool on {base_url}"
            );
            assert!(
                body.body.get("tools").is_none(),
                "the dropped tool must not ship on {base_url}: {}",
                body.body
            );
            // The sampling strip covers the route regardless.
            assert!(
                body.body.get("temperature").is_none() && body.body.get("top_p").is_none(),
                "fixed sampling must still strip on {base_url}: {}",
                body.body
            );
        }
    }

    /// Bounds are validation constraints, not annotations. Strict mode must
    /// drop the tool instead of deleting the bounds and widening its contract.
    #[test]
    fn bounds_drop_the_strict_tool_instead_of_being_silently_widened() {
        let schema = serde_json::json!({
            "title": "Annotated tool",
            "type": "object",
            "properties": {
                "label": {"type": "string", "title": "Label", "minLength": 1, "maxLength": 40},
                "price": {"type": "number", "minimum": 0, "maximum": 100}
            },
            "required": ["label"]
        });
        let request = single_tool_request("annotated_tool", schema);

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("Kimi Code wire body");

        assert_eq!(body.omitted_tool_names, ["annotated_tool"]);
        assert!(body.body.get("tools").is_none());
    }
}

#[cfg(test)]
mod image_block_wire_tests {
    //! The OpenAI-compatible projection of [`ContentBlock::ImageUrl`].
    //!
    //! Chat Completions is the wire format behind the large majority of
    //! CodeWhale's provider routes, so a regression here is a regression for
    //! most of them at once. The shape is fixed by OpenAI's spec: a `user`
    //! message whose `content` is an array of parts, with the image as
    //! `{"type":"image_url","image_url":{"url":…}}`.
    use super::{ApiProvider, build_chat_messages, build_chat_wire_body};
    use crate::models::Role;
    use crate::models::{ContentBlock, ImageUrlContent, Message, MessageRequest, Tool};
    use serde_json::json;

    const DATA_URL: &str = "data:image/png;base64,QUJD";

    /// Invariant: no `role="user"` message directly follows a `role="tool"`
    /// message, with tool-call/result IDs still paired.
    ///
    /// Not covered here, and not claimed: compaction retains older user turns
    /// verbatim, so a pass that retains two of them still emits adjacent user
    /// messages, and any template that demands full alternation would reject
    /// that shape. See the PR body's residual notes.
    #[test]
    fn forkguard_compaction_tool_round_has_valid_chat_wire_roles() {
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Analyze the data"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"ready"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_2","name":"read","input":{"path":"b.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_2","content":"done"}]}
        ])).unwrap();
        messages.push(crate::compaction::compaction_checkpoint_message(
            &crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
            ),
        ));
        crate::runtime_handoff::replace_agent_topology_checkpoint(&mut messages, &[]);
        let stored = messages.clone();
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert_eq!(
            messages, stored,
            "wire normalization must not alter saved history"
        );
        let roles: Vec<&str> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant", "tool"]);
        let prompt = wire[0]["content"].as_str().unwrap();
        assert!(prompt.contains("Compacted summary"));
        assert!(prompt.contains("Analyze the data"));
        assert!(prompt.contains("codewhale.agent_topology.v1"));
        assert_eq!(wire[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(wire[2]["tool_call_id"], "call_1");
        assert_eq!(wire[3]["tool_calls"][0]["id"], "call_2");
        assert_eq!(wire[4]["tool_call_id"], "call_2");

        messages.push(
            serde_json::from_value(serde_json::json!({
                "role":"assistant","content":[{"type":"text","text":"Analysis complete"}]
            }))
            .unwrap(),
        );
        messages.push(
            serde_json::from_value(serde_json::json!({
                "role":"user","content":[{"type":"text","text":"What happened next?"}]
            }))
            .unwrap(),
        );
        let later_wire = build_chat_messages(None, &messages, "gpt-4o");
        let later_roles: Vec<&str> = later_wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            later_roles,
            [
                "user",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant",
                "user"
            ]
        );
        assert!(
            later_wire[0]["content"]
                .as_str()
                .unwrap()
                .contains("Compacted summary")
        );
        assert_eq!(later_wire[6]["content"], "What happened next?");

        let restored = crate::compaction::restore_compaction_checkpoint(
            crate::runtime_handoff::project_messages_for_restore(&messages),
            Some(&crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
            )),
        );
        let restored_wire = build_chat_messages(None, &restored, "gpt-4o");
        let restored_roles: Vec<&str> = restored_wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(restored_roles, later_roles);
        assert!(
            restored_wire[0]["content"]
                .as_str()
                .unwrap()
                .contains("Compacted summary")
        );
        assert!(
            restored_wire[0]["content"]
                .as_str()
                .unwrap()
                .contains("restored Agent topology checkpoint")
        );
        assert_eq!(restored_wire[6]["content"], "What happened next?");
    }

    #[test]
    fn forkguard_restored_pre_fix_session_has_valid_chat_wire_roles() {
        // Sessions saved before the placement fix append the topology sidecar
        // to the end of the replacement history, so restore sees it after the
        // summary (either order both releases produced). Request-time
        // rewriting moves only the summary, so without an in-place repair the
        // first request after restore is `tool → user` again — the exact 400
        // this pipeline exists to fix.
        let checkpoint = crate::models::SystemPrompt::Text(
            crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
        );
        for topology_after_summary in [false, true] {
            let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
                {"role":"user","content":[{"type":"text","text":"Analyze the data"}]},
                {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"ready"}]}
            ]))
            .unwrap();
            let topology = persisted_topology_message();
            let summary = Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: crate::compaction::build_compaction_summary_block_text(
                        "Compacted summary",
                        "",
                    ),
                    cache_control: None,
                }],
            };
            if topology_after_summary {
                messages.push(summary);
                messages.push(topology);
            } else {
                messages.push(topology);
                messages.push(summary);
            }

            let restored = crate::compaction::restore_compaction_checkpoint(
                crate::runtime_handoff::project_messages_for_restore(&messages),
                Some(&checkpoint),
            );
            let wire = build_chat_messages(None, &restored, "gpt-4o");
            let roles: Vec<&str> = wire
                .iter()
                .map(|message| message["role"].as_str().unwrap())
                .collect();
            assert_eq!(
                roles,
                ["user", "assistant", "tool"],
                "topology_after_summary={topology_after_summary}: {restored:?}"
            );
            let prompt = wire[0]["content"].as_str().unwrap();
            assert!(prompt.contains("Compacted summary"));
            assert!(prompt.contains("Analyze the data"));
            assert!(prompt.contains("restored Agent topology checkpoint"));
            assert_eq!(wire[1]["tool_calls"][0]["id"], "call_1");
            assert_eq!(wire[2]["tool_call_id"], "call_1");
        }
    }

    #[test]
    fn restored_completion_does_not_join_an_ordinary_user_turn() {
        let prompt: Message = serde_json::from_value(serde_json::json!({
            "role":"user","content":[{"type":"text","text":"Continue the task"}]
        }))
        .unwrap();
        let completion = crate::runtime_handoff::subagent_completion_runtime_message(
            "unavailable historical completion",
        );
        let restored = crate::runtime_handoff::project_messages_for_restore(&[prompt, completion]);
        assert!(
            crate::runtime_handoff::restored_subagent_checkpoint_display(&restored[1]).is_some()
        );
        assert!(!crate::runtime_handoff::is_restored_agent_topology_checkpoint(&restored[1]));

        let wire = build_chat_messages(None, &restored, "gpt-4o");
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["content"], "Continue the task");
        assert_eq!(wire[1]["role"], "user");
        assert!(
            wire[1]["content"]
                .as_str()
                .unwrap()
                .contains("restored sub-agent checkpoint")
        );
    }

    #[test]
    fn compaction_marker_quoted_by_user_keeps_wire_order() {
        let messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"First question"}]},
            {"role":"assistant","content":[{"type":"text","text":"First answer"}]},
            {"role":"user","content":[{"type":"text","text":"Please explain the phrase: Another language model started to solve this problem"}]},
            {"role":"assistant","content":[{"type":"text","text":"It introduces a summary."}]},
            {"role":"user","content":[{"type":"text","text":"Follow-up question"}]}
        ])).unwrap();
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<&str> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
        assert_eq!(wire[0]["content"], "First question");
        assert_eq!(
            wire[2]["content"],
            "Please explain the phrase: Another language model started to solve this problem"
        );
        assert_eq!(wire[4]["content"], "Follow-up question");
    }

    #[test]
    fn exact_summary_header_pasted_by_user_keeps_wire_order() {
        let pasted = crate::compaction::build_compaction_summary_block_text(
            "Please explain this old summary",
            "",
        );
        let messages = vec![
            Message {
                role: crate::models::Role::User,
                content: vec![crate::models::ContentBlock::Text {
                    text: "Earlier question".into(),
                    cache_control: None,
                }],
            },
            Message {
                role: crate::models::Role::Assistant,
                content: vec![crate::models::ContentBlock::Text {
                    text: "Earlier answer".into(),
                    cache_control: None,
                }],
            },
            Message {
                role: crate::models::Role::User,
                content: vec![crate::models::ContentBlock::Text {
                    text: pasted.clone(),
                    cache_control: None,
                }],
            },
        ];
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["content"], "Earlier question");
        assert_eq!(wire[1]["role"], "assistant");
        assert_eq!(wire[2]["content"], pasted);
    }

    #[test]
    fn forkguard_full_summary_header_pasted_after_tool_result_is_not_relocated() {
        let pasted =
            crate::compaction::build_compaction_summary_block_text("Please analyze this text", "");
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Run the tool"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
        ]))
        .unwrap();
        messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: pasted.clone(),
                cache_control: None,
            }],
        });
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "user"]);
        assert_eq!(wire[0]["content"], "Run the tool");
        assert_eq!(wire[3]["content"], pasted);
        assert_eq!(wire[2]["tool_call_id"], "call_1");
    }

    #[test]
    fn forkguard_restored_summary_pasted_after_tool_result_survives_restore() {
        // Restore-path twin of
        // `forkguard_full_summary_header_pasted_after_tool_result_is_not_relocated`:
        // with a real provenance carrier earlier in the history, a later user
        // turn that pastes the whole summary header must survive restore
        // verbatim, and the authoritative checkpoint must land at the real
        // carrier's index — not at the pasted turn's.
        let pasted =
            crate::compaction::build_compaction_summary_block_text("Please analyze this text", "");
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Run the tool"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
        ]))
        .unwrap();
        messages.push(crate::compaction::compaction_checkpoint_message(
            &crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
            ),
        ));
        messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: pasted.clone(),
                cache_control: None,
            }],
        });
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let wire_before: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();

        let projected = crate::runtime_handoff::project_messages_for_restore(&messages);
        let carrier_index = projected
            .iter()
            .position(crate::compaction::is_generated_compaction_checkpoint)
            .expect("projected history keeps the provenance-stamped carrier");
        let restored = crate::compaction::restore_compaction_checkpoint(
            projected,
            Some(&crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
            )),
        );

        assert_eq!(
            restored.len(),
            messages.len(),
            "restore must not drop the pasted turn: {restored:?}"
        );
        assert!(
            restored.iter().any(|message| {
                matches!(
                    message.content.as_slice(),
                    [ContentBlock::Text {
                        text,
                        cache_control: None,
                    }] if text == &pasted
                )
            }),
            "the pasted full summary must survive restore verbatim: {restored:?}"
        );
        let checkpoints: Vec<usize> = restored
            .iter()
            .enumerate()
            .filter(|(_, message)| crate::compaction::is_generated_compaction_checkpoint(message))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            checkpoints,
            vec![carrier_index],
            "exactly one provenance-stamped checkpoint remains, at the real carrier's index: \
             {restored:?}"
        );

        let restored_wire = build_chat_messages(None, &restored, "gpt-4o");
        let roles_after: Vec<_> = restored_wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles_after, wire_before, "wire roles are unchanged");
        assert_eq!(
            restored_wire.last().unwrap()["content"].as_str().unwrap(),
            pasted,
            "the pasted turn keeps its content on the wire"
        );
    }

    #[test]
    fn forkguard_restored_summary_pasted_before_the_carrier_does_not_steal_the_anchor() {
        // Mirror order of
        // `forkguard_restored_summary_pasted_after_tool_result_survives_restore`:
        // the pasted full summary precedes the real provenance carrier — the
        // order in which the pre-fix loose anchor landed on the pasted turn's
        // index. Restore must anchor at the real carrier's index, replace the
        // carrier with the authoritative summary there, and keep the pasted
        // turn verbatim. The carrier and the checkpoint argument carry
        // different summary texts so the assertions cannot pass by leaving
        // the original carrier untouched.
        let pasted =
            crate::compaction::build_compaction_summary_block_text("Please analyze this text", "");
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Run the tool"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
        ]))
        .unwrap();
        messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: pasted.clone(),
                cache_control: None,
            }],
        });
        messages.push(crate::compaction::compaction_checkpoint_message(
            &crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
            ),
        ));
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let wire_before: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();

        let projected = crate::runtime_handoff::project_messages_for_restore(&messages);
        let carrier_index = projected
            .iter()
            .position(crate::compaction::is_generated_compaction_checkpoint)
            .expect("projected history keeps the provenance-stamped carrier");
        let authoritative = crate::models::SystemPrompt::Text(
            crate::compaction::build_compaction_summary_block_text("Authoritative summary", ""),
        );
        let restored =
            crate::compaction::restore_compaction_checkpoint(projected, Some(&authoritative));

        assert_eq!(
            restored.len(),
            messages.len(),
            "restore must not drop the pasted turn: {restored:?}"
        );
        assert!(
            restored.iter().any(|message| {
                matches!(
                    message.content.as_slice(),
                    [ContentBlock::Text {
                        text,
                        cache_control: None,
                    }] if text == &pasted
                )
            }),
            "the pasted full summary must survive restore verbatim: {restored:?}"
        );
        let checkpoints: Vec<usize> = restored
            .iter()
            .enumerate()
            .filter(|(_, message)| crate::compaction::is_generated_compaction_checkpoint(message))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            checkpoints,
            vec![carrier_index],
            "exactly one provenance-stamped checkpoint remains, at the real carrier's index: \
             {restored:?}"
        );
        assert!(
            matches!(
                restored[carrier_index].content.as_slice(),
                [ContentBlock::Text { text, .. }, _] if text.contains("Authoritative summary")
            ),
            "the authoritative summary replaces the carrier at its index: {restored:?}"
        );

        let restored_wire = build_chat_messages(None, &restored, "gpt-4o");
        let roles_after: Vec<_> = restored_wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles_after, wire_before, "wire roles are unchanged");
    }

    #[test]
    fn prune_only_topology_merges_with_its_prompt_on_wire() {
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Run the suite"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
        ])).unwrap();
        crate::runtime_handoff::replace_agent_topology_checkpoint(&mut messages, &[]);
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool"]);
        assert!(
            wire[0]["content"]
                .as_str()
                .unwrap()
                .contains("Run the suite")
        );
        assert!(
            wire[0]["content"]
                .as_str()
                .unwrap()
                .contains("codewhale.agent_topology.v1")
        );
        assert_eq!(wire[1]["tool_calls"][0]["id"], wire[2]["tool_call_id"]);
    }

    #[test]
    fn compaction_does_not_merge_unrelated_adjacent_user_messages() {
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Earlier user text"}]},
            {"role":"user","content":[{"type":"text","text":"Run the suite"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
        ])).unwrap();
        messages.push(crate::compaction::compaction_checkpoint_message(
            &crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Summary", ""),
            ),
        ));
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[0]["content"], "Earlier user text");
        assert_eq!(wire[1]["role"], "user");
        assert!(
            wire[1]["content"]
                .as_str()
                .unwrap()
                .contains("Run the suite")
        );
        // The summary belongs to the round's own prompt, not to the retained
        // older turn it happens to sit next to in saved history.
        assert!(wire[1]["content"].as_str().unwrap().contains("Summary"));
        assert_eq!(wire[2]["role"], "assistant");
        assert_eq!(wire[3]["role"], "tool");
    }

    /// The provenance block, not the header text, decides relocation. Sessions
    /// from before the header was rewritten carry the legacy marker, and their
    /// first request must be reordered too.
    #[test]
    fn legacy_summary_carrier_moves_ahead_of_its_prompt_on_the_wire() {
        let mut messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {"role":"user","content":[{"type":"text","text":"Continue from the handoff"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"read","input":{"path":"a.txt"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
        ]))
        .unwrap();
        messages.push(crate::compaction::compaction_checkpoint_message(
            &crate::models::SystemPrompt::Text(format!(
                "{}\nold-format body",
                crate::compaction::LEGACY_COMPACTION_SUMMARY_MARKER
            )),
        ));

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<&str> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool"]);
        let prompt = wire[0]["content"].as_str().unwrap();
        assert!(prompt.contains("old-format body"));
        assert!(prompt.contains("Continue from the handoff"));
        assert_eq!(wire[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(wire[2]["tool_call_id"], "call_1");
    }

    /// A summary whose retained history has no prompt left anchors before the
    /// first assistant message instead of staying after the tool result. A
    /// history with neither anchor keeps it in place rather than inventing
    /// one; this fixture is unreachable from a real save, and the wire already
    /// drops the orphaned result for want of a matching tool call.
    #[test]
    fn summary_without_a_retained_prompt_anchors_before_the_assistant() {
        let mut messages = vec![Message {
            role: Role::Assistant,
            content: vec![fixture_tool_use("call_1")],
        }];
        messages.push(fixture_tool_result("call_1"));
        messages.push(crate::compaction::compaction_checkpoint_message(
            &crate::models::SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("Compacted summary", ""),
            ),
        ));

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<&str> = wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool"]);
        assert_eq!(wire[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(wire[2]["tool_call_id"], "call_1");

        let degenerate = vec![fixture_tool_result("call_1"), messages[2].clone()];
        let degenerate_wire = build_chat_messages(None, &degenerate, "gpt-4o");
        let roles: Vec<&str> = degenerate_wire
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["user"],
            "with no anchor the summary stays put and the orphaned result is dropped"
        );
    }

    fn fixture_tool_use(id: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.to_string(),
            name: "read".to_string(),
            input: serde_json::json!({"path": format!("{id}.txt")}),
            caller: None,
            thought_signature: None,
        }
    }

    fn fixture_tool_result(id: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: format!("result for {id}"),
                is_error: Some(false),
                content_blocks: None,
            }],
        }
    }

    /// A sidecar exactly as a compaction commit persisted it: built by the one
    /// production constructor, without placing it in a replacement history.
    fn persisted_topology_message() -> Message {
        let mut empty: Vec<Message> = Vec::new();
        crate::runtime_handoff::replace_agent_topology_checkpoint(&mut empty, &[]);
        empty.remove(0)
    }

    fn request_with_image() -> MessageRequest {
        MessageRequest {
            model: "gpt-4o".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![
                    ContentBlock::Text {
                        text: "what is in this screenshot?".to_string(),
                        cache_control: None,
                    },
                    ContentBlock::ImageUrl {
                        image_url: ImageUrlContent {
                            url: DATA_URL.to_string(),
                        },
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
        }
    }

    #[test]
    fn user_image_becomes_a_multimodal_parts_array() {
        let body = build_chat_wire_body(
            &request_with_image(),
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("wire body");

        let messages = body.body["messages"].as_array().expect("messages");
        let user = messages
            .iter()
            .find(|message| message["role"] == "user")
            .expect("a user message");
        let parts = user["content"]
            .as_array()
            .expect("content must be a parts array once an image is present, not a bare string");

        let image = parts
            .iter()
            .find(|part| part["type"] == "image_url")
            .expect("an image_url part");
        assert_eq!(image["image_url"]["url"], DATA_URL);

        let text = parts
            .iter()
            .find(|part| part["type"] == "text")
            .expect("the accompanying text part");
        assert!(
            text["text"]
                .as_str()
                .expect("text")
                .contains("what is in this screenshot?"),
            "the question must survive alongside the image: {user}"
        );
    }

    #[test]
    fn deepseek_vision_exp_uses_chat_image_url_request_shape() {
        let mut request = request_with_image();
        request.model = "deepseek-v4-flash-vision-exp".to_string();

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Deepseek,
            "https://api.deepseek.com/beta",
            false,
        )
        .expect("DeepSeek vision wire body");

        assert_eq!(body.body["model"], "deepseek-v4-flash-vision-exp");
        let messages = body.body["messages"].as_array().expect("messages");
        let user = messages
            .iter()
            .find(|message| message["role"] == "user")
            .expect("a user message");
        let parts = user["content"]
            .as_array()
            .expect("DeepSeek vision content must use multimodal parts");

        assert!(parts.iter().any(|part| {
            part["type"] == "text" && part["text"] == "what is in this screenshot?"
        }));
        assert!(
            parts.iter().any(|part| {
                part["type"] == "image_url" && part["image_url"]["url"] == DATA_URL
            })
        );
    }

    #[test]
    fn a_message_with_no_image_keeps_its_plain_string_content() {
        // Promoting every user turn to a parts array would change the request
        // bytes for every text-only route, and with them the prompt-cache
        // prefix. Images must be the only thing that triggers the array form.
        let mut request = request_with_image();
        request.messages[0]
            .content
            .retain(|block| !matches!(block, ContentBlock::ImageUrl { .. }));

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("wire body");

        let messages = body.body["messages"].as_array().expect("messages");
        let user = messages
            .iter()
            .find(|message| message["role"] == "user")
            .expect("a user message");
        assert!(
            user["content"].is_string(),
            "text-only turns must stay a plain string: {user}"
        );
    }

    #[test]
    fn tool_result_image_follows_its_tool_message_as_multimodal_user_content() {
        let mut request = request_with_image();
        request.messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call_image_1".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({"path": "shot.png"}),
                    caller: None,
                    thought_signature: None,
                }],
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

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("wire body");
        let messages = body.body["messages"].as_array().expect("messages");
        let tool_index = messages
            .iter()
            .position(|message| message["role"] == "tool")
            .expect("tool result");
        assert_eq!(messages[tool_index]["tool_call_id"], "call_image_1");
        assert_eq!(messages[tool_index]["content"], "screenshot captured");

        let image_message = &messages[tool_index + 1];
        assert_eq!(image_message["role"], "user");
        let parts = image_message["content"].as_array().expect("image parts");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,QUJD");
        assert!(
            parts[0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("read") && text.contains("call_image_1"))
        );
        assert_eq!(parts[3]["image_url"]["url"], "data:image/png;base64,REVG");
        assert!(!body.body.to_string().contains("local-only.png"));
    }

    #[test]
    fn tool_result_images_follow_the_entire_tool_call_batch() {
        let mut request = request_with_image();
        request.messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "call_image_1".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({"path": "first.png"}),
                        caller: None,
                        thought_signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_image_2".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({"path": "second.png"}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_image_1".to_string(),
                    content: "first screenshot captured".to_string(),
                    is_error: Some(false),
                    content_blocks: Some(vec![serde_json::json!({
                        "type": "image",
                        "mime_type": "image/png",
                        "data": "QUJD",
                    })]),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_image_2".to_string(),
                    content: "second screenshot captured".to_string(),
                    is_error: Some(false),
                    content_blocks: Some(vec![serde_json::json!({
                        "type": "image",
                        "mime_type": "image/png",
                        "data": "REVG",
                    })]),
                }],
            },
        ];

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Openai,
            "https://api.openai.com/v1",
            false,
        )
        .expect("wire body");
        let messages = body.body["messages"].as_array().expect("messages");
        let roles: Vec<_> = messages
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user"]);
        assert_eq!(messages[1]["tool_call_id"], "call_image_1");
        assert_eq!(messages[2]["tool_call_id"], "call_image_2");

        let image_parts = messages[3]["content"].as_array().expect("image parts");
        assert_eq!(image_parts.len(), 4);
        assert_eq!(
            image_parts[1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            image_parts[3]["image_url"]["url"],
            "data:image/png;base64,REVG"
        );
    }

    #[test]
    fn out_of_order_tool_results_remain_a_contiguous_complete_batch() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one"), fixture_tool_use("call_two")],
            },
            fixture_tool_result("call_two"),
            fixture_tool_result("call_one"),
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool"]);
        assert_eq!(wire[1]["tool_call_id"], "call_two");
        assert_eq!(wire[2]["tool_call_id"], "call_one");
    }

    #[test]
    fn incomplete_tool_result_batch_is_downgraded_before_serialization() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one"), fixture_tool_use("call_two")],
            },
            fixture_tool_result("call_one"),
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert!(
            !wire
                .iter()
                .any(|message| message.get("tool_calls").is_some()),
            "an incomplete tool batch must not reach the provider: {wire:?}"
        );
        assert!(
            !wire
                .iter()
                .any(|message| message["role"].as_str() == Some("tool")),
            "the partial result must be removed with its incomplete call batch: {wire:?}"
        );
    }

    #[test]
    fn interleaved_tool_result_batch_is_downgraded_before_serialization() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "call_one".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({"path": "first.png"}),
                        caller: None,
                        thought_signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_two".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({"path": "second.png"}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_one".to_string(),
                    content: "first screenshot captured".to_string(),
                    is_error: Some(false),
                    content_blocks: Some(vec![serde_json::json!({
                        "type": "image",
                        "mime_type": "image/png",
                        "data": "QUJD",
                    })]),
                }],
            },
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::Text {
                        text: "interloper".to_string(),
                        cache_control: None,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: "call_two".to_string(),
                        content: "second screenshot captured".to_string(),
                        is_error: Some(false),
                        content_blocks: Some(vec![serde_json::json!({
                            "type": "image",
                            "mime_type": "image/png",
                            "data": "REVG",
                        })]),
                    },
                ],
            },
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert!(
            !wire
                .iter()
                .any(|message| message.get("tool_calls").is_some()),
            "a non-contiguous tool batch must not reach the provider: {wire:?}"
        );
        assert!(
            !wire
                .iter()
                .any(|message| message["role"].as_str() == Some("tool")),
            "orphaned tool replies must be removed with their stripped call batch: {wire:?}"
        );
        assert!(
            !wire.iter().any(|message| {
                message["content"].as_array().is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part["type"].as_str() == Some("image_url"))
                })
            }),
            "images from a stripped tool batch must not survive as user input: {wire:?}"
        );
    }

    #[test]
    fn duplicate_tool_call_ids_are_downgraded_before_serialization() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "duplicate".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({"path": "first.png"}),
                        caller: None,
                        thought_signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: "duplicate".to_string(),
                        name: "read".to_string(),
                        input: serde_json::json!({"path": "second.png"}),
                        caller: None,
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "duplicate".to_string(),
                    content: "one result for two calls".to_string(),
                    is_error: Some(false),
                    content_blocks: Some(vec![serde_json::json!({
                        "type": "image",
                        "mime_type": "image/png",
                        "data": "QUJD",
                    })]),
                }],
            },
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert!(
            !wire
                .iter()
                .any(|message| message.get("tool_calls").is_some()),
            "duplicate call IDs cannot satisfy two tool calls: {wire:?}"
        );
        assert!(
            !wire
                .iter()
                .any(|message| message["role"].as_str() == Some("tool")),
            "the ambiguous tool result must be removed with the stripped batch: {wire:?}"
        );
        assert!(
            !wire.iter().any(|message| {
                message["content"].as_array().is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part["type"].as_str() == Some("image_url"))
                })
            }),
            "media from an ambiguous duplicate-ID batch must not survive: {wire:?}"
        );
    }

    /// Round-19 review: two blocking-response tool calls that SHARE an id
    /// used to erase the whole tool round — the second result was dropped as
    /// an unknown `tool_call_id`, the orphaned `tool_calls` entry was then
    /// stripped together with its assistant message, and the model received
    /// ZERO feedback for a round that executed or was refused.
    #[test]
    fn duplicate_blocking_tool_call_ids_stay_paired_on_the_follow_up_request() {
        let payload = json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-dup", "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}},
                {"id": "call-dup", "function": {"name": "read", "arguments": "["}}
            ]}}]
        });
        let parsed = super::parse_chat_message_for_route(
            &payload,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
        )
        .expect("the blocking response parses per tool");

        let ids: Vec<String> = parsed
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2, "both calls must survive: {parsed:?}");
        assert_ne!(
            ids[0], ids[1],
            "the duplicated id must be disambiguated so both calls pair: {ids:?}"
        );
        assert_eq!(
            ids[0], "call-dup",
            "the first occurrence keeps the model's own id verbatim"
        );
        let malformed = parsed
            .malformed_tool_arguments
            .as_ref()
            .expect("the malformed call is recorded per tool");
        assert!(
            malformed.contains_key(&ids[1]),
            "the provenance map keys the malformed call: {malformed:?}"
        );
        assert!(
            !malformed.contains_key(&ids[0]),
            "the valid sibling must not inherit the malformed verdict: {malformed:?}"
        );

        // The engine appends one result per call id; the follow-up request
        // must carry the whole round instead of erasing it.
        let mut messages = vec![Message {
            role: Role::Assistant,
            content: parsed.content.clone(),
        }];
        for id in &ids {
            messages.push(fixture_tool_result(id));
        }
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<&str> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(
            roles,
            ["assistant", "tool", "tool"],
            "the tool round must survive the duplicate id: {wire:?}"
        );
        let calls = wire[0]["tool_calls"]
            .as_array()
            .expect("the assistant tool_calls survive");
        assert_eq!(calls.len(), 2, "both calls stay on the wire: {wire:?}");
        assert_eq!(calls[0]["id"], json!(ids[0]));
        assert_eq!(calls[1]["id"], json!(ids[1]));
        assert_eq!(wire[1]["tool_call_id"], json!(ids[0]));
        assert_eq!(wire[2]["tool_call_id"], json!(ids[1]));
    }

    /// Control arm: DISTINCT ids keep their existing behavior unchanged.
    #[test]
    fn distinct_blocking_tool_call_ids_are_unchanged() {
        let payload = json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-a", "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}},
                {"id": "call-b", "function": {"name": "read", "arguments": "["}}
            ]}}]
        });
        let parsed = super::parse_chat_message_for_route(
            &payload,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
        )
        .expect("the blocking response parses per tool");

        let ids: Vec<String> = parsed
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec!["call-a".to_string(), "call-b".to_string()],
            "distinct ids are never rewritten"
        );

        let mut messages = vec![Message {
            role: Role::Assistant,
            content: parsed.content.clone(),
        }];
        for id in &ids {
            messages.push(fixture_tool_result(id));
        }
        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<&str> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool"], "{wire:?}");
        assert_eq!(wire[0]["tool_calls"][0]["id"], json!("call-a"));
        assert_eq!(wire[0]["tool_calls"][1]["id"], json!("call-b"));
        assert_eq!(wire[1]["tool_call_id"], json!("call-a"));
        assert_eq!(wire[2]["tool_call_id"], json!("call-b"));
    }

    /// [P2 follow-up] The blocking decoder's non-Moonshot fallback keeps
    /// malformed arguments as a raw string input; that string is persisted in
    /// child history and replayed, so it must share the malformed-arguments
    /// sentinel's 4 KiB prefix + byte-count receipt bound instead of carrying
    /// a multi-megabyte provider payload at full size.
    #[test]
    fn non_moonshot_blocking_decoder_bounds_oversized_malformed_tool_arguments() {
        let raw = format!("{{\"path\":\"unterminated{}", "x".repeat(64 * 1024));
        assert!(raw.len() > 64 * 1024);
        for (provider, base_url) in [
            (ApiProvider::Openai, ""),
            (
                ApiProvider::Openrouter,
                crate::config::DEFAULT_OPENROUTER_BASE_URL,
            ),
        ] {
            let payload = json!({
                "choices": [{"message": {"tool_calls": [
                    {"id": "call-huge", "function": {"name": "read", "arguments": raw.clone()}}
                ]}}]
            });
            let parsed = super::parse_chat_message_for_route(&payload, provider, base_url)
                .expect("the blocking response parses");
            assert!(
                parsed.malformed_tool_arguments.is_none(),
                "{provider:?}: non-Moonshot keeps its existing contract"
            );
            let ContentBlock::ToolUse { input, .. } = &parsed.content[0] else {
                panic!("expected a tool_use block: {parsed:?}");
            };
            let stored = input
                .as_str()
                .expect("non-Moonshot malformed arguments stay a string input");
            assert_eq!(
                stored,
                format!("{}…[truncated: {} bytes total]", &raw[..4096], raw.len()),
                "{provider:?}: oversized malformed raw arguments must be bounded \
                 with the original byte count announced"
            );
            assert!(stored.len() < 8 * 1024, "{provider:?}: {stored:?}");

            // The same bounded value is what child history replays on the
            // follow-up request, so the wire arguments stay bounded too.
            let messages = vec![
                Message {
                    role: Role::Assistant,
                    content: parsed.content.clone(),
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-huge".to_string(),
                        content: "invalid input".to_string(),
                        is_error: Some(true),
                        content_blocks: None,
                    }],
                },
            ];
            let wire = build_chat_messages(None, &messages, "gpt-4o");
            let wire_args = wire[0]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .expect("assistant tool-call arguments");
            assert!(
                wire_args.len() < 16 * 1024,
                "{provider:?}: replayed arguments must stay bounded, got {} bytes",
                wire_args.len()
            );
            assert!(
                wire_args.contains(&format!("…[truncated: {} bytes total]", raw.len())),
                "{provider:?}: replayed arguments must carry the original-size receipt"
            );
        }

        // Control: sub-cap malformed payloads stay verbatim (no receipt).
        let small = "{\"path\":\"unterminated";
        let payload = json!({
            "choices": [{"message": {"tool_calls": [
                {"id": "call-small", "function": {"name": "read", "arguments": small}}
            ]}}]
        });
        let parsed = super::parse_chat_message_for_route(&payload, ApiProvider::Openai, "")
            .expect("the blocking response parses");
        let ContentBlock::ToolUse { input, .. } = &parsed.content[0] else {
            panic!("expected a tool_use block: {parsed:?}");
        };
        assert_eq!(input, &serde_json::Value::String(small.to_string()));
    }

    fn text_block(text: &str) -> ContentBlock {
        ContentBlock::Text {
            text: text.to_string(),
            cache_control: None,
        }
    }

    /// One image attachment exactly as the tool loop appends it to a result's
    /// message (`core::engine::turn_loop::tool_result_message_content`): the
    /// `<image path>`-bracketed triplet that `expand_attachment_blocks`
    /// produces for user attachments.
    fn image_attachment_blocks(path: &str, data: &str) -> Vec<ContentBlock> {
        vec![
            text_block(&format!("<image path=\"{path}\">")),
            ContentBlock::ImageUrl {
                image_url: ImageUrlContent {
                    url: format!("data:image/png;base64,{data}"),
                },
            },
            text_block("</image>"),
        ]
    }

    /// The engine's stored shape for a tool that handed the model an image:
    /// the `ToolResult` block, then the attachment, in ONE user message.
    fn tool_result_with_attachment(id: &str, path: &str, data: &str) -> Message {
        let mut content = vec![ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content: format!("screenshot saved: {path}"),
            is_error: Some(false),
            content_blocks: None,
        }];
        content.extend(image_attachment_blocks(path, data));
        Message {
            role: Role::User,
            content,
        }
    }

    /// A screenshot-bearing tool call must stay visible to the model: the
    /// assistant `tool_calls`, the `role: tool` result directly after it, and
    /// the attachment after the run. Projecting the attachment first closed
    /// the contiguous run, so the result was dropped as "interrupted" and the
    /// safety pass then stripped the call — the model saw a text-only turn
    /// plus an unexplained image, and re-issued the same call forever.
    #[test]
    fn tool_result_with_trailing_attachment_keeps_the_batch_visible() {
        let messages = vec![
            Message {
                role: Role::User,
                content: vec![text_block("take a screenshot")],
            },
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_shot")],
            },
            tool_result_with_attachment("call_shot", "shot.png", "QUJD"),
            Message {
                role: Role::User,
                content: vec![text_block("continue")],
            },
        ];

        for model in ["gpt-4o", "deepseek-flash"] {
            let wire = build_chat_messages(None, &messages, model);
            let roles: Vec<_> = wire
                .iter()
                .map(|message| message["role"].as_str().expect("role"))
                .collect();
            assert_eq!(
                roles,
                ["user", "assistant", "tool", "user", "user"],
                "{model}: {wire:?}"
            );
            assert_eq!(
                wire[1]["tool_calls"][0]["id"], "call_shot",
                "{model}: the model must still see the call it made: {wire:?}"
            );
            assert_eq!(wire[2]["tool_call_id"], "call_shot", "{model}: {wire:?}");
            assert_eq!(
                wire[2]["content"], "screenshot saved: shot.png",
                "{model}: the result text must reach the model: {wire:?}"
            );
            let attachment = wire[3]["content"].as_array().expect("attachment parts");
            // The attachment's two tag blocks are this message's text parts,
            // joined like any user text; the image follows as its own part.
            assert_eq!(attachment[0]["text"], "<image path=\"shot.png\">\n</image>");
            assert_eq!(attachment[1]["type"], "image_url");
            assert_eq!(
                attachment[1]["image_url"]["url"],
                "data:image/png;base64,QUJD"
            );
            assert_eq!(wire[4]["content"], "continue", "{model}: {wire:?}");
        }
    }

    /// Each result of a parallel batch arrives in its own stored message. The
    /// first message's attachment must wait: sent in place it would sit
    /// between the two `role: tool` messages and cut the second result off.
    #[test]
    fn parallel_tool_result_attachments_wait_for_the_batch_to_close() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one"), fixture_tool_use("call_two")],
            },
            tool_result_with_attachment("call_one", "one.png", "QUJD"),
            tool_result_with_attachment("call_two", "two.png", "REVG"),
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user"], "{wire:?}");
        assert_eq!(wire[1]["tool_call_id"], "call_one");
        assert_eq!(wire[2]["tool_call_id"], "call_two");
        let urls: Vec<_> = wire[3]["content"]
            .as_array()
            .expect("attachment parts")
            .iter()
            .filter(|part| part["type"] == "image_url")
            .map(|part| part["image_url"]["url"].as_str().expect("url"))
            .collect();
        assert_eq!(
            urls,
            ["data:image/png;base64,QUJD", "data:image/png;base64,REVG"],
            "both attachments follow the run in stored order: {wire:?}"
        );
    }

    /// Text BEFORE the result is an interloper (pinned above: the batch is
    /// downgraded); text AFTER it rides behind the run. Only block order
    /// separates the two, so the same batch must survive one and not the
    /// other.
    #[test]
    fn only_content_before_the_result_interrupts_the_batch() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one")],
            },
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "call_one".to_string(),
                        content: "result for call_one".to_string(),
                        is_error: Some(false),
                        content_blocks: None,
                    },
                    text_block("after the result"),
                ],
            },
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(roles, ["assistant", "tool", "user"], "{wire:?}");
        assert_eq!(wire[1]["content"], "result for call_one");
        assert_eq!(wire[2]["content"], "after the result");
    }

    /// A batch the history never completes is retracted by the safety pass;
    /// the attachment that waited behind it is ordinary user input and must
    /// still be sent rather than vanish with the batch.
    #[test]
    fn attachment_behind_an_unclosed_batch_is_still_sent() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one"), fixture_tool_use("call_two")],
            },
            tool_result_with_attachment("call_one", "one.png", "QUJD"),
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        assert!(
            !wire
                .iter()
                .any(|message| message.get("tool_calls").is_some()),
            "an incomplete tool batch must not reach the provider: {wire:?}"
        );
        assert!(
            !wire
                .iter()
                .any(|message| message["role"].as_str() == Some("tool")),
            "the partial result must be removed with its incomplete call batch: {wire:?}"
        );
        assert!(
            wire.last()
                .and_then(|message| message["content"].as_array())
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part["image_url"]["url"] == "data:image/png;base64,QUJD")
                }),
            "the attachment is user input, not tool-result media: {wire:?}"
        );
    }

    /// The one flush that never waits for a close: held content goes out
    /// ahead of whatever message fails to feed the batch, so stored order
    /// survives even when that message also kills the rest of the run. A
    /// result whose id matches no pending call is exactly such a message —
    /// it is dropped as unattachable, while the earlier message's attachment
    /// keeps its place before the interloper's own text.
    #[test]
    fn held_attachment_precedes_an_intervening_message_that_kills_the_batch() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one"), fixture_tool_use("call_two")],
            },
            tool_result_with_attachment("call_one", "one.png", "QUJD"),
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "stale_call".to_string(),
                        content: "orphan result".to_string(),
                        is_error: Some(false),
                        content_blocks: None,
                    },
                    text_block("after the orphan"),
                ],
            },
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        // The interrupted run (both calls and the emitted result) is
        // retracted by the safety pass; the attachment keeps its stored
        // place ahead of the intervening text.
        assert_eq!(roles, ["user", "user"], "{wire:?}");
        assert!(
            wire[0]["content"].as_array().is_some_and(|parts| parts
                .iter()
                .any(|part| part["image_url"]["url"] == "data:image/png;base64,QUJD")),
            "the held attachment is sent before the intervening message: {wire:?}"
        );
        assert_eq!(wire[1]["content"], "after the orphan", "{wire:?}");
    }

    /// Media the result itself carried (`content_blocks`) and the attachment
    /// triplet appended after it both follow the tool run in stored order:
    /// the result's own media first, the message's trailing attachment
    /// behind it.
    #[test]
    fn deferred_media_and_a_trailing_attachment_keep_stored_order_at_close() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![fixture_tool_use("call_one"), fixture_tool_use("call_two")],
            },
            Message {
                role: Role::User,
                content: [
                    vec![ContentBlock::ToolResult {
                        tool_use_id: "call_one".to_string(),
                        content: "screenshot saved: blue.png".to_string(),
                        is_error: Some(false),
                        content_blocks: Some(vec![serde_json::json!({
                            "type": "image",
                            "mime_type": "image/png",
                            "data": "QkxVRQ==",
                        })]),
                    }],
                    image_attachment_blocks("red.png", "UkVE"),
                ]
                .concat(),
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_two".to_string(),
                    content: "second result".to_string(),
                    is_error: Some(false),
                    content_blocks: None,
                }],
            },
        ];

        let wire = build_chat_messages(None, &messages, "gpt-4o");
        let roles: Vec<_> = wire
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect();
        assert_eq!(
            roles,
            ["assistant", "tool", "tool", "user", "user"],
            "{wire:?}"
        );
        assert_eq!(
            wire[3]["content"][1]["image_url"]["url"], "data:image/png;base64,QkxVRQ==",
            "the result's own media follows the run first: {wire:?}"
        );
        assert_eq!(
            wire[4]["content"][1]["image_url"]["url"], "data:image/png;base64,UkVE",
            "the trailing attachment follows the result's media: {wire:?}"
        );
    }

    /// The xAI lane must land the schema-constraint note even when a tool
    /// carries an empty description — mirroring the Responses and Anthropic
    /// lanes, which substitute the note instead of dropping it.
    #[test]
    fn xai_chat_lands_constraint_note_when_tool_description_is_empty() {
        let union_schema = serde_json::json!({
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
        });
        let tool = |name: &str, description: &str| Tool {
            tool_type: None,
            name: name.to_string(),
            description: description.to_string(),
            input_schema: union_schema.clone(),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };
        let request = MessageRequest {
            model: "grok-4".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "apply a patch".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![
                tool("apply_patch", ""),
                tool("lookup", "Lookup things."),
            ]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Xai,
            crate::config::DEFAULT_XAI_BASE_URL,
            false,
        )
        .expect("xAI wire body");

        const NOTE: &str = "Exactly one of these parameter groups must be provided: `changes` | `patch` | `replace`.";
        let tools = body.body["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2, "both tools must survive sanitization");
        assert_eq!(
            tools[0]["function"]["description"], NOTE,
            "an empty description must be substituted with the note, not dropped or space-prefixed"
        );
        assert_eq!(
            tools[1]["function"]["description"],
            format!("Lookup things. {NOTE}"),
            "a non-empty description keeps the appended-note form"
        );
    }

    /// A root `oneOf` whose every branch declares `type: "object"` is a
    /// documented-good xAI parameters root (2026-10-10 function-calling
    /// doc): the xAI lane must keep the union — variants and all — instead
    /// of folding it into one merged object.
    #[test]
    fn xai_chat_keeps_root_union_of_object_branches() {
        let union_schema = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "email"},
                        "address": {"type": "string"}
                    },
                    "required": ["kind", "address"]
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "sms"},
                        "phone": {"type": "string"}
                    },
                    "required": ["kind", "phone"]
                }
            ]
        });
        let tool = Tool {
            tool_type: None,
            name: "notify".to_string(),
            description: "Send a notification.".to_string(),
            input_schema: union_schema,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };
        let request = MessageRequest {
            model: "grok-4".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "notify someone".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![tool]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Xai,
            crate::config::DEFAULT_XAI_BASE_URL,
            false,
        )
        .expect("xAI wire body");

        let parameters = &body.body["tools"][0]["function"]["parameters"];
        let branches = parameters["oneOf"]
            .as_array()
            .expect("root oneOf must survive");
        assert_eq!(branches.len(), 2, "both object variants must survive");
        assert_eq!(
            branches[0]["required"],
            serde_json::json!(["kind", "address"])
        );
        assert_eq!(
            branches[1]["required"],
            serde_json::json!(["kind", "phone"])
        );
        assert!(
            parameters.get("type").is_none(),
            "the root must not gain a forced object type: {parameters}"
        );
        assert!(
            parameters.get("properties").is_none(),
            "branch properties must not be merged into the root: {parameters}"
        );
    }

    /// The Moonshot Tool Use documentation requires "The root of `parameters`
    /// must be an `object`" (https://platform.kimi.ai/docs/api/tool-use,
    /// fetched 2026-11-05). The MFJS specification lists `anyOf` as an
    /// applicator but does not authorize it at a parameters root; on the
    /// conflicting documents the strict face wins, so a root union of object
    /// branches is rejected in the strict lane because merging away their
    /// constraints would be lossy. An explicit `strict:false` preserves the
    /// exact same root union without an MFJS note.
    #[test]
    fn kimi_chat_root_union_requires_explicit_strict_false() {
        let union_schema = serde_json::json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": {"type": "string", "pattern": "^[a-z]+$", "format": "email", "minLength": 1},
                        "outline": {"type": "string"}
                    },
                    "required": ["kind", "outline"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["kind", "content"],
                    "additionalProperties": false
                }
            ],
            "dependentSchemas": {"kind": {"required": ["outline"]}},
            "default": {"kind": "outline"}
        });
        let tool = Tool {
            tool_type: None,
            name: "deck".to_string(),
            description: "Build a slide deck.".to_string(),
            input_schema: union_schema,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        };
        let mut request = MessageRequest {
            model: crate::config::KIMI_CODE_K3_MODEL.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "build the deck".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![tool]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("Kimi Code wire body");

        assert_eq!(body.omitted_tool_names, ["deck"]);
        assert!(body.body.get("tools").is_none());

        let original_parameters = request.tools.as_ref().unwrap()[0].input_schema.clone();
        let original_description = request.tools.as_ref().unwrap()[0].description.clone();
        request.tools.as_mut().unwrap()[0].strict = Some(false);
        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_KIMI_CODE_BASE_URL,
            false,
        )
        .expect("explicit strict:false preserves an object-proving root union");
        assert!(body.omitted_tool_names.is_empty());
        let function = &body.body["tools"][0]["function"];
        assert_eq!(function["strict"], json!(false));
        assert_eq!(function["parameters"], original_parameters);
        assert_eq!(function["description"], json!(original_description));
    }

    #[test]
    fn strict_false_still_rejects_a_root_that_is_not_provably_an_object() {
        let mut request = MessageRequest {
            model: crate::config::MOONSHOT_KIMI_K3_MODEL.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "probe".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![Tool {
                tool_type: None,
                name: "not_always_an_object".to_string(),
                description: "probe".to_string(),
                input_schema: json!({
                    "anyOf": [
                        {"type": "object", "properties": {"value": {"type": "string"}}},
                        {"type": "string"}
                    ]
                }),
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: None,
                cache_control: None,
            }]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };
        request.tools.as_mut().unwrap()[0].strict = Some(false);

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the invalid tool is refused without automatic downgrading");
        assert_eq!(body.omitted_tool_names, ["not_always_an_object"]);
        assert!(body.body.get("tools").is_none());

        // `allOf` with an object branch still PROVES an object root, but
        // `allOf` sits outside the MFJS supported set and outside the
        // reviewed relaxed extras, so the round-19 keyword gate drops the tool
        // per-tool instead of shipping a keyword the vendor documents nowhere
        // (a rejection there is a whole-request 400 against a session-pinned
        // tools array). The proof itself is unchanged.
        request.tools.as_mut().unwrap()[0].input_schema = json!({
            "allOf": [
                {"type": "object", "properties": {"value": {"type": "string"}}},
                {"required": ["value"]}
            ]
        });
        assert!(
            super::moonshot_parameters_prove_object(
                &request.tools.as_ref().unwrap()[0].input_schema
            ),
            "allOf with an object branch still proves the root object"
        );
        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("an allOf-carrying relaxed tool drops per-tool");
        assert_eq!(body.omitted_tool_names, ["not_always_an_object"]);
        assert!(body.body.get("tools").is_none());

        request.tools.as_mut().unwrap()[0].input_schema = json!({
            "type": "object",
            "description": "x".repeat(120_001)
        });
        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("raw oversized strict:false input must fail closed");
        assert_eq!(body.omitted_tool_names, ["not_always_an_object"]);
        assert!(body.body.get("tools").is_none());

        let mut deep = json!("leaf");
        for _ in 0..=64 {
            deep = json!({"nested": deep});
        }
        // Instance-data depth is not schema depth (round-14 review): the
        // relaxed budgets bound bytes and schema structure, and this
        // schema's structure is shallow, so the tool ships with its payload
        // verbatim instead of being dropped by the payload's depth.
        request.tools.as_mut().unwrap()[0].input_schema =
            json!({"type": "object", "default": deep});
        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("a shallow schema with a deep default payload ships relaxed");
        assert!(body.omitted_tool_names.is_empty());
        assert_eq!(
            body.body["tools"][0]["function"]["name"],
            json!("not_always_an_object"),
            "the tool survives with its declared non-strict lane",
        );

        let referenced = json!({
            "$defs": {"arguments": {"type": "object"}},
            "$ref": "#/$defs/arguments"
        });
        let original = referenced.clone();
        assert!(super::moonshot_parameters_prove_object(&referenced));
        assert_eq!(
            referenced, original,
            "root proof must not mutate the schema"
        );
        assert!(!super::moonshot_parameters_prove_object(&json!({
            "$ref": "#/$defs/missing"
        })));
        assert!(!super::moonshot_parameters_prove_object(&json!({
            "$defs": {
                "a": {"$ref": "#/$defs/b"},
                "b": {"$ref": "#/$defs/a"}
            },
            "$ref": "#/$defs/a"
        })));
        let mut deep_reference = json!({"type": "string"});
        for index in 0..65 {
            deep_reference = json!({
                "$defs": {"next": deep_reference},
                "$ref": "#/$defs/next"
            });
            assert!(
                !super::moonshot_parameters_prove_object(&deep_reference),
                "depth {index}"
            );
        }
    }

    /// The proof-step budget must cover the widest union the relaxed budgets
    /// admit. Each `anyOf` branch costs its Evaluate plus the composition
    /// continuation (~2 steps per branch), so the old 512-step cap proved a
    /// root union true only up to ~254 branches — half of
    /// `MFJS_MAX_ANY_OF_ITEMS` (500) — and strict:false tools with wider
    /// unions passed every budget, failed the proof, and dropped off the wire
    /// silently (round-4 review P2-2). At 1024 the boundary sits at 510
    /// branches: the full 500-branch budget proves, and runaway schemas still
    /// fail closed.
    #[test]
    fn moonshot_proof_steps_cover_the_relaxed_any_of_budget() {
        let branch = json!({"type": "object"});
        let proves = |branches: usize| {
            super::moonshot_parameters_prove_object(&json!({
                "anyOf": vec![branch.clone(); branches]
            }))
        };
        assert!(
            proves(500),
            "the 500-branch union the relaxed budgets admit (MFJS_MAX_ANY_OF_ITEMS) must prove"
        );
        assert!(
            proves(510),
            "2 × 510 steps + the root tasks stay within 1024"
        );
        assert!(!proves(511), "the step cap still fails closed past 1024");
        assert!(
            !proves(2000),
            "a runaway union is rejected by the step cap, not by walking forever"
        );
    }

    /// The proof must survive NESTED untyped unions when a wide union's
    /// branches share one inner schema. Each branch's dispatch costs ~2 steps,
    /// but re-proving the shared inner union per branch costs ~11, so a legal
    /// relaxed schema (~146 branches, every `anyOf` node far under the
    /// 500-branch budget) exhausted the 1024-step cap and failed closed
    /// (round-5 review P2-1). The node memo records a completed verdict keyed
    /// by the node's stable address — sound because a cycle-clean proof is
    /// stack-context-free (`$ref` hops push their own continuation frames
    /// rather than inheriting context) and recorded only after the node's
    /// whole closure proved true — so every further branch that reaches the
    /// shared subtree costs only its dispatch steps, while the step cap
    /// still fails closed on runaway width.
    #[test]
    fn moonshot_proof_memoizes_shared_nested_untyped_unions_within_the_budget() {
        let inner = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"value": {"type": "string"}},
                    "required": ["value"]
                },
                {"type": "object"}
            ]
        });
        let proves = |branches: usize| {
            super::moonshot_parameters_prove_object(&json!({
                "anyOf": vec![json!({"$ref": "#/$defs/branch"}); branches],
                "$defs": {"branch": inner.clone()}
            }))
        };
        assert!(
            proves(146),
            "a 146-branch union of $ref-shared nested untyped unions proves inside the budget"
        );
        assert!(
            !proves(2000),
            "runaway width still fails closed under the step cap even with the memo"
        );
    }

    /// The address memo only helps nodes that are REVISITED (`$ref` sharing),
    /// so the Pydantic-style inline shape — a wide union whose branches each
    /// carry their own nested untyped union by VALUE, identical across
    /// branches — paid the full first proof per branch and still tripped the
    /// step cap (round-5 review F1). The content memo reuses the completed
    /// verdict of a `$ref`-FREE subtree wherever the same content reappears,
    /// so identical inline branches cost their dispatch steps after the
    /// first. Content-distinct branches have no reusable verdict, and the
    /// cap still bounds their total proof work (fail-closed, honestly
    /// semantic — those schemas keep costing O(branch × subtree)).
    #[test]
    fn moonshot_proof_content_memo_covers_inline_nested_untyped_unions_within_the_budget() {
        let proves_identical = |branches: usize| {
            super::moonshot_parameters_prove_object(&json!({
                "anyOf": (0..branches)
                    .map(|_| {
                        json!({
                            "anyOf": [
                                {
                                    "type": "object",
                                    "properties": {"value": {"type": "string"}},
                                    "required": ["value"]
                                },
                                {"type": "object"}
                            ]
                        })
                    })
                    .collect::<Vec<_>>()
            }))
        };
        assert!(
            proves_identical(146),
            "146 branches of identical inline nested untyped unions prove within the budget"
        );
        let distinct = json!({
            "anyOf": (0..200)
                .map(|index| {
                    json!({
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": {(format!("value_{index}")): {"type": "string"}}
                            },
                            {"type": "object"}
                        ]
                    })
                })
                .collect::<Vec<_>>()
        });
        assert!(
            !super::moonshot_parameters_prove_object(&distinct),
            "content-distinct inline unions have no reusable verdict and stay capped"
        );
    }

    /// End-to-end: a strict:false Moonshot tool whose root `anyOf` holds 490
    /// trivial object branches — a width the OLD proof-step budget could not
    /// prove — passes every relaxed budget, proves the object root, and ships
    /// on the wire with its schema preserved verbatim (round-4 review P2-2).
    #[test]
    fn moonshot_relaxed_wide_union_ships_within_the_proof_step_budget() {
        let branch = json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"]
        });
        let union_schema = json!({
            "anyOf": vec![branch; 490],
            "default": {"value": "probe"}
        });
        let tool = Tool {
            tool_type: None,
            name: "wide_union".to_string(),
            description: "probe".to_string(),
            input_schema: union_schema.clone(),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(false),
            cache_control: None,
        };
        let request = MessageRequest {
            model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "probe".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![tool]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the 490-branch union proves the object root under the raised step budget");

        assert!(
            body.omitted_tool_names.is_empty(),
            "the wide union must not be dropped: {:?}",
            body.omitted_tool_names
        );
        let function = &body.body["tools"][0]["function"];
        assert_eq!(function["strict"], json!(false));
        assert_eq!(
            function["parameters"], union_schema,
            "relaxed semantics ship the schema verbatim"
        );
    }

    /// End-to-end: a strict:false Moonshot tool whose parameter root is a
    /// 146-branch union whose branches all `$ref`-share one nested untyped
    /// union passes every relaxed budget, proves the object root under the
    /// node memo (the per-branch re-proof used to exhaust the step budget and
    /// drop the tool), and ships on the wire with its schema preserved
    /// verbatim (round-5 review P2-1).
    #[test]
    fn moonshot_relaxed_shared_nested_union_ships_within_the_proof_step_budget() {
        let union_schema = json!({
            "anyOf": vec![json!({"$ref": "#/$defs/nested_branch"}); 146],
            "$defs": {
                "nested_branch": {
                    "anyOf": [
                        {
                            "type": "object",
                            "properties": {"value": {"type": "string"}},
                            "required": ["value"]
                        },
                        {"type": "object"}
                    ]
                }
            }
        });
        let tool = Tool {
            tool_type: None,
            name: "shared_nested_union".to_string(),
            description: "probe".to_string(),
            input_schema: union_schema.clone(),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(false),
            cache_control: None,
        };
        let request = MessageRequest {
            model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "probe".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![tool]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the shared nested union proves the object root under the node memo");

        assert!(
            body.omitted_tool_names.is_empty(),
            "the shared nested union must not be dropped: {:?}",
            body.omitted_tool_names
        );
        let function = &body.body["tools"][0]["function"];
        assert_eq!(function["strict"], json!(false));
        assert_eq!(
            function["parameters"], union_schema,
            "relaxed semantics ship the schema verbatim"
        );
    }

    /// End-to-end: the Pydantic-style INLINE shape — a strict:false Moonshot
    /// tool whose parameter root is a 146-branch union whose branches each
    /// carry their own nested untyped union by value (no `$defs`, no `$ref`)
    /// — passes every relaxed budget, proves the object root under the
    /// content memo, and ships on the wire with its schema preserved
    /// verbatim (round-5 review F1).
    #[test]
    fn moonshot_relaxed_inline_nested_union_ships_within_the_proof_step_budget() {
        let union_schema = json!({
            "anyOf": (0..146)
                .map(|_| {
                    json!({
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": {"value": {"type": "string"}},
                                "required": ["value"]
                            },
                            {"type": "object"}
                        ]
                    })
                })
                .collect::<Vec<_>>()
        });
        let tool = Tool {
            tool_type: None,
            name: "inline_nested_union".to_string(),
            description: "probe".to_string(),
            input_schema: union_schema.clone(),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(false),
            cache_control: None,
        };
        let request = MessageRequest {
            model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "probe".to_string(),
                    cache_control: None,
                }],
            }],
            max_tokens: 128,
            system: None,
            tools: Some(vec![tool]),
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: None,
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Moonshot,
            crate::config::DEFAULT_MOONSHOT_BASE_URL,
            false,
        )
        .expect("the inline nested union proves the object root under the content memo");

        assert!(
            body.omitted_tool_names.is_empty(),
            "the inline nested union must not be dropped: {:?}",
            body.omitted_tool_names
        );
        let function = &body.body["tools"][0]["function"];
        assert_eq!(function["strict"], json!(false));
        assert_eq!(
            function["parameters"], union_schema,
            "relaxed semantics ship the schema verbatim"
        );
    }
}

#[cfg(test)]
mod mistral_reasoning_tests {
    use super::*;

    fn request_with_assistant_thinking_and_tool() -> MessageRequest {
        MessageRequest {
            model: "mistral-medium-latest".to_string(),
            messages: vec![
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Thinking {
                            thinking: "Inspect the current state before calling the tool."
                                .to_string(),
                            signature: None,
                            state: None,
                            redacted_data: None,
                            reasoning_details: None,
                        },
                        ContentBlock::Text {
                            text: "I will inspect it now.".to_string(),
                            cache_control: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call-1".to_string(),
                            name: "read_file".to_string(),
                            input: json!({"path": "README.md"}),
                            caller: None,
                            thought_signature: None,
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-1".to_string(),
                        content: "contents".to_string(),
                        is_error: None,
                        content_blocks: None,
                    }],
                },
            ],
            max_tokens: 64,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: Some("high".to_string()),
            stream: None,
            temperature: None,
            top_p: None,
        }
    }

    #[test]
    fn mistral_effort_wire_value_covers_codewhale_tiers() {
        assert_eq!(mistral_reasoning_effort_wire_value("off"), Some("none"));
        assert_eq!(
            mistral_reasoning_effort_wire_value("disabled"),
            Some("none")
        );
        assert_eq!(mistral_reasoning_effort_wire_value("none"), Some("none"));
        assert_eq!(mistral_reasoning_effort_wire_value("false"), Some("none"));
        assert_eq!(mistral_reasoning_effort_wire_value("high"), Some("high"));
        assert_eq!(mistral_reasoning_effort_wire_value("xhigh"), Some("high"));
        assert_eq!(mistral_reasoning_effort_wire_value("max"), Some("high"));
        assert_eq!(mistral_reasoning_effort_wire_value("ultra"), Some("high"));
        assert_eq!(
            mistral_reasoning_effort_wire_value("ultracode"),
            Some("high")
        );
        // Intermediate tiers must be omitted so the request falls back to
        // Mistral's own default rather than 400 code 3051 on unsupported
        // values like "low"/"medium" that the server does not accept today.
        assert_eq!(mistral_reasoning_effort_wire_value("low"), None);
        assert_eq!(mistral_reasoning_effort_wire_value("medium"), None);
        assert_eq!(mistral_reasoning_effort_wire_value("mid"), None);
        assert_eq!(mistral_reasoning_effort_wire_value("minimal"), None);
    }

    #[test]
    fn mistral_model_gate_only_matches_reasoning_capable_families() {
        assert!(mistral_model_supports_reasoning("mistral-medium-latest"));
        assert!(mistral_model_supports_reasoning("mistral-medium-3-5"));
        assert!(mistral_model_supports_reasoning("mistral-small-latest"));
        assert!(mistral_model_supports_reasoning("mistral-small-2603"));
        assert!(mistral_model_supports_reasoning("magistral-small-latest"));
        assert!(mistral_model_supports_reasoning("MISTRAL-MEDIUM-LATEST"));
        assert!(!mistral_model_supports_reasoning("mistral-code-latest"));
        assert!(!mistral_model_supports_reasoning("codestral-latest"));
        assert!(!mistral_model_supports_reasoning("mistral-large-latest"));
        assert!(!mistral_model_supports_reasoning("mistral-nemo-2407"));
    }

    #[test]
    fn mistral_route_shaper_writes_reasoning_only_for_supported_models() {
        let mut body = json!({"model": "mistral-medium-latest"});
        apply_mistral_route_reasoning_controls(
            &mut body,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
            "mistral-medium-latest",
            Some("high"),
        );
        assert_eq!(body["reasoning_effort"], json!("high"));

        let mut body = json!({"model": "mistral-code-latest"});
        apply_mistral_route_reasoning_controls(
            &mut body,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
            "mistral-code-latest",
            Some("high"),
        );
        assert!(
            body.get("reasoning_effort").is_none(),
            "non-reasoning models must never see reasoning_effort (Mistral 400s on 3051): {body}"
        );

        let mut body = json!({"model": "mistral-medium-latest", "reasoning_effort": "stale"});
        apply_mistral_route_reasoning_controls(
            &mut body,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
            "mistral-medium-latest",
            Some("low"),
        );
        assert!(
            body.get("reasoning_effort").is_none(),
            "intermediate tiers must be stripped rather than sent unsupported: {body}"
        );

        // Non-Mistral providers must not be touched by this shaper.
        let mut body = json!({"model": "deepseek-v4-pro", "reasoning_effort": "high"});
        apply_mistral_route_reasoning_controls(
            &mut body,
            ApiProvider::Deepseek,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
            "deepseek-v4-pro",
            Some("high"),
        );
        assert_eq!(body["reasoning_effort"], json!("high"));

        let mut body = json!({
            "model": "mistral-medium-latest",
            "thinking": {"type": "enabled"},
            "reasoning_effort": "stale",
        });
        apply_mistral_route_reasoning_controls(
            &mut body,
            ApiProvider::Mistral,
            "https://gateway.example.test/v1",
            "mistral-medium-latest",
            Some("high"),
        );
        assert!(body.get("thinking").is_none());
        assert!(body.get("reasoning_effort").is_none());

        let mut native = json!({"model": "magistral-small-latest"});
        apply_mistral_route_reasoning_controls(
            &mut native,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
            "magistral-small-latest",
            Some("off"),
        );
        assert!(
            native.get("reasoning_effort").is_none(),
            "legacy native Magistral is always-reasoning and does not use the adjustable effort field"
        );
    }

    #[test]
    fn mistral_wire_dialect_is_limited_to_exact_first_party_routes() {
        for official in [
            "https://api.mistral.ai/v1",
            "https://api.eu.mistral.ai/v1/",
            "https://api.us.mistral.ai/v1",
        ] {
            assert!(is_exact_mistral_chat_route(ApiProvider::Mistral, official));
        }
        for neighbor in [
            "http://api.mistral.ai/v1",
            "https://api.mistral.ai/v2",
            "https://proxy.example.test/v1",
            "https://api.mistral.ai.evil.test/v1",
        ] {
            assert!(!is_exact_mistral_chat_route(ApiProvider::Mistral, neighbor));
        }
        assert!(!is_exact_mistral_chat_route(
            ApiProvider::Openai,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
        ));
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Mistral,
                crate::config::DEFAULT_MISTRAL_BASE_URL,
                "mistral-medium-latest",
                None,
            ),
            ReasoningStreamStyle::MistralBlocks
        );
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Mistral,
                "https://gateway.example.test/v1",
                "mistral-medium-latest",
                None,
            ),
            ReasoningStreamStyle::None
        );
    }

    #[test]
    fn extract_mistral_polymorphic_content_flattens_thinking_and_text() {
        // Non-reasoning response: plain string content. Extractor returns
        // (None, None) so the shared string fallback still runs.
        let plain = json!({"content": "Hello world"});
        assert_eq!(extract_mistral_polymorphic_content(&plain), (None, None));

        // Missing content: no panic, returns (None, None).
        let empty = json!({});
        assert_eq!(extract_mistral_polymorphic_content(&empty), (None, None));

        // Reasoning response: nested thinking array + text block.
        let reasoning = json!({"content": [
            {"type": "thinking", "thinking": [
                {"type": "text", "text": "First "},
                {"type": "text", "text": "second."},
            ], "closed": true},
            {"type": "text", "text": "Final answer."},
        ]});
        let (thinking, text) = extract_mistral_polymorphic_content(&reasoning);
        assert_eq!(thinking.as_deref(), Some("First second."));
        assert_eq!(text.as_deref(), Some("Final answer."));

        // Thinking-only chunk (mid-stream) with no closing text yet.
        let thinking_only = json!({"content": [
            {"type": "thinking", "thinking": [{"type": "text", "text": "still thinking"}]},
        ]});
        let (thinking, text) = extract_mistral_polymorphic_content(&thinking_only);
        assert_eq!(thinking.as_deref(), Some("still thinking"));
        assert_eq!(text, None);
    }

    #[test]
    fn reshape_mistral_messages_reconstructs_polymorphic_shape_for_assistant_replay() {
        // Assistant message with stored reasoning_content is reshaped into
        // Mistral's polymorphic content-as-array shape.
        let mut messages = vec![
            json!({"role": "user", "content": "compute 3+4"}),
            json!({
                "role": "assistant",
                "content": "The answer is 7.",
                "reasoning_content": "Let me add 3 and 4 to get 7.",
            }),
            json!({"role": "user", "content": "now multiply by 2"}),
        ];
        reshape_mistral_messages_for_reasoning_replay(&mut messages);

        assert_eq!(messages[0]["role"], "user");
        assert!(
            messages[0]["content"].is_string(),
            "user turns are left untouched: {}",
            messages[0]
        );

        assert_eq!(messages[1]["role"], "assistant");
        assert!(
            messages[1].get("reasoning_content").is_none(),
            "reasoning_content field must be removed after reshape: {}",
            messages[1]
        );
        let content = messages[1]["content"]
            .as_array()
            .expect("assistant content is now an array");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["closed"], true);
        assert_eq!(content[0]["thinking"][0]["type"], "text");
        assert_eq!(
            content[0]["thinking"][0]["text"],
            "Let me add 3 and 4 to get 7."
        );
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "The answer is 7.");

        // Assistant with no reasoning stays as-is (plain string content).
        let mut plain = vec![json!({"role": "assistant", "content": "hi"})];
        reshape_mistral_messages_for_reasoning_replay(&mut plain);
        assert_eq!(plain[0]["content"], "hi");

        // Empty reasoning is treated as absent — no reshape.
        let mut empty = vec![json!({
            "role": "assistant",
            "content": "hi",
            "reasoning_content": "   ",
        })];
        reshape_mistral_messages_for_reasoning_replay(&mut empty);
        assert_eq!(empty[0]["content"], "hi");
    }

    #[test]
    fn mistral_prompt_builder_replays_stored_thinking_as_polymorphic_content() {
        let request = request_with_assistant_thinking_and_tool();
        let exact = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
        );
        let assistant = &exact[0];
        assert!(assistant.get("reasoning_content").is_none());
        assert!(assistant.get("tool_calls").is_some());
        let content = assistant["content"]
            .as_array()
            .expect("exact Mistral history uses polymorphic content");
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(
            content[0]["thinking"][0]["text"],
            "Inspect the current state before calling the tool."
        );
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "I will inspect it now.");

        for (provider, base_url) in [
            (ApiProvider::Mistral, "https://gateway.example.test/v1"),
            (ApiProvider::Openai, crate::config::DEFAULT_MISTRAL_BASE_URL),
        ] {
            let neighbor = build_chat_messages_for_request_and_provider_and_route(
                &request, provider, base_url,
            );
            assert!(neighbor[0].get("reasoning_content").is_none());
            assert!(
                neighbor[0]["content"].is_string(),
                "unproven routes must not inherit Mistral's polymorphic dialect: {}",
                neighbor[0]
            );
        }
    }

    #[test]
    fn mistral_stream_tool_call_replay_does_not_gain_reasoning_content() {
        let request = request_with_assistant_thinking_and_tool();
        let wire = build_chat_wire_body(
            &request,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
            true,
        )
        .expect("Mistral stream wire body");
        let assistant = &wire.body["messages"][0];
        assert!(assistant["content"].is_array());
        assert!(assistant.get("reasoning_content").is_none());
        assert!(assistant.get("tool_calls").is_some());
        assert_eq!(wire.body["reasoning_effort"], "high");
        assert_eq!(wire.replay_input_tokens, None);
    }

    #[test]
    fn mistral_nonstream_parser_is_route_isolated() {
        let payload = json!({
            "id": "chatcmpl-mistral",
            "model": "mistral-medium-latest",
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": [
                        {"type": "text", "text": "private trace"}
                    ], "closed": true},
                    {"type": "text", "text": "public answer"}
                ]}
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2}
        });
        let mistral = parse_chat_message_for_route(
            &payload,
            ApiProvider::Mistral,
            crate::config::DEFAULT_MISTRAL_BASE_URL,
        )
        .expect("Mistral payload parses");
        assert!(matches!(
            &mistral.content[0],
            ContentBlock::Thinking { thinking, .. } if thinking == "private trace"
        ));
        assert!(matches!(
            &mistral.content[1],
            ContentBlock::Text { text, .. } if text == "public answer"
        ));

        let generic = parse_chat_message(&payload).expect("generic payload parses");
        assert!(
            !generic
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Thinking { .. })),
            "typed arrays from another provider must not be reinterpreted as Mistral thinking"
        );
    }

    #[test]
    fn mistral_shared_capability_matches_wire_contract() {
        for model in [
            "mistral-medium-latest",
            "mistral-small-latest",
            "magistral-small-latest",
        ] {
            assert!(crate::models::model_supports_reasoning(model), "{model}");
        }
        for model in ["mistral-code-latest", "mistral-large-latest"] {
            assert!(!crate::models::model_supports_reasoning(model), "{model}");
        }
    }
}

#[cfg(test)]
mod google_thought_signature_tests {
    use super::*;

    // ── Google thought signatures (#v0.9.8 Google backend) ──────────────
    use crate::config::{DEFAULT_GOOGLE_BASE_URL, DEFAULT_OPENAI_BASE_URL};

    fn google_request_with_signed_tool(signature: Option<&str>) -> MessageRequest {
        MessageRequest {
            model: "gemini-3.1-pro-preview".to_string(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "Read the config.".to_string(),
                        cache_control: None,
                    }],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: "Reading now.".to_string(),
                            cache_control: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call-g-1".to_string(),
                            name: "read".to_string(),
                            input: json!({"path": "config.toml"}),
                            caller: None,
                            thought_signature: signature.map(str::to_string),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-g-1".to_string(),
                        content: "key = \"value\"".to_string(),
                        is_error: None,
                        content_blocks: None,
                    }],
                },
            ],
            max_tokens: 64,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: Some("high".to_string()),
            stream: None,
            temperature: None,
            top_p: None,
        }
    }

    #[test]
    fn google_route_round_trips_thought_signatures_on_replayed_tool_calls() {
        let request = google_request_with_signed_tool(Some("SIG-abc123"));
        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
        );
        let assistant = messages
            .iter()
            .find(|m| m.get("role") == Some(&json!("assistant")))
            .expect("assistant replay message");
        let signature = assistant
            .pointer("/tool_calls/0/extra_content/google/thought_signature")
            .and_then(serde_json::Value::as_str);
        assert_eq!(signature, Some("SIG-abc123"));
    }

    #[test]
    fn google_route_fails_closed_when_replayed_signature_is_missing() {
        let request = google_request_with_signed_tool(None);
        let error = build_chat_wire_body(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
            false,
        )
        .err()
        .expect("missing signature must fail closed before transport");
        assert!(
            error.to_string().contains("thought signature"),
            "error must name the missing signature: {error}"
        );
    }

    #[test]
    fn google_missing_signature_is_a_warning_not_an_error_for_flash_lite() {
        // 2.5 Flash-Lite ships thinking off; Google may legitimately omit
        // signatures there, so replay proceeds.
        let mut request = google_request_with_signed_tool(None);
        request.model = "gemini-2.5-flash-lite".to_string();
        build_chat_wire_body(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
            false,
        )
        .expect("flash-lite replay must not require a signature");
    }

    #[test]
    fn google_image_variants_stay_fail_closed_on_missing_signatures() {
        // The Gemini API — this route's product — keeps image
        // generation/editing under strict thought-signature validation,
        // like function calling. Vertex's page relaxes Gemini 3 Pro
        // Image, but that relaxation governs Vertex's endpoint family,
        // not generativelanguage.googleapis.com, so the image variants
        // must fail closed exactly like the text models. Re-checked
        // 2026-10-12.
        for model in [
            "gemini-3-pro-image",
            "gemini-3-pro-image-preview",
            "gemini-3.1-flash-image",
            "gemini-3.1-flash-lite-image",
        ] {
            let mut request = google_request_with_signed_tool(None);
            request.model = model.to_string();
            let error = build_chat_wire_body(
                &request,
                ApiProvider::Google,
                DEFAULT_GOOGLE_BASE_URL,
                false,
            )
            .err()
            .unwrap_or_else(|| panic!("{model} must still require a signature"));
            assert!(
                error.to_string().contains("thought signature"),
                "{model} error must name the missing signature: {error}"
            );
        }
    }

    #[test]
    fn non_google_routes_never_see_google_extra_content() {
        let request = google_request_with_signed_tool(Some("SIG-abc123"));
        let messages = build_chat_messages_for_request_and_provider_and_route(
            &request,
            ApiProvider::Openai,
            DEFAULT_OPENAI_BASE_URL,
        );
        for message in &messages {
            if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
                for call in tool_calls {
                    assert!(
                        call.get("extra_content").is_none(),
                        "Google-only fields must not leak to other providers"
                    );
                }
            }
        }
    }

    #[test]
    fn google_neighbor_base_url_does_not_get_google_dialect() {
        // A Google provider row pointed at some other gateway must not
        // carry signatures or fail closed: the dialect binds to the exact
        // official route, not to provider identity alone.
        let request = google_request_with_signed_tool(None);
        build_chat_wire_body(
            &request,
            ApiProvider::Google,
            "https://gateway.example.com/v1",
            false,
        )
        .expect("non-official Google base URL must not require signatures");
        let messages = build_chat_messages_for_request_and_provider_and_route(
            &google_request_with_signed_tool(Some("SIG")),
            ApiProvider::Google,
            "https://gateway.example.com/v1",
        );
        assert!(
            messages
                .iter()
                .all(|m| m.pointer("/tool_calls/0/extra_content").is_none()),
            "signatures must not be sent to a non-Google endpoint"
        );
    }

    #[test]
    fn google_thinking_level_maps_effort_onto_documented_body_field() {
        let mut request = google_request_with_signed_tool(Some("SIG"));
        request.reasoning_effort = Some("high".to_string());
        let body = build_chat_wire_body(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
            false,
        )
        .expect("valid google body");
        assert_eq!(
            body.body
                .pointer("/google/thinking_config/thinking_level")
                .and_then(serde_json::Value::as_str),
            Some("high")
        );

        let mut low = google_request_with_signed_tool(Some("SIG"));
        low.reasoning_effort = Some("low".to_string());
        let body = build_chat_wire_body(&low, ApiProvider::Google, DEFAULT_GOOGLE_BASE_URL, false)
            .expect("valid google body");
        assert_eq!(
            body.body
                .pointer("/google/thinking_config/thinking_level")
                .and_then(serde_json::Value::as_str),
            Some("low")
        );
    }

    #[test]
    fn google_parallel_calls_require_only_the_first_signature() {
        // Gemini 3 signs only the first function-call part of a step, so a
        // valid parallel-call turn must not be blocked for missing
        // signatures on calls 2..n.
        let request = MessageRequest {
            model: "gemini-3.1-pro-preview".to_string(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "Read both.".to_string(),
                        cache_control: None,
                    }],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::ToolUse {
                            id: "call-g-1".to_string(),
                            name: "read".to_string(),
                            input: json!({"path": "a.toml"}),
                            caller: None,
                            thought_signature: Some("SIG-first".to_string()),
                        },
                        ContentBlock::ToolUse {
                            id: "call-g-2".to_string(),
                            name: "read".to_string(),
                            input: json!({"path": "b.toml"}),
                            caller: None,
                            thought_signature: None,
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![
                        ContentBlock::ToolResult {
                            tool_use_id: "call-g-1".to_string(),
                            content: "a".to_string(),
                            is_error: None,
                            content_blocks: None,
                        },
                        ContentBlock::ToolResult {
                            tool_use_id: "call-g-2".to_string(),
                            content: "b".to_string(),
                            is_error: None,
                            content_blocks: None,
                        },
                    ],
                },
            ],
            max_tokens: 64,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: Some("high".to_string()),
            stream: None,
            temperature: None,
            top_p: None,
        };

        let body = build_chat_wire_body(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
            false,
        )
        .expect("parallel calls with only the first signed must pass validation");
        let assistant = body.body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|m| m.get("role") == Some(&json!("assistant")))
            .expect("assistant message");
        let calls = assistant["tool_calls"].as_array().expect("tool calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0]
                .pointer("/extra_content/google/thought_signature")
                .and_then(Value::as_str),
            Some("SIG-first")
        );
        assert!(
            calls[1].get("extra_content").is_none(),
            "unsigned parallel call must not gain invented metadata: {calls:?}"
        );
    }

    #[test]
    fn google_legacy_empty_signature_is_treated_as_missing() {
        // Capture has filtered empty-string signatures since the
        // preserved-thinking series, but sessions saved by older builds can
        // still carry `Some("")` on the first call of the current turn.
        // Validation must treat that as missing so the turn fails with the
        // actionable diagnostic instead of at Google with a raw 400.
        let request = MessageRequest {
            model: "gemini-3.1-pro-preview".to_string(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "Read it.".to_string(),
                        cache_control: None,
                    }],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call-g-empty".to_string(),
                        name: "read".to_string(),
                        input: json!({"path": "a.toml"}),
                        caller: None,
                        thought_signature: Some(String::new()),
                    }],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-g-empty".to_string(),
                        content: "a".to_string(),
                        is_error: None,
                        content_blocks: None,
                    }],
                },
            ],
            max_tokens: 64,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: Some("high".to_string()),
            stream: None,
            temperature: None,
            top_p: None,
        };

        let error = match build_chat_wire_body(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
            false,
        ) {
            Ok(body) => panic!(
                "an empty-string signature is no signature; body built: {}",
                body.body
            ),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("call-g-empty"),
            "the diagnostic must name the unsigned call: {error}"
        );
    }

    #[test]
    fn google_older_turns_without_signatures_are_not_validated() {
        // Google enforces signatures only on the current turn; a session
        // that predates signature capture (or lost them to compaction) must
        // not be bricked for old turns once the fresh turn is signed.
        let request = MessageRequest {
            model: "gemini-3.1-pro-preview".to_string(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "first request".to_string(),
                        cache_control: None,
                    }],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call-g-old".to_string(),
                        name: "read".to_string(),
                        input: json!({}),
                        caller: None,
                        thought_signature: None,
                    }],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-g-old".to_string(),
                        content: "old output".to_string(),
                        is_error: None,
                        content_blocks: None,
                    }],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "next request".to_string(),
                        cache_control: None,
                    }],
                },
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call-g-new".to_string(),
                        name: "read".to_string(),
                        input: json!({}),
                        caller: None,
                        thought_signature: Some("SIG-new".to_string()),
                    }],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-g-new".to_string(),
                        content: "new output".to_string(),
                        is_error: None,
                        content_blocks: None,
                    }],
                },
            ],
            max_tokens: 64,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: Some("high".to_string()),
            stream: None,
            temperature: None,
            top_p: None,
        };

        build_chat_wire_body(
            &request,
            ApiProvider::Google,
            DEFAULT_GOOGLE_BASE_URL,
            false,
        )
        .expect("signed current turn must pass even with unsigned older turns");
    }

    #[test]
    fn google_signature_captured_from_non_streaming_tool_call() {
        let payload = json!({
            "id": "resp-1",
            "model": "gemini-3.1-pro-preview",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call-g-9",
                        "type": "function",
                        "function": {
                            "name": "read",
                            "arguments": "{\"path\":\"x\"}"
                        },
                        "extra_content": {
                            "google": { "thought_signature": "SIG-stream" }
                        }
                    }]
                }
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        });
        let response = parse_chat_message(&payload).expect("parses");
        let signature = response.content.iter().find_map(|block| match block {
            ContentBlock::ToolUse {
                thought_signature, ..
            } => thought_signature.clone(),
            _ => None,
        });
        assert_eq!(signature.as_deref(), Some("SIG-stream"));
    }

    #[test]
    fn google_signature_captured_from_streaming_first_chunk() {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-g-7",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{}" },
                        "extra_content": {
                            "google": { "thought_signature": "SIG-delta" }
                        }
                    }]
                }
            }]
        });
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_buffers = std::collections::HashMap::new();
        let mut inline_tags = InlineReasoningTagState::default();
        let events = parse_sse_chunk_with_reasoning_style(
            &chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            ReasoningStreamStyle::None,
        );
        let signature = events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockStart {
                content_block:
                    ContentBlockStart::ToolUse {
                        thought_signature, ..
                    },
                ..
            } => thought_signature.clone(),
            _ => None,
        });
        assert_eq!(signature.as_deref(), Some("SIG-delta"));
    }

    #[test]
    fn google_signature_captured_from_continuation_chunk() {
        // Some gateways split the signed chunk from the one that opens the
        // tool call; the signature must attach to the already-started block
        // instead of being dropped with the rest of the non-start fields.
        let opening_chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-g-8",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{" }
                    }]
                }
            }]
        });
        let continuation_chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "}" },
                        "extra_content": {
                            "google": { "thought_signature": "SIG-late" }
                        }
                    }]
                }
            }]
        });
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_buffers = std::collections::HashMap::new();
        let mut inline_tags = InlineReasoningTagState::default();
        let style = ReasoningStreamStyle::None;
        let _ = parse_sse_chunk_with_reasoning_style(
            &opening_chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            style,
        );
        let events = parse_sse_chunk_with_reasoning_style(
            &continuation_chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            style,
        );
        let signature = events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockDelta {
                delta: Delta::ToolThoughtSignatureDelta { signature },
                ..
            } => Some(signature.clone()),
            _ => None,
        });
        assert_eq!(
            signature.as_deref(),
            Some("SIG-late"),
            "continuation-chunk signature must be captured: {events:?}"
        );
    }

    #[test]
    fn google_chunk_level_extra_content_signature_is_captured() {
        // The official compat route sometimes signs the chunk itself
        // (`delta.extra_content`) rather than the tool_calls entry; that form
        // must reach the tool call too, or the current-turn validator would
        // fail a turn Google actually signed.
        let opening_chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "extra_content": {
                        "google": { "thought_signature": "SIG-chunk-level" }
                    },
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-g-9",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{}" }
                    }]
                }
            }]
        });
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_buffers = std::collections::HashMap::new();
        let mut inline_tags = InlineReasoningTagState::default();
        let events = parse_sse_chunk_with_reasoning_style(
            &opening_chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            ReasoningStreamStyle::None,
        );
        let signature = events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockStart {
                content_block:
                    ContentBlockStart::ToolUse {
                        thought_signature, ..
                    },
                ..
            } => thought_signature.clone(),
            _ => None,
        });
        assert_eq!(
            signature.as_deref(),
            Some("SIG-chunk-level"),
            "chunk-level extra_content signature must be captured: {events:?}"
        );
    }

    #[test]
    fn google_empty_signature_on_the_opening_chunk_never_blocks_the_real_one() {
        // A gateway that emits `"thought_signature": ""` on the chunk
        // opening the tool call must not win the engine's first-capture-wins
        // race: storing Some("") would drop the real signature arriving on
        // the continuation chunk and replay an empty string instead.
        let opening_chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-g-10",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{" },
                        "extra_content": {
                            "google": { "thought_signature": "" }
                        }
                    }]
                }
            }]
        });
        let continuation_chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": "}" },
                        "extra_content": {
                            "google": { "thought_signature": "SIG-real" }
                        }
                    }]
                }
            }]
        });
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_buffers = std::collections::HashMap::new();
        let mut inline_tags = InlineReasoningTagState::default();
        let style = ReasoningStreamStyle::None;
        let opening_events = parse_sse_chunk_with_reasoning_style(
            &opening_chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            style,
        );
        let opening_signature = opening_events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockStart {
                content_block:
                    ContentBlockStart::ToolUse {
                        thought_signature, ..
                    },
                ..
            } => thought_signature.clone(),
            _ => None,
        });
        assert_eq!(
            opening_signature.as_deref(),
            None,
            "an empty opening signature must be stored as absent: {opening_events:?}"
        );
        let continuation_events = parse_sse_chunk_with_reasoning_style(
            &continuation_chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            style,
        );
        let real_signature = continuation_events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockDelta {
                delta: Delta::ToolThoughtSignatureDelta { signature },
                ..
            } => Some(signature.clone()),
            _ => None,
        });
        assert_eq!(
            real_signature.as_deref(),
            Some("SIG-real"),
            "the real continuation signature must still attach: {continuation_events:?}"
        );
    }

    #[test]
    fn google_nonstream_empty_signature_stays_absent() {
        // Non-stream mirror of the empty-signature rule: `""` is no
        // signature, so the ToolUse block must carry None rather than an
        // empty string that would replay as `thought_signature: ""`.
        let payload = json!({
            "id": "chatcmpl-g-empty",
            "model": "gemini-3.1-pro-preview",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call-g-11",
                    "type": "function",
                    "function": { "name": "read", "arguments": "{}" },
                    "extra_content": {
                        "google": { "thought_signature": "" }
                    }
                }]}
            }]
        });
        let message =
            parse_chat_message_for_route(&payload, ApiProvider::Google, DEFAULT_GOOGLE_BASE_URL)
                .expect("Google payload parses");
        let signature = message.content.iter().find_map(|block| match block {
            ContentBlock::ToolUse {
                thought_signature, ..
            } => thought_signature.clone(),
            _ => None,
        });
        assert_eq!(
            signature.as_deref(),
            None,
            "an empty non-stream signature must stay absent: {:?}",
            message.content
        );
    }

    #[test]
    fn google_route_defaults_to_separate_field_stream_style_and_config_still_wins() {
        // Stream parity with the non-streaming decoder: on the exact official
        // route, `delta.reasoning_content` is a Thinking block, not answer
        // text. An explicit reasoning_stream_style must still override it,
        // and unknown gateways keep the render-as-text fallback.
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Google,
                DEFAULT_GOOGLE_BASE_URL,
                "gemini-3.1-pro-preview",
                None,
            ),
            ReasoningStreamStyle::SeparateField,
            "exact Google route must default to SeparateField"
        );
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Google,
                DEFAULT_GOOGLE_BASE_URL,
                "gemini-3.1-pro-preview",
                Some("none"),
            ),
            ReasoningStreamStyle::None,
            "explicit configuration must override the Google default"
        );
        assert_eq!(
            reasoning_stream_style_for_route(
                ApiProvider::Google,
                "https://gateway.example.com/v1",
                "gemini-3.1-pro-preview",
                None,
            ),
            ReasoningStreamStyle::None,
            "unknown gateways keep the generic fallback"
        );
    }

    #[test]
    fn google_stream_reasoning_content_becomes_thinking_not_answer_text() {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "reasoning_content": "weighing the two files",
                    "content": "The answer is"
                }
            }]
        });
        let mut content_index = 0u32;
        let mut text_started = false;
        let mut thinking_started = false;
        let mut tool_indices = std::collections::HashMap::new();
        let mut reasoning_buffers = std::collections::HashMap::new();
        let mut inline_tags = InlineReasoningTagState::default();
        let events = parse_sse_chunk_with_reasoning_style(
            &chunk,
            &mut content_index,
            &mut text_started,
            &mut thinking_started,
            &mut tool_indices,
            &mut reasoning_buffers,
            &mut ReasoningDetailsBuffer::default(),
            false,
            &mut inline_tags,
            reasoning_stream_style_for_route(
                ApiProvider::Google,
                DEFAULT_GOOGLE_BASE_URL,
                "gemini-3.1-pro-preview",
                None,
            ),
        );
        let thinking = events.iter().any(|event| {
            matches!(
                event,
                StreamEvent::ContentBlockDelta {
                    delta: Delta::ThinkingDelta { .. },
                    ..
                }
            )
        });
        let leaked_to_text = events.iter().any(|event| {
            matches!(
                event,
                StreamEvent::ContentBlockDelta {
                    delta: Delta::TextDelta { text },
                    ..
                } if text.contains("weighing the two files")
            )
        });
        assert!(thinking, "reasoning_content must stream as thinking");
        assert!(
            !leaked_to_text,
            "reasoning_content must not leak into answer text: {events:?}"
        );
    }
}

#[cfg(test)]
mod moonshot_mint_report_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mint_and_dedupe_drops_report_registry_spellings() {
        // The drop reports document registry spellings, but the function
        // names at report time are codec-encoded spellings ("." became
        // "-x00002E-"), so the encoded name must decode before reporting —
        // the user whose MCP tool was dropped sees their tool's name
        // (round-15 review).
        // Fixtures carry the codec-encoded spellings the caller builds
        // before this pass ("." encodes to "-x00002E-").
        let mut chat_tools = vec![
            json!({
                "type": "function",
                "function": {"name": "_3d-x00002E-render", "parameters": {"type": "object", "properties": {}}}
            }),
            json!({
                "type": "function",
                "function": {"name": "3d-x00002E-render", "parameters": {"type": "object", "properties": {}}}
            }),
        ];
        let (dropped, _minted) = prefix_digit_led_tool_names_for_moonshot(&mut chat_tools);
        assert_eq!(
            dropped,
            vec!["3d.render".to_string()],
            "the mint-collision drop must report the registry spelling, not \
             the encoded wire spelling"
        );
        assert_eq!(chat_tools.len(), 1, "the colliding sibling is dropped");
    }

    #[test]
    fn response_tool_owners_backstop_bails_are_load_bearing() {
        // The builder dedupes/validates upstream, so every test hits this
        // function only through `.expect(...)` on builder output — deleting
        // one of the three whole-request bails would stay green. Drive each
        // bail directly through a hand-built body (round-16 review).
        let mint_owners = std::collections::HashMap::new();
        let err = moonshot_response_tool_owners(
            &json!({"tools": [{"type": "function", "function": {"name": "ok_tool"}}]}),
            &mint_owners,
        );
        assert!(
            err.is_ok(),
            "a healthy body stays a backstop-free control: {err:?}"
        );

        let missing_name =
            moonshot_response_tool_owners(&json!({"tools": [{"type": "function"}]}), &mint_owners)
                .expect_err("a missing final wire name must bail");
        assert!(
            missing_name
                .to_string()
                .contains("missing its final wire name"),
            "{missing_name}"
        );

        let bad_pattern = moonshot_response_tool_owners(
            &json!({"tools": [{"type": "function", "function": {"name": "-leading-hyphen"}}]}),
            &mint_owners,
        )
        .expect_err("a wire-pattern violation must bail");
        assert!(
            bad_pattern
                .to_string()
                .contains("violates the documented pattern"),
            "{bad_pattern}"
        );

        let collision = moonshot_response_tool_owners(
            &json!({"tools": [
                {"type": "function", "function": {"name": "shared_tool"}},
                {"type": "function", "function": {"name": "shared_tool"}}
            ]}),
            &mint_owners,
        )
        .expect_err("a duplicate decoded identity must bail");
        assert!(
            collision
                .to_string()
                .contains("collision on decoded tool identity"),
            "{collision}"
        );
    }

    #[test]
    fn duplicate_drops_report_the_decoded_identity_without_redecoding_it() {
        // A plain registry spelling like `get--latest` is simultaneously the
        // canonical encoding of `get-latest`. The duplicate-drop fallback
        // branch starts from the already-decoded identity; a second decode
        // pass there transmutes the report onto a different tool (round-16
        // review).
        let mut chat_tools = vec![
            json!({
                "type": "function",
                "function": {"name": "get----latest", "parameters": {"type": "object", "properties": {}}}
            }),
            json!({
                "type": "function",
                "function": {"name": "get----latest", "parameters": {"type": "object", "properties": {}}}
            }),
        ];
        let minted_names = std::collections::HashMap::new();
        let dropped = drop_duplicate_moonshot_decoded_identities(&mut chat_tools, &minted_names);
        assert_eq!(
            dropped,
            vec!["get--latest".to_string()],
            "the decoded identity reports verbatim; `get-latest` would be a \
             second decode of the same spelling"
        );
        assert_eq!(chat_tools.len(), 1, "the duplicate sibling is dropped");
    }
}
/// Wire-level pins for the Chat Completions TERMINAL streaming path.
///
/// `handle_chat_completion_stream` needs a live `reqwest::Response`, so the
/// terminal-handling tail — the post-loop tool drain, the
/// `saw_done || saw_finish_reason` terminal-proof guard, and the terminal
/// `content_index` advance — had no coverage at all: the chunk-level decoder
/// tests in `chat/tests/stream_decoder.rs` stop before the post-loop block
/// (their module doc says the full path "needs a live reqwest::Response so it
/// isn't unit-testable without a mock HTTP harness"). The Responses twin pins
/// the same class of terminal behaviour against wiremock; these drive the real
/// Chat stream through the same harness so the shared tail is no longer
/// unpinned.
#[cfg(test)]
mod chat_terminal_stream_tests {
    use super::*;

    use futures_util::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn minimal_chat_request() -> crate::models::MessageRequest {
        crate::models::MessageRequest {
            model: "vendor-model".to_string(),
            messages: vec![crate::models::Message {
                role: crate::models::Role::User,
                content: vec![crate::models::ContentBlock::Text {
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

    /// Drive one canned SSE body through the production
    /// `handle_chat_completion_stream` and collect every event plus every
    /// error string. Mirrors the Responses twin's mock-server harness: a
    /// one-table Custom config with no `wire` (the legacy Chat default)
    /// pointed at the mock's `/v1`.
    async fn drive_chat_stream(sse_body: &str) -> (Vec<StreamEvent>, Vec<String>) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string(sse_body.to_string()),
            )
            .mount(&server)
            .await;

        let client = {
            let _env_lock = crate::test_support::lock_test_env();
            let config = crate::test_support::custom_named_table_config(
                "pinvou_chat_terminal_table",
                None,
                &format!("{}/v1", server.uri()),
                "custom-chat-key",
                "vendor-model",
            );
            DeepSeekClient::new(&config).expect("Custom chat client should resolve")
        };

        let mut stream = client
            .handle_chat_completion_stream(
                client
                    .prepare_outbound_request(minimal_chat_request(), true)
                    .expect("chat request prepares"),
            )
            .await
            .expect("chat stream opens");

        let mut events = Vec::new();
        let mut errors = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                match event {
                    Ok(event) => events.push(event),
                    Err(error) => {
                        errors.push(format!("{error:#}"));
                        break;
                    }
                }
            }
        })
        .await
        .expect("chat stream terminates");

        (events, errors)
    }

    fn tool_block_start_index(events: &[StreamEvent]) -> Option<u32> {
        events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockStart {
                index,
                content_block: ContentBlockStart::ToolUse { name, .. },
            } => {
                assert_eq!(name, "read", "tool block keeps its decoded name");
                Some(*index)
            }
            _ => None,
        })
    }

    fn closed_indices(events: &[StreamEvent]) -> Vec<u32> {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockStop { index } => Some(*index),
                _ => None,
            })
            .collect()
    }

    /// A tool call whose stream terminates on the bare `[DONE]` sentinel has
    /// no `finish_reason` for the parser to drain `tool_indices` with, so the
    /// post-loop drain is the only thing that closes the block. Inverting the
    /// `saw_done || saw_finish_reason` guard leaves the block open and turns
    /// the terminal `MessageStop` into a premature-EOF error, so this pins
    /// both head-only behaviours at once.
    #[tokio::test]
    async fn chat_stream_post_loop_drain_closes_open_tool_blocks_on_done() {
        let (events, errors) = drive_chat_stream(concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
            "\"type\":\"function\",\"function\":{\"name\":\"read\",",
            "\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;

        assert!(
            errors.is_empty(),
            "a [DONE]-terminated stream must not surface an error: {errors:?}"
        );
        let tool_index = tool_block_start_index(&events).expect("the tool block starts");
        assert!(
            closed_indices(&events).contains(&tool_index),
            "the post-loop drain must close the still-open tool block: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::MessageStop)),
            "the [DONE] sentinel is terminal proof and must complete the turn: {events:?}"
        );
    }

    /// The mirrored terminal arm: a stream that ends on a `finish_reason`
    /// with no `[DONE]` is equally terminal proof. Inverting the guard makes
    /// this stream report a premature close instead of `MessageStop`.
    #[tokio::test]
    async fn chat_stream_finish_reason_without_done_still_completes() {
        let (events, errors) = drive_chat_stream(concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
            "\"type\":\"function\",\"function\":{\"name\":\"read\",",
            "\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ))
        .await;

        assert!(
            errors.is_empty(),
            "a finish_reason-terminated stream must not surface an error: {errors:?}"
        );
        let tool_index = tool_block_start_index(&events).expect("the tool block starts");
        assert!(
            closed_indices(&events).contains(&tool_index),
            "the terminal finish_reason handler must close the tool block: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::MessageDelta { delta, .. }
                    if delta.stop_reason.as_deref() == Some("tool_calls")
            )),
            "the terminal stop reason must reach the engine: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::MessageStop)),
            "a finish_reason is terminal proof on its own: {events:?}"
        );
    }

    /// The terminal `finish_reason` close advances `content_index`, so a
    /// contract-violating delta that arrives AFTER the terminal frame opens a
    /// fresh block instead of reopening the just-closed cell's index. Without
    /// the advance the late text reuses index 0 and collides with the block
    /// the terminal handler already closed.
    #[tokio::test]
    async fn chat_stream_terminal_close_advances_content_index_for_a_late_delta() {
        let (events, errors) = drive_chat_stream(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\n",
        ))
        .await;

        assert!(
            errors.is_empty(),
            "the stream carries terminal proof and must not surface an error: {errors:?}"
        );
        let text_starts: Vec<u32> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockStart {
                    index,
                    content_block: ContentBlockStart::Text { .. },
                } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(
            text_starts,
            vec![0, 1],
            "the post-terminal text block must open at a NEW index, not reopen the \
             closed cell: {events:?}"
        );
        assert!(
            closed_indices(&events).contains(&0),
            "the terminal handler must still close the first text block: {events:?}"
        );
    }
}
