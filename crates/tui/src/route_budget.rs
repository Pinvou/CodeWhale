use codewhale_config::route::RouteLimits;

use crate::config::{ApiProvider, provider_capability};
use crate::context_budget::ContextBudget;
use crate::models::{DEFAULT_COMPACTION_TOKEN_THRESHOLD, context_window_for_model};

/// Safe ordinary API request cap across provider routes.
const API_MAX_OUTPUT_TOKENS: u32 = 65_536;

/// Preserve only route limits that came from a concrete offering.
#[must_use]
pub(crate) fn known_route_limits(limits: RouteLimits) -> Option<RouteLimits> {
    limits.has_known_limit().then_some(limits)
}

/// Context window for a resolved runtime route.
///
/// Route/offering facts win when known; otherwise this falls back to the
/// existing provider+model capability matrix so startup and custom/local
/// routes keep their previous conservative behavior.
#[must_use]
pub(crate) fn route_context_window_tokens(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
) -> u32 {
    route_limits
        .and_then(|limits| limits.context_tokens)
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)
        .unwrap_or_else(|| provider_capability(provider, model).context_window)
}

/// Share of the route's context window (in estimated characters) one tool
/// result may occupy inline.
const TOOL_OUTPUT_INLINE_WINDOW_PERCENT: u64 = 3;
/// Inline ceiling for one tool result when the route is unknown, and the cap
/// for every route unless the operator opted into a larger budget.
const TOOL_OUTPUT_INLINE_MAX_CHARS: usize = 100_000;
/// Hard ceiling on an operator-raised inline tool-result budget (#5367).
const TOOL_OUTPUT_INLINE_OPT_IN_MAX_CHARS: usize = 2 * 1024 * 1024;

/// The one budget for how much of a tool result the model sees inline (#6508).
///
/// Every tool result is measured against this number: 3% of the route's
/// context window (at about 4 characters per token), capped at 100,000
/// characters, or the full cap when the window is unknown.
/// The historical `tool_result_max_bytes` workshop key raises this character
/// budget, up to 2,097,152 Unicode scalar values, not a UTF-8 byte ceiling.
/// Byte-based tool/read limits retain their own semantics. A compatibility
/// migration of the historical key is tracked separately in Pinvou #770.
/// Anything past it is cut only after the raw output has been saved as a
/// session artifact that `retrieve_tool_result` can read back.
#[must_use]
pub(crate) fn route_inline_char_budget(window_tokens: Option<u32>) -> usize {
    route_inline_char_budget_with_raise(
        window_tokens,
        crate::tools::large_output_router::WorkshopConfig::active_tool_result_max_bytes(),
    )
}

#[must_use]
fn route_inline_char_budget_with_raise(window_tokens: Option<u32>, raise: Option<usize>) -> usize {
    let base = window_tokens
        .filter(|tokens| *tokens > 0)
        .map(|tokens| {
            let chars = u64::from(tokens)
                .saturating_mul(4)
                .saturating_mul(TOOL_OUTPUT_INLINE_WINDOW_PERCENT)
                / 100;
            usize::try_from(chars).unwrap_or(TOOL_OUTPUT_INLINE_MAX_CHARS)
        })
        .unwrap_or(TOOL_OUTPUT_INLINE_MAX_CHARS)
        .clamp(1, TOOL_OUTPUT_INLINE_MAX_CHARS);
    match raise {
        Some(chars) if chars > base => chars.min(TOOL_OUTPUT_INLINE_OPT_IN_MAX_CHARS),
        _ => base,
    }
}

/// [`route_inline_char_budget`] for a resolved provider/model route.
#[must_use]
pub(crate) fn route_inline_char_budget_for_route(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
) -> usize {
    route_inline_char_budget(Some(route_context_window_tokens(
        provider,
        model,
        route_limits,
    )))
}

/// Provider/offering output cap, when the resolved route reports one.
#[must_use]
pub(crate) fn route_output_limit_tokens(route_limits: Option<RouteLimits>) -> Option<u32> {
    route_limits
        .and_then(|limits| limits.output_tokens)
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)
}

/// Provider/offering input cap, when the resolved route reports one.
#[must_use]
pub(crate) fn route_input_limit_tokens(route_limits: Option<RouteLimits>) -> Option<u32> {
    route_limits
        .and_then(|limits| limits.input_tokens)
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)
}

/// Explicit operator request cap, when configured.
///
/// Keep this separate from catalogue/default resolution: a published maximum
/// is a ceiling, while these environment variables are an actual request from
/// the operator. Route/window validation still clamps the value before it is
/// sent.
#[must_use]
fn explicit_max_output_tokens_override() -> Option<u32> {
    match std::env::var("CODEWHALE_MAX_OUTPUT_TOKENS") {
        Ok(raw) if !raw.trim().is_empty() => {
            // A non-blank canonical value is authoritative. Invalid/zero
            // values deliberately fall back to the safe automatic default;
            // they must not silently activate a stale legacy setting.
            return raw.trim().parse::<u32>().ok().filter(|tokens| *tokens > 0);
        }
        Ok(_) | Err(_) => {}
    }
    std::env::var("DEEPSEEK_MAX_OUTPUT_TOKENS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|tokens| *tokens > 0)
}

/// Effective `max_tokens` for a model before provider/route caps are applied.
#[must_use]
pub(crate) fn effective_max_output_tokens(model: &str) -> u32 {
    if let Some(tokens) = explicit_max_output_tokens_override() {
        return tokens;
    }

    // A documented catalogue value is a capability ceiling, not necessarily a
    // sensible default request size. In particular, DeepSeek V4 advertises a
    // 384K maximum. Treating that maximum as the default made Codewhale ask a
    // 262K/327K self-hosted route for almost its whole context as output before
    // it had counted a single input token (#5516/#5518). Keep documented
    // ceilings through the normal compatibility intersection, but automatic
    // requests start at the ordinary 64K cap unless the operator explicitly
    // overrides it. A maximum describes what a provider may allow, not what
    // every response should reserve by default.
    //
    // Provenance for the ceiling (deepseek-v4-flash/pro: 384_000 output):
    // - models_dev.bundled.json documents limit.output = 384000.
    // - The DS4 provider contract corroborates 384K
    //   (crates/config/src/model_reference.rs pins max_output 384_000 / "384K").
    // - Official DeepSeek API docs confirm the model ids (deepseek-v4-flash ->
    //   V4-Flash-0731, deepseek-v4-pro -> V4-Pro-0813) but do not publish the
    //   output ceiling in a machine-readable form; that number remains a
    //   catalogue-sourced value to re-verify against official docs when they
    //   publish one (#5373).
    if let Some(documented) = crate::models::max_output_tokens_for_model(model) {
        return documented.min(API_MAX_OUTPUT_TOKENS);
    }

    let window = context_window_for_model(model).unwrap_or(128_000);
    (window / 2).min(API_MAX_OUTPUT_TOKENS)
}

/// Conservative request ceiling for a model the static catalogue does not
/// describe at all.
///
/// An absent compatibility cap is not evidence of a large ceiling. Remote
/// OpenAI-compatible routes serving an unrecognized wire alias frequently
/// publish a much lower `max_tokens` maximum and reject anything above it, so
/// an uncatalogued id keeps this floor rather than inheriting the full
/// [`API_MAX_OUTPUT_TOKENS`] request cap.
const UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS: u32 = 8_192;

/// Assumed output ceiling for an Anthropic-family model the catalogue does
/// not describe (#5440). The 64K Messages floor is real, but applying it to
/// an unknown model is an assumption about that model, not a documented
/// fact, so it clamps under an `unverified` label.
const ANTHROPIC_UNKNOWN_MAX_OUTPUT_TOKENS: u32 = 64_000;

/// Assumed output ceiling for the ChatGPT/Codex OAuth route, which publishes
/// no output ceiling of its own (#5440). Same clamp as the long-standing 4K
/// policy — relabeled, not revalued.
const CODEX_OAUTH_MAX_OUTPUT_TOKENS: u32 = 4_096;

/// Why a route's compatibility output ceiling has the value it does.
///
/// Carried so a clamp is always attributable: "unknown" is only allowed to
/// mean "no clamp" when a route *truthfully publishes no ceiling*, never when
/// the catalogue simply has no row for the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputCeilingSource {
    /// The static catalogue publishes an exact/conservative ceiling.
    Documented(u32),
    /// The route is known to publish no output maximum we can stand behind
    /// (Kimi Code membership ids, operator-owned self-hosted engines). Unknown
    /// stays unknown and nothing is clamped.
    RouteDeclaredUnknown,
    /// The catalogue has no row for this model. Fail closed to a conservative
    /// ceiling rather than treating absence as permission.
    Uncatalogued(u32),
    /// The route publishes no ceiling we can stand behind, but a defensible
    /// floor is still applied: an Anthropic-family model the catalogue does
    /// not describe (64K Messages floor) and the Codex OAuth route (4K
    /// policy). Clamping trades late provider failure for early truncation;
    /// lying about why is not part of that trade, so receipts and pickers
    /// must render this as an assumption, never as "documented" (#5440).
    Unverified(u32),
}

impl OutputCeilingSource {
    /// The ceiling to intersect a requested cap with, if any.
    #[must_use]
    pub(crate) const fn clamp_tokens(self) -> Option<u32> {
        match self {
            Self::Documented(tokens) | Self::Uncatalogued(tokens) | Self::Unverified(tokens) => {
                Some(tokens)
            }
            Self::RouteDeclaredUnknown => None,
        }
    }

    /// Stable provenance label, surfaced in exec stream metadata so a wrong
    /// ceiling is visible in a receipt rather than requiring packet capture.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Documented(_) => "documented",
            Self::Uncatalogued(_) => "uncatalogued",
            Self::RouteDeclaredUnknown => "route-declared",
            Self::Unverified(_) => "unverified",
        }
    }
}

/// Whether an absent compatibility ceiling is a *declared* unknown for this
/// route, rather than a gap in the catalogue.
///
/// Deliberately an allowlist. Everything not named here is uncatalogued and
/// gets the conservative ceiling.
#[must_use]
fn route_declares_unknown_output_ceiling(provider: ApiProvider, model: &str) -> bool {
    match provider {
        // Operator-owned engines: the local server, not this process, owns the
        // output ceiling, and it is routinely far above any catalogue row.
        ApiProvider::Ollama | ApiProvider::Sglang | ApiProvider::Vllm | ApiProvider::Tachyon => {
            true
        }
        // Kimi Code membership ids publish their limits in the membership
        // catalog rather than the static model catalogue.
        ApiProvider::Moonshot => crate::config::is_kimi_code_membership_model(model),
        _ => false,
    }
}

/// Resolve the compatibility output ceiling for a route, with its provenance.
#[must_use]
pub(crate) fn output_ceiling_source(provider: ApiProvider, model: &str) -> OutputCeilingSource {
    // #5440: two routes clamp to a number the route itself never documented.
    // The clamps stay (see `OutputCeilingSource::Unverified`); the labels must
    // not borrow the documented rung's authority.
    if provider == ApiProvider::OpenaiCodex {
        return OutputCeilingSource::Unverified(CODEX_OAUTH_MAX_OUTPUT_TOKENS);
    }
    // This arm is the Anthropic-family classifier, deliberately broader than
    // the config crate's `is_fixed_dual_wire_family`: both dialect identities
    // of the dual-wire families (plus Anthropic/Openmodel) share the
    // conservative output floor for models the static catalogue does not
    // describe, whatever the wire.
    if matches!(
        provider,
        ApiProvider::Anthropic
            | ApiProvider::Minimax
            | ApiProvider::MinimaxAnthropic
            | ApiProvider::Openmodel
            | ApiProvider::ModelstudioTokenPlan
            | ApiProvider::ModelstudioTokenPlanAnthropic
            | ApiProvider::ModelstudioCodingPlan
            | ApiProvider::ModelstudioCodingPlanAnthropic
    ) && crate::models::max_output_tokens_for_model(model).is_none()
    {
        return OutputCeilingSource::Unverified(ANTHROPIC_UNKNOWN_MAX_OUTPUT_TOKENS);
    }
    provider_capability(provider, model).max_output.map_or_else(
        || {
            if route_declares_unknown_output_ceiling(provider, model) {
                OutputCeilingSource::RouteDeclaredUnknown
            } else {
                OutputCeilingSource::Uncatalogued(UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS)
            }
        },
        OutputCeilingSource::Documented,
    )
}

/// Effective request output cap for a `(provider, base_url, requested model)`
/// route: normalize the requested id exactly as the transport does
/// (`wire_model_for_provider_route`), then apply
/// [`effective_max_output_tokens_for_route`]. The transport clamp
/// (`client.rs`) and the host-facing
/// `core::engine::route_effective_max_output_tokens` both delegate here, so
/// the normalize-then-intersect composition has a single shared copy and the
/// two callers cannot silently drift.
#[must_use]
pub(crate) fn route_effective_max_output_tokens(
    provider: ApiProvider,
    base_url: &str,
    requested_model: &str,
    route_limits: Option<RouteLimits>,
) -> u32 {
    let wire_model =
        crate::config::wire_model_for_provider_route(provider, base_url, requested_model);
    effective_max_output_tokens_for_route(provider, &wire_model, route_limits)
}

/// Effective request output cap for a fully resolved provider/model route.
#[must_use]
pub(crate) fn effective_max_output_tokens_for_route(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
) -> u32 {
    let window = route_context_window_tokens(provider, model, route_limits);
    let route_cap = route_output_limit_tokens(route_limits);
    // The promotion keys on the route-reported cap being exactly the
    // documented 1,048,576 K3/K3.1 maximum plus the `kimi-k3`/K3.1-family
    // spelling — deliberately with no provider/endpoint conjunct: fresh route
    // facts are authoritative, so an endpoint reporting the documented
    // maximum for a documented-family spelling is treated as the documented
    // surface. That concrete route fact provides stronger evidence than the
    // conservative static model rows. Automatic request sizing still goes
    // through effective_max_output_tokens.
    let compatibility_source = if route_cap == Some(crate::models::DIRECT_KIMI_K3_MAX_OUTPUT_TOKENS)
        && (model
            .trim()
            .eq_ignore_ascii_case(crate::config::MOONSHOT_KIMI_K3_MODEL)
            || crate::config::is_kimi_k31_model_spelling(model))
    {
        OutputCeilingSource::Documented(crate::models::DIRECT_KIMI_K3_MAX_OUTPUT_TOKENS)
    } else {
        output_ceiling_source(provider, model)
    };
    let compatibility_cap = compatibility_source.clamp_tokens();
    // With a known route window and no published output limit, reserve a
    // conservative part of that window. The model-only fallback reserved 64K even
    // for a configured 32K Ollama route, leaving just 1K for input (#5820).
    // Explicit requests and documented ceilings retain their existing rules.
    let requested_cap = if explicit_max_output_tokens_override().is_none()
        && crate::models::max_output_tokens_for_model(model).is_none()
        && route_cap.is_none()
        && matches!(
            compatibility_source,
            OutputCeilingSource::RouteDeclaredUnknown | OutputCeilingSource::Uncatalogued(_)
        )
        && route_limits
            .and_then(|limits| limits.context_tokens)
            .is_some_and(|tokens| (1..=u64::from(u32::MAX)).contains(&tokens))
    {
        (window / 4).clamp(1, UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS)
    } else {
        effective_max_output_tokens(model)
    };
    // Unknown means unknown only where a route *declares* it: membership ids
    // such as the `kimi-for-coding` family, and operator-owned self-hosted
    // engines. For those there is nothing to clamp against and the requested
    // cap stands. A model the catalogue simply has no row for is not the same
    // fact — absence is not permission, so it keeps a conservative ceiling
    // (see `output_ceiling_source`). A concrete route/offering maximum is the
    // missing evidence for that exact route and may replace only the generic
    // uncatalogued guess; known compatibility caps stay authoritative and are
    // still intersected with any route maximum.
    let cap = match (compatibility_source, route_cap) {
        // A concrete route/offering maximum is evidence about this exact
        // route. It therefore outranks the generic 8K guess that exists only
        // because the static catalogue has no row for the wire id. With no
        // route fact the conservative guess still applies, and the route fact
        // can never raise the caller's requested cap.
        (OutputCeilingSource::Uncatalogued(_), Some(route_cap)) => requested_cap.min(route_cap),
        _ => {
            let cap = compatibility_cap.map_or(requested_cap, |compat| requested_cap.min(compat));
            route_cap.map_or(cap, |route_cap| cap.min(route_cap))
        }
    };
    // Clamp against the effective route window even when it came from the
    // capability fallback rather than an explicit offering. This keeps a
    // suffix/config/catalog-derived small window from ever receiving a request
    // cap larger than the window itself.
    u32::try_from(ContextBudget::new(u64::from(window), 0, u64::from(cap)).output_cap_tokens)
        .unwrap_or(cap)
        .max(1)
}

/// Output reservation used by the internal input budget for a route.
#[must_use]
pub(crate) fn route_output_reservation(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
) -> u32 {
    // Use exactly the value that can reach the wire on every window size.
    // The previous split reserved 65K for a possible 325K wire request below
    // 500K, then jumped to an unrequested 262K reservation at 500K. Both
    // directions made preflight disagree with the actual request. Reasoning
    // effort is a request control, not separately metered non-wire output, so
    // it does not justify a second hidden context reservation.
    effective_max_output_tokens_for_route(provider, model, route_limits)
}

#[must_use]
pub(crate) fn route_context_budget(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
    input_tokens: usize,
) -> Option<ContextBudget> {
    let window = route_context_window_tokens(provider, model, route_limits);
    let output_cap = route_output_reservation(provider, model, route_limits);
    Some(ContextBudget::new_with_input_limit(
        u64::from(window),
        u64::try_from(input_tokens).ok()?,
        u64::from(output_cap),
        route_input_limit_tokens(route_limits).map(u64::from),
    ))
}

#[must_use]
pub(crate) fn compaction_threshold_for_route_at_percent(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
    percent: f64,
) -> usize {
    route_context_budget(provider, model, route_limits, 0)
        .and_then(|budget| {
            usize::try_from(budget.compaction_trigger_for_percent(percent.clamp(10.0, 100.0))).ok()
        })
        .unwrap_or(DEFAULT_COMPACTION_TOKEN_THRESHOLD)
}

#[must_use]
pub(crate) fn auto_compact_default_for_route(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
) -> bool {
    // Every resolved route has either concrete offering limits or a
    // conservative provider/model fallback. Large windows need continuity too;
    // their size is not a reason to disable compaction entirely.
    route_context_window_tokens(provider, model, route_limits) > 0
}

#[cfg(test)]
mod tests {
    /// The K3.1 family inherits the K3-series budget facts, but the two
    /// direct-platform spellings now carry the documented 1,048,576 output
    /// maximum while the plan-tier-dependent membership spellings keep the
    /// conservative 131,072 default. No spelling may fall to the uncatalogued
    /// 8,192 compat clamp, and automatic (no-override) sizing must stay at the
    /// ordinary 64K request cap for every spelling.
    #[test]
    fn kimi_k31_budget_facts_split_direct_maximum_from_membership_floor() {
        let _env_lock = crate::test_support::lock_test_env();
        let _removed = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        // The override resolver falls back to the legacy DeepSeek var; a
        // developer's exported DEEPSEEK_MAX_OUTPUT_TOKENS would clamp the
        // cap to 8,192 and fail the sibling-equality assert spuriously
        // (round-16 review).
        let _removed_legacy =
            crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        use super::{
            OutputCeilingSource, effective_max_output_tokens_for_route, output_ceiling_source,
            route_context_window_tokens,
        };
        use crate::config::ApiProvider;
        for model in ["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"] {
            assert_eq!(
                output_ceiling_source(ApiProvider::Moonshot, model),
                OutputCeilingSource::Documented(1_048_576),
                "{model} must carry the documented direct-platform output maximum"
            );
            let cap = effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None);
            assert_ne!(
                cap, 8_192,
                "{model} must not take the uncatalogued compat clamp"
            );
            assert_eq!(
                cap, 65_536,
                "{model}: automatic sizing stays the ordinary 64K request cap"
            );
        }
        for model in ["k3.1-pro", "k3.1-pro-highspeed"] {
            assert_eq!(
                output_ceiling_source(ApiProvider::Moonshot, model),
                OutputCeilingSource::Documented(131_072),
                "{model} must keep the conservative static output ceiling"
            );
            let cap = effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None);
            assert_ne!(
                cap, 8_192,
                "{model} must not take the uncatalogued compat clamp"
            );
            assert_eq!(
                cap, 65_536,
                "{model}: automatic sizing stays the ordinary 64K request cap"
            );
        }
        // Membership K3.1 and K3 rows still share the conservative
        // default-sized ceiling; the direct spellings no longer do, because
        // they carry the documented maximum rather than the K3 default.
        assert_eq!(
            output_ceiling_source(ApiProvider::Moonshot, "k3.1-pro"),
            output_ceiling_source(ApiProvider::Moonshot, "k3"),
            "membership rows must not promote K3.1 by spelling alone"
        );
        assert_ne!(
            output_ceiling_source(ApiProvider::Moonshot, "kimi-k3.1-pro"),
            output_ceiling_source(ApiProvider::Moonshot, "k3"),
            "direct K3.1 spellings carry the documented maximum, not the K3 default"
        );
        assert_eq!(
            effective_max_output_tokens_for_route(ApiProvider::Moonshot, "k3.1-pro", None),
            effective_max_output_tokens_for_route(ApiProvider::Moonshot, "k3", None),
            "automatic default sizing stays the ordinary 64K cap for both"
        );
        // Context facts transfer too: the direct series column documents 1M;
        // the membership spellings ride the plan-dependent safe baseline.
        assert_eq!(
            route_context_window_tokens(ApiProvider::Moonshot, "kimi-k3.1-pro", None),
            1_048_576
        );
        assert_eq!(
            route_context_window_tokens(ApiProvider::Moonshot, "k3.1-pro", None),
            262_144
        );
    }

    /// Case variants keep the same ceiling split as their lowercase form
    /// (review 5929534479). Under an explicit operator override
    /// (`CODEWHALE_MAX_OUTPUT_TOKENS=262144`) the direct-platform variants
    /// now reach the documented 1,048,576 maximum with no route facts — the
    /// override is no longer silently downgraded to 131,072 — while the
    /// plan-tier-dependent membership variants stay clamped to the
    /// conservative ceiling. The route-fact-keyed promotion
    /// (`route_cap == Some(1_048_576)`) still exists on top of this; this
    /// test pins the no-route-fact direction, whatever letter case the id
    /// uses.
    #[test]
    fn kimi_k31_variant_spellings_split_direct_maximum_from_membership_ceiling() {
        // #175's fail-closed direction is preserved where it still applies:
        // a membership variant (`K3.1-PRO-HIGHSPEED`) must not dodge the
        // conservative ceiling. The direct variant (`KIMI-K3.1-PRO`) is the
        // deliberate change: an explicit override is honored up to the
        // documented maximum instead of being downgraded.
        use super::{
            OutputCeilingSource, effective_max_output_tokens_for_route, output_ceiling_source,
        };
        use crate::config::ApiProvider;
        let _env_lock = crate::test_support::lock_test_env();
        let _override =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "262144");
        for model in ["kimi-k3.1-pro", "KIMI-K3.1-PRO"] {
            // Exact values, not just negatives: a mutation that clamped the
            // variants to some other number (8K, 200K, …) must fail here.
            assert_eq!(
                output_ceiling_source(ApiProvider::Moonshot, model),
                OutputCeilingSource::Documented(1_048_576),
                "{model} must carry the documented direct-platform maximum"
            );
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None),
                262_144,
                "{model} must honor the explicit override on a route with no output limit"
            );
        }
        for model in ["k3.1-pro-highspeed", "K3.1-PRO-HIGHSPEED"] {
            assert_eq!(
                output_ceiling_source(ApiProvider::Moonshot, model),
                OutputCeilingSource::Documented(131_072),
                "{model} must keep the family's conservative documented ceiling"
            );
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None),
                131_072,
                "{model} must clamp to the conservative ceiling on a route with no output limit"
            );
        }
        // Padding is a different story: the capability layer matches the
        // catalogue by lowercased id without trimming, so a padded spelling
        // is not catalogue-recognized at all and fails closed (stricter
        // than any ceiling). Pin that direction too.
        assert_eq!(
            effective_max_output_tokens_for_route(ApiProvider::Moonshot, " Kimi-K3.1-Pro ", None),
            8_192,
            "a padded spelling must fail closed, not inherit either ceiling"
        );
        // Neighboring families stay negative for the variant spellings too.
        assert_ne!(
            output_ceiling_source(ApiProvider::Moonshot, "KIMI-K3"),
            OutputCeilingSource::Documented(1_048_576)
        );
        assert_ne!(
            output_ceiling_source(ApiProvider::Moonshot, "KIMI-K2"),
            OutputCeilingSource::Documented(1_048_576)
        );
    }
    #[test]
    fn kimi_k3_family_explicit_override_survives_the_direct_route_maximum() {
        let _env_lock = crate::test_support::lock_test_env();
        let _removed_legacy =
            crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        // Static rows stay conservative, while exact direct-route facts carry
        // the documented 1M maximum. The resolved-route cap here plus the
        // prepared-request pin in the client tests cover the chain end to end.
        let _guard =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "1048576");
        let limits = RouteLimits {
            // Isolate the output-ceiling regression from the independent
            // context-window input/headroom reservation.
            context_tokens: Some(1_048_576 + 2_048),
            output_tokens: Some(1_048_576),
            ..RouteLimits::default()
        };
        for model in ["kimi-k3", "kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"] {
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, Some(limits)),
                1_048_576,
                "{model} must keep the explicit override up to the 1M direct-route maximum"
            );
        }
        for model in ["k3.1-pro", "k3.1-pro-highspeed"] {
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, Some(limits)),
                1_048_576,
                "{model} must keep the explicit override under the reported plan maximum"
            );
        }
        drop(_guard);
        let _removed = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        for model in ["kimi-k3", "kimi-k3.1-pro"] {
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, Some(limits)),
                65_536,
                "automatic {model} requests keep the ordinary 64K default sizing"
            );
        }
    }

    #[test]
    fn one_m_route_fact_does_not_promote_non_k3_spellings() {
        // The promotion is spelling-gated: a 1,048,576 route fact promotes
        // the K3 family only. Deleting the spelling disjunct let a plain K2
        // spelling inherit a 1M compatibility ceiling on a 1M-reporting
        // route while its static ceiling stays 32,768 — the negative
        // direction was unpinned until this test (round-17 review).
        let _env_lock = crate::test_support::lock_test_env();
        let _guard =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "1048576");
        let limits = RouteLimits {
            context_tokens: Some(1_048_576 + 2_048),
            output_tokens: Some(1_048_576),
            ..RouteLimits::default()
        };
        for model in ["kimi-k2.7-code", "kimi-k2.6", "kimi-k2.7-code-highspeed"] {
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, Some(limits)),
                32_768,
                "{model} keeps its static ceiling even when the route reports 1M"
            );
        }
    }

    #[test]
    fn kimi_k31_direct_override_survives_a_gateway_without_an_output_limit() {
        // A gateway (or an offline start) supplies no output limit, so there
        // are no route facts to promote anything. An explicit operator
        // override on a DIRECT K3.1 spelling must still be honored up to the
        // documented 1,048,576 maximum rather than silently downgraded to the
        // 131,072 vendor default. `kimi-k3` and the plan-tier-dependent
        // membership spellings keep the conservative ceiling, and fresh route
        // facts remain authoritative when they explicitly report a maximum.
        let _env_lock = crate::test_support::lock_test_env();
        let _removed_legacy =
            crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let _guard = crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "262144");
        let context_only = RouteLimits {
            context_tokens: Some(1_048_576),
            ..RouteLimits::default()
        };
        for model in ["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"] {
            // No route facts at all.
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None),
                262_144,
                "{model} on a route with no output fact must honor the explicit override"
            );
            // Route reports context but no output limit — same conclusion.
            assert_eq!(
                effective_max_output_tokens_for_route(
                    ApiProvider::Moonshot,
                    model,
                    Some(context_only)
                ),
                262_144,
                "{model} with a context-only route must honor the explicit override"
            );
        }
        for model in ["kimi-k3", "k3.1-pro", "k3.1-pro-highspeed"] {
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None),
                131_072,
                "{model} on a route with no output fact keeps the conservative ceiling"
            );
            assert_eq!(
                effective_max_output_tokens_for_route(
                    ApiProvider::Moonshot,
                    model,
                    Some(context_only)
                ),
                131_072,
                "{model} with a context-only route keeps the conservative ceiling"
            );
        }
        // A reported route output maximum restores the full override.
        let reported = RouteLimits {
            context_tokens: Some(1_048_576),
            output_tokens: Some(1_048_576),
            ..RouteLimits::default()
        };
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Moonshot,
                "kimi-k3.1-pro",
                Some(reported)
            ),
            262_144
        );
        // The documented maximum itself is reachable without an output fact
        // when the route window leaves room for the input floor + headroom.
        drop(_guard);
        let _max = crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "1048576");
        let roomy_context_only = RouteLimits {
            context_tokens: Some(1_048_576 + 2_048),
            ..RouteLimits::default()
        };
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Moonshot,
                "kimi-k3.1-pro",
                Some(roomy_context_only)
            ),
            1_048_576,
            "a context-only route must not cap the override below the documented maximum"
        );
        // With no route facts at all the 1M window only leaves room for the
        // 1,024 input floor plus 1,024 headroom — never a 131,072 downgrade.
        assert_eq!(
            effective_max_output_tokens_for_route(ApiProvider::Moonshot, "kimi-k3.1-pro", None),
            1_048_576 - 2_048,
            "offline, the override is limited only by the window's input floor and headroom"
        );
        drop(_max);
        let _removed = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        for model in ["kimi-k3.1-pro", "k3.1-pro"] {
            assert_eq!(
                effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None),
                65_536,
                "automatic {model} requests keep the ordinary 64K default sizing"
            );
        }
    }

    #[test]
    fn route_inline_char_budget_is_three_percent_of_the_window_capped() {
        use super::route_inline_char_budget_with_raise as budget;
        assert_eq!(budget(Some(128_000), None), 15_360);
        assert_eq!(budget(Some(10_000), None), 1_200);
        assert_eq!(budget(None, None), 100_000);
        assert_eq!(budget(Some(0), None), 100_000);
        assert_eq!(budget(Some(1_000_000), None), 100_000);
        // An operator opt-in raises the budget, never lowers it, and stops at 2 MiB.
        assert_eq!(budget(Some(128_000), Some(80_000)), 80_000);
        assert_eq!(budget(Some(128_000), Some(1_000)), 15_360);
        assert_eq!(
            budget(Some(128_000), Some(64 * 1024 * 1024)),
            2 * 1024 * 1024
        );
    }

    use super::*;

    #[test]
    fn provider_regression_5820_small_unknown_windows_keep_room_for_input() {
        let _lock = crate::test_support::lock_test_env();
        let _canonical = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _legacy = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let model = "qwen2.5:7b";
        assert!(crate::models::max_output_tokens_for_model(model).is_none());
        for provider in [
            ApiProvider::Ollama,
            ApiProvider::Sglang,
            ApiProvider::Vllm,
            ApiProvider::Custom,
        ] {
            for (window, expected_output) in [
                (16_384, 4_096),
                (32_768, 8_192),
                (65_536, 8_192),
                (262_144, 8_192),
            ] {
                let limits = Some(RouteLimits {
                    context_tokens: Some(window),
                    ..RouteLimits::default()
                });
                let wire_cap = effective_max_output_tokens_for_route(provider, model, limits);
                let budget = route_context_budget(provider, model, limits, 6_225).unwrap();
                assert_eq!(wire_cap, expected_output, "{provider:?}, window={window}");
                assert_eq!(budget.output_cap_tokens, u64::from(wire_cap));
                assert_eq!(
                    budget.input_budget_ceiling,
                    window - u64::from(wire_cap) - 1_024
                );
                assert!(
                    budget.input_tokens < budget.input_budget_ceiling,
                    "{budget:?}"
                );
                assert!(!budget.should_compact(), "{budget:?}");
            }
        }
        let _explicit =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "16384");
        let limits = RouteLimits {
            context_tokens: Some(32_768),
            ..RouteLimits::default()
        };
        assert_eq!(
            effective_max_output_tokens_for_route(ApiProvider::Ollama, model, Some(limits)),
            16_384
        );
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Ollama,
                model,
                Some(RouteLimits {
                    output_tokens: Some(4_096),
                    ..limits
                })
            ),
            4_096
        );
    }

    /// Absence of a catalogue row is not evidence of a large ceiling. An
    /// unrecognized wire alias on a remote OpenAI-compatible route keeps the
    /// conservative compatibility ceiling, with an attributable source.
    #[test]
    fn uncatalogued_remote_model_keeps_a_conservative_ceiling() {
        let source = output_ceiling_source(ApiProvider::Openai, "totally-unknown-alias-v9");
        assert_eq!(
            source,
            OutputCeilingSource::Uncatalogued(UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS)
        );
        assert_eq!(
            source.clamp_tokens(),
            Some(UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS)
        );
        assert!(
            effective_max_output_tokens_for_route(
                ApiProvider::Openai,
                "totally-unknown-alias-v9",
                None
            ) <= UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS
        );
    }

    /// #5460: absence is not permission, but a positive output maximum on the
    /// resolved route is permission for that exact route. The concrete fact
    /// replaces only the catalogue-absence guess; it never raises the caller's
    /// requested cap or a documented model ceiling.
    #[test]
    fn concrete_route_output_limit_outranks_uncatalogued_guess() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let model = "totally-unknown-alias-v9";

        assert_eq!(effective_max_output_tokens(model), 64_000);
        for provider in [ApiProvider::Openai, ApiProvider::Custom] {
            assert_eq!(
                output_ceiling_source(provider, model),
                OutputCeilingSource::Uncatalogued(UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS)
            );
            assert_eq!(
                effective_max_output_tokens_for_route(provider, model, None),
                UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS,
                "{provider:?}: no route fact must stay fail-closed"
            );
            for route_cap in [24_576, 64_000] {
                assert_eq!(
                    effective_max_output_tokens_for_route(
                        provider,
                        model,
                        Some(RouteLimits {
                            output_tokens: Some(route_cap),
                            ..RouteLimits::default()
                        }),
                    ),
                    u32::try_from(route_cap).unwrap(),
                    "{provider:?}: the exact route fact must replace the catalogue-absence guess"
                );
            }
            assert_eq!(
                effective_max_output_tokens_for_route(
                    provider,
                    model,
                    Some(RouteLimits {
                        output_tokens: Some(65_536),
                        ..RouteLimits::default()
                    }),
                ),
                64_000,
                "{provider:?}: a route fact must not raise the requested cap"
            );
        }

        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Moonshot,
                "kimi-k2.7-code",
                Some(RouteLimits {
                    output_tokens: Some(64_000),
                    ..RouteLimits::default()
                }),
            ),
            32_768,
            "a route fact must not raise a documented model ceiling"
        );
    }

    /// Routes that *declare* an unknown ceiling still avoid the clamp.
    #[test]
    fn route_declared_unknown_ceilings_are_not_clamped() {
        for (provider, model) in [
            (ApiProvider::Moonshot, "kimi-for-coding"),
            (ApiProvider::Moonshot, "kimi-for-coding-highspeed"),
            (ApiProvider::Ollama, "some-local-build"),
        ] {
            assert_eq!(
                output_ceiling_source(provider, model),
                OutputCeilingSource::RouteDeclaredUnknown,
                "{provider:?}/{model} must declare its unknown ceiling"
            );
            assert_eq!(output_ceiling_source(provider, model).clamp_tokens(), None);
        }
        // Bare `k3` is a membership id, but unlike the `kimi-for-coding`
        // family the K3 quickstart documents its output maximum, and the model
        // catalogue carries it. A documented ceiling is authoritative — the
        // membership allowlist only covers ids the catalogue has nothing to
        // say about, and must not turn a real fact back into an unknown.
        assert_eq!(
            output_ceiling_source(ApiProvider::Moonshot, "k3"),
            OutputCeilingSource::Documented(131_072)
        );
        assert_eq!(
            output_ceiling_source(ApiProvider::OllamaCloud, "some-cloud-build"),
            OutputCeilingSource::Uncatalogued(UNCATALOGUED_COMPAT_MAX_OUTPUT_TOKENS),
            "hosted Ollama Cloud must not inherit the local runtime's unbounded output semantics"
        );
    }

    /// #5440: an Anthropic-family model the catalogue does not describe keeps
    /// the 64K Messages floor as its clamp, but the floor is an assumption
    /// about that model — never a "documented" ceiling.
    #[test]
    fn anthropic_unknown_model_ceiling_is_an_unverified_assumed_floor() {
        let source = output_ceiling_source(ApiProvider::Anthropic, "claude-future-99");
        assert_eq!(source, OutputCeilingSource::Unverified(64_000));
        assert_eq!(source.as_str(), "unverified");
        assert_eq!(source.clamp_tokens(), Some(64_000));
        // Same honesty on the compatibility dialects of the same family.
        assert_eq!(
            output_ceiling_source(ApiProvider::MinimaxAnthropic, "claude-future-99"),
            OutputCeilingSource::Unverified(64_000)
        );
        assert_eq!(
            output_ceiling_source(ApiProvider::Openmodel, "claude-future-99"),
            OutputCeilingSource::Unverified(64_000)
        );
        // Fixed dual-wire family routes (both wires) use the same
        // Anthropic-family floor for catalogued-but-unlisted and unknown model
        // ids; only the payload mode follows the wire.
        for provider in [
            ApiProvider::Minimax,
            ApiProvider::ModelstudioTokenPlan,
            ApiProvider::ModelstudioTokenPlanAnthropic,
            ApiProvider::ModelstudioCodingPlan,
            ApiProvider::ModelstudioCodingPlanAnthropic,
        ] {
            assert_eq!(
                output_ceiling_source(provider, crate::config::MINIMAX_M2_7_HIGHSPEED_MODEL),
                OutputCeilingSource::Unverified(64_000),
                "{provider:?}"
            );
            assert_eq!(
                output_ceiling_source(provider, "vendor-unknown-model"),
                OutputCeilingSource::Unverified(64_000),
                "{provider:?}"
            );
        }
    }

    #[test]
    fn wire_selected_minimax_highspeed_keeps_the_anthropic_output_cap() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Minimax,
                crate::config::MINIMAX_M2_7_HIGHSPEED_MODEL,
                None,
            ),
            64_000,
            "wire-selected MiniMax highspeed must not clamp to the 8K uncatalogued cap"
        );
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::MinimaxAnthropic,
                crate::config::MINIMAX_M2_7_HIGHSPEED_MODEL,
                None,
            ),
            64_000,
            "legacy MinimaxAnthropic keeps the same floor"
        );
    }

    /// #5440: a model the catalogue does describe keeps its documented
    /// ceiling and its documented label — the unverified rung must not
    /// swallow real facts.
    #[test]
    fn anthropic_documented_model_ceiling_stays_documented() {
        let source = output_ceiling_source(ApiProvider::Anthropic, "claude-sonnet-4-6");
        assert_eq!(source, OutputCeilingSource::Documented(128_000));
        assert_eq!(source.as_str(), "documented");
        assert_eq!(source.clamp_tokens(), Some(128_000));
    }

    /// #5440: the Codex OAuth route clamps every response to 4K by policy,
    /// because the OAuth cache publishes no ceiling. The clamp stands; the
    /// receipt must call the number what it is.
    #[test]
    fn codex_oauth_ceiling_clamps_but_never_claims_documented() {
        let source = output_ceiling_source(ApiProvider::OpenaiCodex, "gpt-5.5");
        assert_eq!(source, OutputCeilingSource::Unverified(4_096));
        assert_eq!(source.as_str(), "unverified");
        assert_eq!(source.clamp_tokens(), Some(4_096));
        assert_eq!(
            effective_max_output_tokens_for_route(ApiProvider::OpenaiCodex, "gpt-5.5", None),
            4_096,
            "the honesty relabel must not revalue the long-standing clamp"
        );
    }

    #[test]
    fn codex_missing_route_metadata_uses_provider_context_floor() {
        assert_eq!(
            route_context_window_tokens(ApiProvider::OpenaiCodex, "gpt-5.5", None),
            128_000
        );
        // 80% of the 128K window (102_400) fits under the input ceiling.
        assert_eq!(
            compaction_threshold_for_route_at_percent(
                ApiProvider::OpenaiCodex,
                "gpt-5.5",
                None,
                80.0,
            ),
            102_400
        );
        assert!(auto_compact_default_for_route(
            ApiProvider::OpenaiCodex,
            "gpt-5.5",
            None,
        ));
    }

    /// The assertion values here depend on `explicit_max_output_tokens_override`
    /// seeing no ambient env override, and sibling tests in this binary
    /// (this module, `client`, `vision/tools`, `core/engine`) set
    /// `CODEWHALE_MAX_OUTPUT_TOKENS`/`DEEPSEEK_MAX_OUTPUT_TOKENS` while holding
    /// `lock_test_env`. Without the lock and guards this test could read a
    /// concurrent writer's value mid-assertion (process-global env, parallel
    /// threads), which is the order-dependent flake this guards against.
    #[test]
    fn v4_trigger_uses_window_percent_when_it_fits_spendable_input() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        let budget = route_context_budget(ApiProvider::Deepseek, "deepseek-v4-pro", None, 0)
            .expect("V4 route budget");

        assert_eq!(budget.window_tokens, 1_000_000);
        assert_eq!(budget.output_cap_tokens, u64::from(API_MAX_OUTPUT_TOKENS));
        assert_eq!(budget.input_budget_ceiling, 933_440);
        // 80% of the 1M window fits below the spendable input ceiling.
        assert_eq!(
            compaction_threshold_for_route_at_percent(
                ApiProvider::Deepseek,
                "deepseek-v4-pro",
                None,
                80.0,
            ),
            800_000
        );
    }

    #[test]
    fn kimi_k3_defaults_auto_compaction_on() {
        assert!(auto_compact_default_for_route(
            ApiProvider::Moonshot,
            "kimi-k3",
            None,
        ));
    }

    #[test]
    fn kimi_catalog_output_ceiling_preserves_input_budget() {
        let _lock = crate::test_support::lock_test_env();
        let _max_output = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        // #4368/#4378: Models.dev may report Kimi's full 262K context as both
        // context and output ceilings. Reserve the route-effective 32K request
        // cap rather than treating that catalog maximum as the amount every
        // turn will emit.
        let limits = RouteLimits {
            context_tokens: Some(262_144),
            output_tokens: Some(262_144),
            ..RouteLimits::default()
        };
        let budget = route_context_budget(ApiProvider::Moonshot, "kimi-k2.7-code", Some(limits), 0)
            .expect("Kimi route budget");
        let trigger = compaction_threshold_for_route_at_percent(
            ApiProvider::Moonshot,
            "kimi-k2.7-code",
            Some(limits),
            80.0,
        );

        assert_eq!(budget.output_cap_tokens, 32_768);
        assert_eq!(budget.input_budget_ceiling, 228_352);
        // 80% of the 262_144 window; fits under the 228_352 ceiling because
        // the output reservation is the route-effective 32K request cap.
        assert_eq!(trigger, 209_715);
        assert!(trigger as u64 <= budget.input_budget_ceiling);
    }

    #[test]
    fn explicit_route_output_limit_beats_unknown_model_name_fallback() {
        let _lock = crate::test_support::lock_test_env();
        let _max_output =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "65536");
        let limits = RouteLimits {
            context_tokens: Some(262_144),
            output_tokens: Some(24_576),
            ..RouteLimits::default()
        };

        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Vllm,
                "arbitrary-local-wire-alias",
                Some(limits),
            ),
            24_576
        );
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Vllm,
                "arbitrary-local-wire-alias",
                None,
            ),
            65_536,
            "an unknown compatibility cap must not clamp; only the requested cap applies"
        );
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Vllm,
                "kimi-k2.7-code",
                Some(RouteLimits {
                    output_tokens: Some(262_144),
                    ..RouteLimits::default()
                }),
            ),
            32_768,
            "known model caps must remain authoritative on self-hosted routes"
        );
    }

    /// #4368 follow-up: the Kimi Code membership ids deliberately have no
    /// static output cap (the membership catalog owns their limits). The old
    /// generic `unwrap_or(4096)` in `provider_capability` turned that unknown
    /// into a hard 4K clamp here, silently truncating every offline membership
    /// turn. Unknown must mean "no compatibility clamp".
    #[test]
    fn kimi_membership_unknown_output_cap_does_not_clamp_to_4k() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        for model in ["kimi-for-coding", "kimi-for-coding-highspeed"] {
            assert_eq!(
                provider_capability(ApiProvider::Moonshot, model).max_output,
                None,
                "{model}: membership output ceiling must stay unknown, not a placeholder"
            );

            let cap = effective_max_output_tokens_for_route(ApiProvider::Moonshot, model, None);
            assert_eq!(
                cap,
                effective_max_output_tokens(model),
                "{model}: unknown compatibility cap must leave the requested cap intact"
            );
            assert_ne!(cap, 4_096, "{model}: must not inherit the old 4K fallback");
            // No invented sentinel ceiling either.
            assert_ne!(cap, u32::MAX);
            assert_ne!(cap, 32_768);
        }
    }

    /// A concrete membership offering limit is still authoritative — "unknown
    /// means no clamp" must not become "never clamp".
    #[test]
    fn kimi_membership_route_limit_still_caps_output() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        let limits = RouteLimits {
            context_tokens: Some(262_144),
            output_tokens: Some(16_384),
            ..RouteLimits::default()
        };
        assert_eq!(
            effective_max_output_tokens_for_route(
                ApiProvider::Moonshot,
                "kimi-for-coding",
                Some(limits),
            ),
            16_384
        );
    }

    /// GLM and MiniMax publish real output ceilings; those stay authoritative
    /// so relaxing the unknown case cannot leak into known routes.
    #[test]
    fn known_glm_and_minimax_output_caps_remain_authoritative() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        // GLM 5.2: 1M window, documented 131K output. The capability remains
        // known even though the safe automatic request starts at 64K.
        let glm = provider_capability(ApiProvider::Zai, "glm-5.2");
        assert_eq!(glm.max_output, Some(131_072));

        let minimax = provider_capability(ApiProvider::Minimax, "minimax-m3");
        assert_eq!(minimax.max_output, Some(524_288));

        // A known cap below the requested cap must still clamp.
        assert_eq!(
            effective_max_output_tokens_for_route(ApiProvider::Moonshot, "kimi-k2.7-code", None),
            32_768,
        );
    }

    /// A documented capability maximum is not itself a sane default request
    /// size. The capability remains documented and available as an explicit
    /// override; only the automatic request is bounded.
    #[test]
    fn documented_ceiling_is_a_bound_not_an_unbounded_default_request() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        assert_eq!(
            output_ceiling_source(ApiProvider::Deepseek, "deepseek-v4-flash"),
            OutputCeilingSource::Documented(384_000)
        );
        assert_eq!(
            effective_max_output_tokens("deepseek-v4-flash"),
            API_MAX_OUTPUT_TOKENS,
            "a 384K capability maximum must not become the no-config request size"
        );
        assert_eq!(
            effective_max_output_tokens("glm-5.2"),
            API_MAX_OUTPUT_TOKENS,
            "a 131K capability maximum must also remain a ceiling, not a default"
        );
    }

    #[test]
    fn deepseek_v4_explicit_mid_windows_share_one_safe_no_config_budget() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        for window in [262_144, 327_680, 393_216] {
            let limits = RouteLimits {
                context_tokens: Some(window),
                ..RouteLimits::default()
            };
            let cap = effective_max_output_tokens_for_route(
                ApiProvider::Vllm,
                "DeepSeek-V4-Flash",
                Some(limits),
            );
            let reservation =
                route_output_reservation(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits));
            let budget = route_context_budget(
                ApiProvider::Vllm,
                "DeepSeek-V4-Flash",
                Some(limits),
                105_000,
            )
            .expect("explicit vLLM route budget");

            assert_eq!(cap, API_MAX_OUTPUT_TOKENS, "window={window}");
            assert_eq!(reservation, cap, "window={window}");
            assert_eq!(
                budget.input_budget_ceiling,
                window - u64::from(API_MAX_OUTPUT_TOKENS) - 1_024,
                "window={window}"
            );
            assert!(
                105_000 < budget.input_budget_ceiling,
                "ordinary 85K-105K inputs must not trigger emergency compaction: {budget:?}"
            );
            assert!(budget.available_input_tokens > 0, "window={window}");
        }
    }

    #[test]
    fn explicit_output_override_is_preserved_and_reserved_on_mid_windows() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "100000");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let limits = RouteLimits {
            context_tokens: Some(327_680),
            ..RouteLimits::default()
        };

        let cap = effective_max_output_tokens_for_route(
            ApiProvider::Vllm,
            "DeepSeek-V4-Flash",
            Some(limits),
        );
        assert_eq!(cap, 100_000);
        assert_eq!(
            route_output_reservation(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits),),
            cap
        );
        let budget = route_context_budget(
            ApiProvider::Vllm,
            "DeepSeek-V4-Flash",
            Some(limits),
            105_000,
        )
        .expect("override route budget");
        assert_eq!(budget.input_budget_ceiling, 226_656);
        assert!(budget.available_input_tokens > 0);
    }

    #[test]
    fn oversized_explicit_override_is_clamped_and_reserved_to_the_route_window() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "384000");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let limits = RouteLimits {
            context_tokens: Some(327_680),
            ..RouteLimits::default()
        };

        let cap = effective_max_output_tokens_for_route(
            ApiProvider::Vllm,
            "DeepSeek-V4-Flash",
            Some(limits),
        );
        assert_eq!(cap, 325_632);
        assert_eq!(
            route_output_reservation(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits),),
            cap,
            "preflight must reserve every token the explicit override can put on the wire"
        );
        let budget = route_context_budget(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits), 0)
            .expect("oversized override route budget");
        assert_eq!(budget.input_budget_ceiling, 1_024);
    }

    #[test]
    fn explicit_override_on_large_window_stays_unified() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale =
            crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "384000");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let limits = RouteLimits {
            context_tokens: Some(1_000_000),
            ..RouteLimits::default()
        };

        let cap = effective_max_output_tokens_for_route(
            ApiProvider::Vllm,
            "DeepSeek-V4-Flash",
            Some(limits),
        );
        let reservation =
            route_output_reservation(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits));
        let budget = route_context_budget(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits), 0)
            .expect("large explicit route budget");

        assert_eq!(cap, 384_000);
        assert_eq!(reservation, cap);
        assert_eq!(budget.output_cap_tokens, u64::from(cap));
        assert_eq!(budget.input_budget_ceiling, 614_976);
    }

    #[test]
    fn automatic_wire_cap_and_reservation_have_no_large_window_cliff() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");

        for window in [499_999, 500_000, 1_000_000] {
            let limits = RouteLimits {
                context_tokens: Some(window),
                ..RouteLimits::default()
            };
            let wire = effective_max_output_tokens_for_route(
                ApiProvider::Vllm,
                "DeepSeek-V4-Flash",
                Some(limits),
            );
            let reservation =
                route_output_reservation(ApiProvider::Vllm, "DeepSeek-V4-Flash", Some(limits));
            assert_eq!(wire, API_MAX_OUTPUT_TOKENS, "window={window}");
            assert_eq!(reservation, wire, "window={window}");
        }
    }

    #[test]
    fn concrete_route_input_limit_clamps_preflight_and_compaction() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let limits = RouteLimits {
            context_tokens: Some(1_000_000),
            input_tokens: Some(128_000),
            output_tokens: Some(64_000),
        };

        let budget = route_context_budget(
            ApiProvider::Vllm,
            "DeepSeek-V4-Flash",
            Some(limits),
            200_000,
        )
        .expect("route budget");
        assert_eq!(route_input_limit_tokens(Some(limits)), Some(128_000));
        assert_eq!(budget.input_budget_ceiling, 128_000);
        assert_eq!(budget.available_input_tokens, 0);
        assert_eq!(budget.compaction_trigger_for_percent(80.0), 128_000);
    }

    #[test]
    fn canonical_output_override_blank_falls_through_but_invalid_is_authoritative() {
        let _lock = crate::test_support::lock_test_env();
        let _legacy = crate::test_support::EnvVarGuard::set("DEEPSEEK_MAX_OUTPUT_TOKENS", "100000");

        {
            let _canonical =
                crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", "   ");
            assert_eq!(explicit_max_output_tokens_override(), Some(100_000));
        }
        for invalid in ["not-a-number", "0"] {
            let _canonical =
                crate::test_support::EnvVarGuard::set("CODEWHALE_MAX_OUTPUT_TOKENS", invalid);
            assert_eq!(explicit_max_output_tokens_override(), None, "{invalid}");
            assert_eq!(
                effective_max_output_tokens("deepseek-v4-pro"),
                API_MAX_OUTPUT_TOKENS
            );
        }
    }

    #[test]
    fn mid_window_internal_reservation_stays_on_the_ordinary_request_floor() {
        let _lock = crate::test_support::lock_test_env();
        let _codewhale = crate::test_support::EnvVarGuard::remove("CODEWHALE_MAX_OUTPUT_TOKENS");
        let _deepseek = crate::test_support::EnvVarGuard::remove("DEEPSEEK_MAX_OUTPUT_TOKENS");
        let reservation =
            route_output_reservation(ApiProvider::Arcee, "trinity-large-thinking", None);
        assert_eq!(reservation, API_MAX_OUTPUT_TOKENS);
        let budget = route_context_budget(ApiProvider::Arcee, "trinity-large-thinking", None, 0)
            .expect("trinity route budget");
        assert_eq!(budget.compaction_trigger_for_percent(80.0), 195_584);
    }
}
