use chrono::{DateTime, Duration, Utc};
use codewhale_config::provider::WireFormat;
use codewhale_config::route::{
    LimitField, LogicalModelRef, OverrideSource, ReadyRouteCandidate, RouteLimits, RouteRequest,
    RouteResolver, SourcedLimitOverride, WireModelId,
};
use serde::Serialize;

use crate::client::DeepSeekClient;
use crate::codex_model_cache::{CodexModelCacheFreshness, model_roster};
use crate::config::{
    ApiProvider, Config, DEFAULT_NVIDIA_NIM_BASE_URL, KIMI_CODE_K3_CONTEXT_WINDOW_TOKENS,
    ProviderIdentity, is_exact_direct_moonshot_k3_route, is_exact_kimi_code_bare_k3_route,
    is_kimi_code_k31_route, is_kimi_k31_on_direct_platform_route, validate_kimi_code_api_model_id,
};
use crate::error_taxonomy::ErrorEnvelope;
use crate::models::DIRECT_KIMI_K3_MAX_OUTPUT_TOKENS;

/// Why a route is using its effective context-window value.  Keep this
/// receipt separate from the numeric route limits so every consumer can state
/// whether the number is operator-configured, freshly provider-reported, a
/// Kimi Code safety floor, catalog data, or a conservative fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextWindowSource {
    EmbeddingHost,
    Configured,
    ProviderReported,
    StaticKimiCodeSafeFloor,
    Catalog,
    /// Parsed from a vendor-agnostic `_Nk` suffix in the model name
    /// (#5441). Optimistic, unlike the conservative [`Self::Fallback`]: a
    /// serving engine may ignore its own naming convention, so the number
    /// drives real budgets but is never evidence about the route.
    NameSuffixHint,
    Fallback,
}

impl ContextWindowSource {
    /// Every rung, in precedence order. The name-suffix hint sits between
    /// catalog data and the conservative fallback: any concrete fact about
    /// the route beats a naming convention.
    pub(crate) const ALL: [Self; 7] = [
        Self::EmbeddingHost,
        Self::Configured,
        Self::ProviderReported,
        Self::StaticKimiCodeSafeFloor,
        Self::Catalog,
        Self::NameSuffixHint,
        Self::Fallback,
    ];

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::EmbeddingHost => "embedding host",
            Self::Configured => "configured",
            Self::ProviderReported => "provider-reported",
            Self::StaticKimiCodeSafeFloor => "static Kimi Code safe floor",
            Self::Catalog => "catalog",
            Self::NameSuffixHint => "model-name hint",
            Self::Fallback => "fallback",
        }
    }

    /// Recover the rung a serialized report wrote, so a surface holding only
    /// the label still reads verification off the enum instead of matching
    /// strings.  An unrecognized label is nobody's rung.
    #[must_use]
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|rung| rung.label() == label)
    }

    /// Whether the window rests on evidence about this exact route.  The
    /// name-suffix hint and the fallback rung are guesses — one parsed from a
    /// naming convention, one made because nothing described the model — so
    /// no surface may present either as a capability we checked (#5239,
    /// #5441).
    #[must_use]
    pub(crate) const fn is_verified(self) -> bool {
        !matches!(self, Self::NameSuffixHint | Self::Fallback)
    }

    /// Suffix every rendered window carries: verified rungs stay bare,
    /// guesses say so next to the number that drives the budget.
    #[must_use]
    pub(crate) const fn honesty_suffix(self) -> &'static str {
        if self.is_verified() {
            ""
        } else {
            " (unverified)"
        }
    }

    /// [`Self::label`] plus [`Self::honesty_suffix`], ready for inline
    /// rendering (status line, `/status`, `/config` rows).
    #[must_use]
    pub(crate) fn display_label(self) -> String {
        format!("{}{}", self.label(), self.honesty_suffix())
    }
}

/// Context window carried alongside an exact runtime route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct ContextWindowResolution {
    pub(crate) tokens: u32,
    pub(crate) source: ContextWindowSource,
}

/// Resolve the effective context window for a host holding no fully resolved
/// route candidate: an `auto` selection, a model switch that keeps the current
/// endpoint, or a route resolution that failed.
///
/// Only the rungs derivable without an endpoint-scoped candidate are reachable
/// here — operator config, then offering/catalog limits, then the conservative
/// capability fallback.  The provider-reported and Kimi Code safe-floor rungs
/// need a resolved candidate and stay in [`plan_limit_overrides`].
///
/// The catalog predicate must stay identical to the one in
/// [`crate::route_budget::route_context_window_tokens`]: the pressure meter and
/// compaction trigger read their number from there, so any divergence would
/// print one rung's number under another rung's label.
#[must_use]
pub(crate) fn resolve_context_window(
    provider: ApiProvider,
    model: &str,
    route_limits: Option<RouteLimits>,
    context_window_override: Option<u32>,
) -> ContextWindowResolution {
    if let Some(tokens) = context_window_override.filter(|tokens| *tokens > 0) {
        return ContextWindowResolution {
            tokens,
            source: ContextWindowSource::Configured,
        };
    }
    if let Some(tokens) = route_limits
        .and_then(|limits| limits.context_tokens)
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)
    {
        return ContextWindowResolution {
            tokens,
            source: ContextWindowSource::Catalog,
        };
    }
    let tokens = crate::route_budget::route_context_window_tokens(provider, model, None);
    ContextWindowResolution {
        tokens,
        source: classify_capability_fallback_window(model, tokens),
    }
}

/// Classify a window the provider/model capability fallback produced, so the
/// receipt names the rung the number actually came from (#5239, #5441).
///
/// A value parsed from an `_Nk` model-name suffix is its own optimistic rung:
/// the serving engine may not honor its own naming convention. Everything
/// else the fallback produced — vendor-family heuristics, provider floors,
/// the conservative default — is the plain fallback rung. Both are
/// unverified; the ladder keeps them apart because they fail differently
/// (a hint that overstates the window delays compaction past the provider's
/// real limit).
fn classify_capability_fallback_window(model: &str, tokens: u32) -> ContextWindowSource {
    if crate::models::name_suffix_context_window_hint(model) == Some(tokens) {
        ContextWindowSource::NameSuffixHint
    } else {
        ContextWindowSource::Fallback
    }
}

/// Authenticated Kimi Code `/models` metadata that a caller has already
/// validated.  This is intentionally route-scoped: generic Moonshot metadata
/// can never promote a bare `k3` route.  The current runtime has no implicit
/// network probe; an authenticated model-listing consumer may pass this value
/// to [`resolve_route_candidate_with_context_metadata`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProviderReportedKimiCodeContext {
    pub(crate) context_tokens: u32,
    pub(crate) observed_at: DateTime<Utc>,
}

const KIMI_CODE_REPORTED_CONTEXT_MAX_AGE_HOURS: i64 = 24;

#[derive(Debug)]
pub(crate) struct RouteCandidateResolution {
    pub(crate) candidate: ReadyRouteCandidate,
    pub(crate) context_window: ContextWindowResolution,
}

#[derive(Clone)]
pub struct ResolvedRuntimeRoute {
    pub(crate) identity: ProviderIdentity,
    pub(crate) candidate: ReadyRouteCandidate,
    pub(crate) config: Box<Config>,
    pub(crate) model: String,
    pub(crate) context_window: ContextWindowResolution,
    // Like Config, the prepared client should not inflate every async route
    // frame, including routes that have not been preflighted yet.
    preflighted_client: Option<Box<DeepSeekClient>>,
}

impl std::fmt::Debug for ResolvedRuntimeRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedRuntimeRoute")
            .field("provider_identity", &self.identity.key)
            .field("provider", &self.identity.provider)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// One exact provider route, fully resolved and client-preflighted before a
/// host mutates session/runtime state. The config and client may contain
/// credentials, so diagnostics intentionally expose only non-secret receipt
/// fields.
#[derive(Clone)]
pub(crate) struct ValidatedRuntimeRoute {
    pub(crate) identity: ProviderIdentity,
    pub(crate) candidate: ReadyRouteCandidate,
    pub(crate) config: Box<Config>,
    pub(crate) model: String,
    pub(crate) context_window: ContextWindowResolution,
    pub(crate) client: DeepSeekClient,
}

impl std::fmt::Debug for ValidatedRuntimeRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedRuntimeRoute")
            .field("provider_identity", &self.identity.key)
            .field("provider", &self.identity.provider)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl ResolvedRuntimeRoute {
    /// Non-secret wire model carried by this resolved route receipt.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn preflight(mut self) -> Result<Self, String> {
        if self.preflighted_client.is_none() {
            let client =
                DeepSeekClient::from_candidate(&self.config, &self.candidate).map_err(|err| {
                    format_provider_route_preflight_error(&self.identity.key, &self.model, &err)
                })?;
            self.preflighted_client = Some(Box::new(client));
        }
        Ok(self)
    }

    pub(crate) fn validate(self) -> Result<ValidatedRuntimeRoute, String> {
        self.validate_with_error_envelope()
            .map_err(|error| error.message)
    }

    pub(crate) fn validate_with_error_envelope(
        mut self,
    ) -> Result<ValidatedRuntimeRoute, ErrorEnvelope> {
        let client = match self.take_preflighted_client() {
            Some(client) => client,
            None => {
                DeepSeekClient::from_candidate(&self.config, &self.candidate).map_err(|err| {
                    let mut envelope = ErrorEnvelope::from_client_setup_error(&err);
                    envelope.message = format_provider_route_preflight_error(
                        &self.identity.key,
                        &self.model,
                        &err,
                    );
                    envelope
                })?
            }
        };
        Ok(ValidatedRuntimeRoute {
            identity: self.identity,
            candidate: self.candidate,
            config: self.config,
            model: self.model,
            context_window: self.context_window,
            client,
        })
    }

    pub(crate) fn take_preflighted_client(&mut self) -> Option<DeepSeekClient> {
        self.preflighted_client.take().map(|client| *client)
    }
}

fn format_provider_route_preflight_error(
    identity_key: &str,
    model: &str,
    err: &anyhow::Error,
) -> String {
    let reason = err.to_string().trim().to_string();
    let mut message = format!(
        "{}. Failed to configure provider route {} / {}.",
        reason, identity_key, model
    );
    if let Some(next_step) = classify_provider_route_preflight_next_step(identity_key, &reason) {
        message.push_str(" Next step: ");
        message.push_str(&next_step);
    }
    message
}

fn classify_provider_route_preflight_next_step(identity_key: &str, reason: &str) -> Option<String> {
    let lower = reason.to_ascii_lowercase();
    if lower
        .contains("codex oauth credentials are only available on the official openai codex route")
    {
        return Some(format!(
            "Run /provider setup {identity_key} and remove its custom base URL; Codex OAuth only works on the official route."
        ));
    }
    if lower.contains("openai codex oauth credentials are unavailable")
        || lower.contains("codex access token")
    {
        return Some(format!(
            "Run `codewhale auth chatgpt` or /provider setup {identity_key} to Sign in with ChatGPT; Codex CLI import remains an explicit alternative."
        ));
    }
    if lower.contains("api key not found")
        || lower.contains("access token")
        || (lower.contains("credential")
            && (lower.contains("not found")
                || lower.contains("missing")
                || lower.contains("unsupported")))
    {
        return Some(format!(
            "Run /auth or /provider setup {identity_key} to configure credentials."
        ));
    }
    if lower.contains("tls certificate")
        || lower.contains("ssl_cert_file")
        || lower.contains("certificate verification")
        || lower.contains("insecure_skip_tls_verify")
        || lower.contains("base url")
        || lower.contains("invalid url")
    {
        return Some(format!(
            "Run /provider setup {identity_key} to fix base URL/TLS settings."
        ));
    }
    if lower.contains("provider")
        && lower.contains("model")
        && (lower.contains("pin")
            || lower.contains("mismatch")
            || lower.contains("unknown")
            || lower.contains("not found"))
    {
        return Some(
            "Run /models (or open the model picker) and choose a model valid for this provider."
                .to_string(),
        );
    }
    if lower.contains("fleet") || lower.contains("profile") || lower.contains("partial route") {
        return Some(
            "Review Fleet profile provider/model overrides; keep route fields atomic (#5042)."
                .to_string(),
        );
    }
    Some(format!(
        "Run /provider setup {identity_key} to review this route configuration."
    ))
}

impl ValidatedRuntimeRoute {
    /// Preserve the preflighted client with the exact resolved route receipt
    /// so the engine does not repeat environment-sensitive client discovery.
    pub(crate) fn into_resolved(self) -> ResolvedRuntimeRoute {
        ResolvedRuntimeRoute {
            identity: self.identity,
            candidate: self.candidate,
            config: self.config,
            model: self.model,
            context_window: self.context_window,
            preflighted_client: Some(Box::new(self.client)),
        }
    }
}

pub(crate) fn resolve_route_candidate(
    provider: ApiProvider,
    model_selector: Option<&str>,
    saved_provider_model: Option<&str>,
    base_url_override: Option<String>,
    context_window_override: Option<u32>,
) -> Result<ReadyRouteCandidate, String> {
    resolve_route_candidate_with_context_metadata(
        provider,
        model_selector,
        saved_provider_model,
        base_url_override,
        context_window_override,
        None,
        // Config-free by contract: this wrapper's callers (unpinned child
        // admission, the fleet hermetic fallback) build no client from the
        // candidate. The fallback renders `candidate.protocol()` as a display
        // label only, and its `Custom` arm returns `None` above, so the
        // static policy is display-correct there too — no wire-override table
        // can reach a protocol-consuming consumer through this wrapper.
        None,
    )
    .map(|resolution| resolution.candidate)
}

/// Reject only a provider-less model mismatch that existing route knowledge
/// proves foreign. Partial catalogs are not allowlists: unknown ids, local
/// runtimes, gateways, and custom endpoints remain provider-authoritative.
pub(crate) fn validate_unpinned_model_provider(
    provider: ApiProvider,
    model: &str,
    base_url: &str,
) -> Result<(), String> {
    let Some(kind) = provider.kind() else {
        return Ok(());
    };
    let Some(owner) = codewhale_config::known_foreign_model_owner(kind, model, base_url) else {
        return Ok(());
    };
    Err(format!(
        "Model `{}` was supplied without an explicit provider pin, but the resolved route is `{}` and the owning provider is `{}`. Pin the provider together with the model, or inherit the session route.",
        model.trim(),
        provider.as_str(),
        owner.as_str()
    ))
}

/// Resolve a provider-less fixed model to the provider's exact wire id before
/// child admission. This shares the runtime resolver used by Fleet receipts,
/// including aggregator alias translation, without making a live request.
pub(crate) fn resolve_unpinned_model_candidate(
    provider: ApiProvider,
    model: &str,
    base_url: &str,
) -> Result<ReadyRouteCandidate, String> {
    validate_unpinned_model_provider(provider, model, base_url)?;
    resolve_route_candidate(
        provider,
        Some(model),
        None,
        Some(base_url.to_string()),
        None,
    )
}

/// Resolve a candidate together with a non-secret context-window provenance
/// receipt.  `provider_reported_context` is accepted only for the exact Kimi
/// Code bare-K3 endpoint, only at the documented 1M entitlement, and only
/// while fresh; this prevents generic Moonshot or stale metadata from being
/// inherited by a membership-plan route.
///
/// `custom_wire_override` must carry the wire override of the same table that
/// supplied `base_url_override` — pass [`route_wire_override_for`] on the
/// config the base URL came from. That covers `Custom` tables and the Fixed
/// dual-wire families whose `wire = "anthropic"` also selects their vendor
/// Anthropic endpoint. A `None` here resolves a `Custom` route under the
/// static Chat policy and a Fixed dual-wire route under its descriptor policy,
/// which is only correct for callers that never consume `candidate.protocol()`
/// or `candidate.endpoint()`.
pub(crate) fn resolve_route_candidate_with_context_metadata(
    provider: ApiProvider,
    model_selector: Option<&str>,
    saved_provider_model: Option<&str>,
    base_url_override: Option<String>,
    context_window_override: Option<u32>,
    provider_reported_context: Option<ProviderReportedKimiCodeContext>,
    custom_wire_override: Option<WireFormat>,
) -> Result<RouteCandidateResolution, String> {
    resolve_route_candidate_with_context_metadata_and_host_limits(
        provider,
        model_selector,
        saved_provider_model,
        base_url_override,
        context_window_override,
        provider_reported_context,
        None,
        custom_wire_override,
    )
}

/// Wire-format override for any route that reads a per-config `wire` key:
/// `Custom` tables and the Fixed dual-wire families (`Minimax`,
/// `ModelstudioTokenPlan`, `ModelstudioCodingPlan`). The base-URL resolvers
/// for the Fixed families already select the vendor Anthropic endpoint when
/// `wire = "anthropic"`; the candidate protocol/endpoint key must follow the
/// same table or `from_candidate` posts Chat payloads at an Anthropic URL.
///
/// The shared config-level mapping owns the kind list and the accepted
/// dialect per kind, so this cannot drift from the resolver, readiness, or
/// client binding. Callers must pass the config that actually scopes the
/// route's endpoint: for identity-pinned resolution that is the
/// identity-scoped clone (whose `provider` names the pinned table), never the
/// ambient selection — the two can name different tables on every
/// thread/pin/restore path.
pub(crate) fn route_wire_override_for(
    config: &Config,
    provider: ApiProvider,
) -> Option<WireFormat> {
    if provider == ApiProvider::Custom {
        return custom_wire_override_for(config);
    }
    let kind = provider.kind()?;
    codewhale_config::provider::provider_wire_override_for(
        kind,
        kind.provider().provider_config_key(),
        config.provider_wire_dialect(provider),
    )
}

/// Wire-format override a `Custom` route's named table asks for via its
/// per-config `wire = "responses" | "anthropic" | "chat"` dialect.
///
/// The Custom descriptor's static policy stays Chat Completions for backward
/// compatibility; the override must flow into the resolver so the minted
/// candidate is wire-true (receipts, preflight, and the per-turn
/// `from_candidate` binding all read `candidate.protocol()`). `None` means
/// "no preference" — the static policy applies, matching
/// `provider_wire_format_for_config` and `provider_capability_with_wire`.
///
/// Callers must pass the config that actually scopes the route's endpoint:
/// for identity-pinned resolution that is the identity-scoped clone (whose
/// `provider` names the pinned table), never the ambient selection — the two
/// can name different tables on every thread/pin/restore path.
pub(crate) fn custom_wire_override_for(config: &Config) -> Option<WireFormat> {
    // The scoped `provider` names the table this config resolves (the
    // identity-scoped clone's table on pinned paths), so the unrecognized-
    // dialect warning points at the right table.
    codewhale_config::provider::provider_wire_override_for(
        ApiProvider::Custom.kind()?,
        config.provider.as_deref().unwrap_or("custom"),
        config.provider_wire_dialect(ApiProvider::Custom),
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_route_candidate_with_context_metadata_and_host_limits(
    provider: ApiProvider,
    model_selector: Option<&str>,
    saved_provider_model: Option<&str>,
    base_url_override: Option<String>,
    context_window_override: Option<u32>,
    provider_reported_context: Option<ProviderReportedKimiCodeContext>,
    host_limits: Option<RouteLimits>,
    custom_wire_override: Option<WireFormat>,
) -> Result<RouteCandidateResolution, String> {
    let effective_base_url = base_url_override
        .as_deref()
        .unwrap_or_else(|| provider.default_base_url());
    if let Some(model) = model_selector.or(saved_provider_model) {
        validate_kimi_code_api_model_id(provider, effective_base_url, model)?;
    }
    let resolver = RouteResolver::new();
    let base_request = RouteRequest {
        explicit_provider: provider.kind(),
        model_selector: model_selector.map(|model| LogicalModelRef::from(model.to_string())),
        saved_provider_model: saved_provider_model
            .map(|model| WireModelId::from(model.to_string())),
        base_url_override,
        limit_overrides: Vec::new(),
        wire_override: custom_wire_override,
    };
    // First pass: resolve the route without limit overrides to learn the
    // effective endpoint, wire model id, and catalog limits (the wire
    // override rides both passes, so both mint the same protocol and
    // endpoint key). Candidates are immutable, so
    // limit adjustments are planned from this read-only resolution and then
    // requested through `RouteRequest::limit_overrides` on a second pass; the
    // resolver applies them BEFORE minting the final candidate and records
    // their provenance on it.
    let resolved = resolver
        .resolve(&base_request)
        .map_err(|err| err.to_string())?;
    let mut plan = plan_limit_overrides(
        provider,
        &resolved,
        context_window_override,
        provider_reported_context,
    );
    if let Some(host_limits) = host_limits {
        append_embedding_host_limit_overrides(&mut plan, host_limits)?;
    }
    let candidate = if plan.overrides.is_empty() {
        resolved
    } else {
        resolver
            .resolve(&RouteRequest {
                limit_overrides: plan.overrides,
                ..base_request
            })
            .map_err(|err| err.to_string())?
    };
    Ok(RouteCandidateResolution {
        candidate,
        context_window: plan.context_window,
    })
}

fn append_embedding_host_limit_overrides(
    plan: &mut LimitOverridePlan,
    host_limits: RouteLimits,
) -> Result<(), String> {
    if let Some(context_tokens) = host_limits.context_tokens {
        let tokens = u32::try_from(context_tokens).map_err(|_| {
            format!("Embedding host context limit {context_tokens} exceeds the supported u32 range")
        })?;
        if tokens == 0 {
            return Err("Embedding host context limit must be greater than zero".to_string());
        }
        plan.overrides.push(SourcedLimitOverride {
            field: LimitField::ContextTokens,
            value: Some(context_tokens),
            source: OverrideSource::EmbeddingHost,
        });
        plan.context_window = ContextWindowResolution {
            tokens,
            source: ContextWindowSource::EmbeddingHost,
        };
    }
    for (field, value) in [
        (LimitField::InputTokens, host_limits.input_tokens),
        (LimitField::OutputTokens, host_limits.output_tokens),
    ] {
        if let Some(value) = value {
            plan.overrides.push(SourcedLimitOverride {
                field,
                value: Some(value),
                source: OverrideSource::EmbeddingHost,
            });
        }
    }
    Ok(())
}

/// The sourced limit overrides a route needs, plus the context-window receipt
/// describing the effective context value they produce.
struct LimitOverridePlan {
    overrides: Vec<SourcedLimitOverride>,
    context_window: ContextWindowResolution,
}

/// Plan the limit overrides for a resolved route.
///
/// Precedence (unchanged from the previous post-hoc mutation order):
/// provider-scoped roster/API corrections and exact-route documented output
/// facts first, then operator-configured context, then fresh route-scoped
/// provider-reported context, then the membership-plan safe floor, then
/// catalog data, then the conservative fallback.
fn plan_limit_overrides(
    provider: ApiProvider,
    resolved: &ReadyRouteCandidate,
    context_window_override: Option<u32>,
    provider_reported_context: Option<ProviderReportedKimiCodeContext>,
) -> LimitOverridePlan {
    let mut overrides = Vec::new();
    let configured = context_window_override.filter(|window| *window > 0);
    let mut effective_context = resolved.limits().context_tokens;
    let wire_model = resolved.wire_model_id().as_str();
    if is_exact_direct_moonshot_k3_route(provider, &resolved.endpoint().base_url, wire_model)
        || is_kimi_k31_on_direct_platform_route(provider, &resolved.endpoint().base_url, wire_model)
    {
        // The K3.1 direct spellings inherit the documented K3-series route
        // maximum (models-overview's K3-series column transfers the parameter
        // constraints; the quickstart documents the 1,048,576 ceiling).
        overrides.push(SourcedLimitOverride {
            field: LimitField::OutputTokens,
            value: Some(u64::from(DIRECT_KIMI_K3_MAX_OUTPUT_TOKENS)),
            source: OverrideSource::DocumentedRouteOutputMaximum,
        });
    }
    if provider == ApiProvider::OpenaiCodex {
        // Models.dev describes the public API offering, not the account-scoped
        // ChatGPT OAuth route. Strip API-only limits, then carry the fresh
        // Codex roster's per-model context into every runtime consumer.
        overrides.push(SourcedLimitOverride {
            field: LimitField::InputTokens,
            value: None,
            source: OverrideSource::CodexPublicApiLimitStrip,
        });
        overrides.push(SourcedLimitOverride {
            field: LimitField::OutputTokens,
            value: None,
            source: OverrideSource::CodexPublicApiLimitStrip,
        });
        if configured.is_none() {
            let roster = model_roster();
            let roster_context = if roster.freshness == CodexModelCacheFreshness::Fresh {
                roster
                    .metadata_for(resolved.wire_model_id().as_str())
                    .and_then(|metadata| metadata.context_window)
                    .map(u64::from)
            } else {
                None
            };
            effective_context = roster_context;
            overrides.push(SourcedLimitOverride {
                field: LimitField::ContextTokens,
                value: roster_context,
                source: OverrideSource::CodexRosterCorrection,
            });
        }
    }

    if let Some(context_window) = configured {
        overrides.push(SourcedLimitOverride {
            field: LimitField::ContextTokens,
            value: Some(u64::from(context_window)),
            source: OverrideSource::UserContextWindow,
        });
        return LimitOverridePlan {
            overrides,
            context_window: ContextWindowResolution {
                tokens: context_window,
                source: ContextWindowSource::Configured,
            },
        };
    }

    // The membership-plan routes: Kimi Code's bare `k3` and the K3.1 family
    // spellings on the exact membership endpoint — plan-tier products, not
    // aliases for Moonshot's public `kimi-k3` catalog entry.
    let is_membership_plan_route =
        is_exact_kimi_code_bare_k3_route(provider, &resolved.endpoint().base_url, wire_model)
            || is_kimi_code_k31_route(provider, &resolved.endpoint().base_url, wire_model);
    let now = Utc::now();
    if is_membership_plan_route
        && provider_reported_context.is_some_and(|reported| {
            reported.context_tokens == 1_048_576
                && reported.observed_at <= now
                && now.signed_duration_since(reported.observed_at)
                    <= Duration::hours(KIMI_CODE_REPORTED_CONTEXT_MAX_AGE_HOURS)
        })
    {
        let reported = provider_reported_context.expect("checked above");
        overrides.push(SourcedLimitOverride {
            field: LimitField::ContextTokens,
            value: Some(u64::from(reported.context_tokens)),
            source: OverrideSource::ProviderReportedContextWindow,
        });
        return LimitOverridePlan {
            overrides,
            context_window: ContextWindowResolution {
                tokens: reported.context_tokens,
                source: ContextWindowSource::ProviderReported,
            },
        };
    }

    // The safe all-plan floor is the route's next precedence after an
    // explicit config or a fresh, scoped provider report, and covers the
    // K3.1 membership spellings on the same terms as bare `k3`.
    if is_membership_plan_route {
        overrides.push(SourcedLimitOverride {
            field: LimitField::ContextTokens,
            value: Some(u64::from(KIMI_CODE_K3_CONTEXT_WINDOW_TOKENS)),
            source: OverrideSource::MembershipPlanSafeFloor,
        });
        return LimitOverridePlan {
            overrides,
            context_window: ContextWindowResolution {
                tokens: KIMI_CODE_K3_CONTEXT_WINDOW_TOKENS,
                source: ContextWindowSource::StaticKimiCodeSafeFloor,
            },
        };
    }

    if let Some(tokens) = effective_context.and_then(|tokens| u32::try_from(tokens).ok()) {
        return LimitOverridePlan {
            overrides,
            context_window: ContextWindowResolution {
                tokens,
                source: ContextWindowSource::Catalog,
            },
        };
    }

    let fallback_tokens =
        crate::config::provider_capability(provider, resolved.wire_model_id().as_str())
            .context_window;
    LimitOverridePlan {
        overrides,
        context_window: ContextWindowResolution {
            tokens: fallback_tokens,
            source: classify_capability_fallback_window(
                resolved.wire_model_id().as_str(),
                fallback_tokens,
            ),
        },
    }
}

/// Resolve an exact provider/model route for an embedding host.
///
/// The returned descriptor keeps credentials and mutable route internals
/// private; hosts may only inspect the non-secret wire model and pass the
/// descriptor back through [`crate::core::ops::Op`].
pub fn resolve_runtime_route(
    config: &Config,
    provider: ApiProvider,
    model_selector: Option<&str>,
) -> Result<ResolvedRuntimeRoute, String> {
    let identity = if provider == ApiProvider::Custom {
        config.active_provider_identity(provider)?
    } else {
        config
            .resolve_persisted_provider_identity(Some(provider.as_str()), Some(provider.as_str()))?
    };
    resolve_runtime_route_for_identity_with_limits(config, &identity, model_selector, None)
}

/// Resolve a route while carrying embedding-host limit facts onto the exact
/// executable receipt. `Some` fields replace catalog values; `None` fields
/// preserve them.
pub fn resolve_runtime_route_with_limits(
    config: &Config,
    provider: ApiProvider,
    model_selector: Option<&str>,
    host_limits: RouteLimits,
) -> Result<ResolvedRuntimeRoute, String> {
    let identity = if provider == ApiProvider::Custom {
        config.active_provider_identity(provider)?
    } else {
        config
            .resolve_persisted_provider_identity(Some(provider.as_str()), Some(provider.as_str()))?
    };
    resolve_runtime_route_for_identity_with_limits(
        config,
        &identity,
        model_selector,
        Some(host_limits),
    )
}

/// Resolve one persisted/live identity into a scoped runtime config and route
/// candidate. Identity is revalidated against the live registry before any
/// endpoint, model, credential, or client material is read.
pub(crate) fn resolve_runtime_route_for_identity(
    config: &Config,
    identity: &ProviderIdentity,
    model_selector: Option<&str>,
) -> Result<ResolvedRuntimeRoute, String> {
    resolve_runtime_route_for_identity_with_limits(config, identity, model_selector, None)
}

/// Identity-keyed variant of [`resolve_runtime_route_with_limits`] for
/// re-derivation of an already-installed route: the engine knows the exact
/// persisted identity and the limits its current route was installed with,
/// so it can re-state them as host declarations instead of losing them to a
/// catalog-only pass.
pub(crate) fn resolve_runtime_route_for_identity_with_limits(
    config: &Config,
    identity: &ProviderIdentity,
    model_selector: Option<&str>,
    host_limits: Option<RouteLimits>,
) -> Result<ResolvedRuntimeRoute, String> {
    if identity.provider == ApiProvider::Antigravity {
        return Err(codewhale_config::LEGACY_ANTIGRAVITY_TOMBSTONE_MESSAGE.to_string());
    }
    let identity = config.resolve_persisted_provider_identity(
        Some(identity.provider.as_str()),
        identity.persisted_id(),
    )?;
    let provider = identity.provider;
    let mut route_config = prepared_route_config(config, &identity, model_selector);
    let saved_provider_model = configured_model_for_route(&route_config, provider);
    // #5034: with no explicit selector and no saved model, a Codex route
    // would fall back to the resolver's static seed offering. Prefer the
    // live Codex roster head so a provider switch lands on the current
    // flagship model; a missing/stale roster keeps the seed offering.
    let roster_preferred = (provider == ApiProvider::OpenaiCodex
        && model_selector.is_none()
        && saved_provider_model.is_none())
    .then(|| model_roster().preferred_model_id().map(str::to_string))
    .flatten();
    let model_selector = model_selector.or(roster_preferred.as_deref());
    // The override must come from the identity-scoped clone: its `provider`
    // names the pinned table that also supplies the endpoint below, while the
    // ambient `config` may select a different table (per-thread routing,
    // fleet pins, session restore). Reading the dialect from the ambient
    // config wired one table's protocol onto another table's endpoint.
    let custom_wire_override = route_wire_override_for(&route_config, provider);
    let resolution = resolve_route_candidate_with_context_metadata_and_host_limits(
        provider,
        model_selector,
        saved_provider_model,
        Some(route_config.deepseek_base_url()),
        route_config.context_window_for_provider_config(provider),
        None,
        host_limits,
        custom_wire_override,
    )?;
    let candidate = resolution.candidate;
    let model = candidate.wire_model_id().as_str().to_string();
    set_model_for_route(&mut route_config, provider, &model);

    Ok(ResolvedRuntimeRoute {
        identity,
        candidate,
        config: Box::new(route_config),
        model,
        context_window: resolution.context_window,
        preflighted_client: None,
    })
}

fn prepared_route_config(
    config: &Config,
    identity: &ProviderIdentity,
    model_selector: Option<&str>,
) -> Config {
    let mut route_config = config.clone();
    prepare_route_config_in_place(&mut route_config, identity);
    if let Some(model) = model_selector {
        set_model_for_route(&mut route_config, identity.provider, model);
    }
    route_config
}

/// [`prepared_route_config`]'s scoping and endpoint rewrites, applied to a
/// config the caller already owns, so a caller that holds an identity-scoped
/// clone does not pay a second full-config clone to see the prepared view.
/// Scoping runs here too so both entry points share one code path; on an
/// already-scoped config it is a no-op (`scope_to_provider_identity` pins the
/// same selector and re-applies an already-applied table retention).
///
/// Only the root `base_url` field is rewritten. A caller that still needs the
/// configured view afterwards can save that one field and restore it — see
/// [`dispatch_endpoint_owns_model_ids_on_scoped_config`].
pub(crate) fn prepare_route_config_in_place(
    route_config: &mut Config,
    identity: &ProviderIdentity,
) {
    route_config.scope_to_provider_identity(identity);
    let provider = identity.provider;
    if matches!(provider, ApiProvider::NvidiaNim)
        && route_config
            .base_url
            .as_deref()
            .map(|base| !base.contains("integrate.api.nvidia.com"))
            .unwrap_or(true)
    {
        route_config.base_url = Some(DEFAULT_NVIDIA_NIM_BASE_URL.to_string());
    }
    if matches!(provider, ApiProvider::Deepseek | ApiProvider::DeepseekCN)
        && route_config
            .base_url
            .as_deref()
            .map(root_base_url_belongs_to_non_deepseek_provider)
            .unwrap_or(false)
    {
        route_config.base_url = None;
    }
}

fn configured_model_for_route(config: &Config, provider: ApiProvider) -> Option<&str> {
    if provider == ApiProvider::Custom && config.uses_legacy_literal_custom_route() {
        return config.default_text_model.as_deref();
    }
    config
        .provider_config_for(provider)
        .and_then(|provider| provider.model.as_deref())
}

fn set_model_for_route(config: &mut Config, provider: ApiProvider, model: &str) {
    config.set_provider_model_override(provider, Some(model.to_string()));
}

/// The base URL the route resolver derives `provider`'s client endpoint from.
///
/// `prepared_route_config` drops a legacy root `base_url` that names another
/// vendor (and pins the NvidiaNim default) before the client is built, so
/// `Config::base_url_for_route` can report a host the request never reaches —
/// for example `provider = "deepseek"` with a stale root
/// `base_url = "https://openrouter.ai/api/v1"` dispatches to the DeepSeek
/// default. The endpoint the resolver picks comes from this prepared config
/// and does not depend on the model selector, so no model is needed here.
///
/// One exception, for the DeepseekCN legacy client arm: `DeepseekCN` carries
/// no provider metadata, so `DeepSeekClient::new` takes its legacy arm and
/// dispatches to the *configured* `deepseek_base_url()` of the identity-scoped
/// config instead of resolving through `resolve_runtime_route`. On
/// `provider = "deepseek_cn"` with a file-owned root `base_url` naming
/// another vendor, this function therefore reports the official DeepSeek
/// endpoint the gates should judge while such a client would send its request
/// to the configured foreign host — the gates are stricter than dispatch
/// there, never looser. Do not present this value as the DeepseekCN client's
/// wire destination.
///
/// Namespace and credential gates must judge this URL, not the configured one,
/// or they can widen a guard for a request that goes to the official endpoint.
pub(crate) fn dispatch_base_url_for(config: &Config, provider: ApiProvider) -> String {
    // Same identity resolution as `resolve_runtime_route`, so this cannot
    // disagree with the route a model-aware client is actually built from.
    // (The DeepseekCN legacy arm in `DeepSeekClient::new` is the one client
    // shape built outside the resolver; see the doc comment above.)
    let identity = if provider == ApiProvider::Custom {
        config.active_provider_identity(provider)
    } else {
        config.resolve_persisted_provider_identity(Some(provider.as_str()), Some(provider.as_str()))
    };
    match identity {
        Ok(identity) => prepared_route_config(config, &identity, None).deepseek_base_url(),
        // An unresolvable identity cannot produce a client, so no request will
        // be dispatched and the gate verdict is moot; report the configured URL
        // rather than failing a caller that only needs a namespace decision.
        Err(_) => config.base_url_for_route(provider),
    }
}

/// Whether the endpoint `provider`'s route actually dispatches to owns its
/// model-id namespace, so a namespace gate may forward a raw id verbatim.
///
/// Judged on the dispatch URL from [`dispatch_base_url_for`], never on
/// `Config::base_url_for_route`: the two disagree whenever a legacy root
/// `base_url` names another vendor, and judging the configured URL would
/// accept a foreign id for a request sent to the official endpoint. One
/// edge runs the other way: a DeepseekCN client takes the legacy arm in
/// `DeepSeekClient::new` and dispatches to the configured URL while this
/// verdict already judges the prepared (official) endpoint — so the only
/// known divergence leaves the gates stricter than dispatch, never looser.
pub(crate) fn dispatch_endpoint_owns_model_ids(config: &Config, provider: ApiProvider) -> bool {
    let base_url = dispatch_base_url_for(config, provider);
    crate::config::endpoint_owns_model_ids(provider, &base_url)
}

/// [`dispatch_endpoint_owns_model_ids`] for a config the caller has already
/// cloned and scoped to `identity` — fleet preflight's `scoped` config, whose
/// single per-member clone would otherwise be cloned and re-scoped a second
/// time inside [`dispatch_base_url_for`].
///
/// The prepared endpoint rewrites are applied to `scoped` in place, the
/// verdict is read from that prepared view, and the configured root `base_url`
/// is restored before returning, so callers that judge the configured
/// endpoint afterwards (fleet's receipt endpoint and credential checks do)
/// see the same config this helper was handed. Verdicts are identical to
/// [`dispatch_endpoint_owns_model_ids`]: re-resolving the identity of a
/// config scoped to it returns that same identity, so `prepared_route_config`
/// would produce exactly the prepared view read here.
pub(crate) fn dispatch_endpoint_owns_model_ids_on_scoped_config(
    scoped: &mut Config,
    identity: &ProviderIdentity,
) -> bool {
    let configured_root_base_url = scoped.base_url.clone();
    prepare_route_config_in_place(scoped, identity);
    let owns =
        crate::config::endpoint_owns_model_ids(identity.provider, &scoped.deepseek_base_url());
    scoped.base_url = configured_root_base_url;
    owns
}

fn root_base_url_belongs_to_non_deepseek_provider(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    [
        "integrate.api.nvidia.com",
        "api.openai.com",
        "api.atlascloud.ai",
        "maas-openapi.wanjiedata.com",
        "volces.com",
        "openrouter.ai",
        "xiaomimimo.com",
        "novita.ai",
        "fireworks.ai",
        "siliconflow",
        "arcee.ai",
        "moonshot.ai",
        "moonshot.cn",
        "api.kimi.com",
        "api.kimi.ai",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_TEXT_MODEL, DEFAULT_ZAI_MODEL, ProviderConfig, ProvidersConfig};

    /// The DeepSeek identity switch clears a foreign Kimi Code root
    /// `base_url` on both membership hosts, so a saved Kimi Code route cannot
    /// survive a Deepseek/DeepseekCN identity change as a stale root.
    /// Moonshot's China-region direct host is covered by the same rule —
    /// it belongs to the same non-DeepSeek vendor as the `.ai` host — and
    /// non-vendor and own-vendor roots stay untouched.
    #[test]
    fn deepseek_identity_clears_kimi_code_roots_on_both_membership_hosts() {
        for host in ["api.kimi.com", "api.kimi.ai"] {
            assert!(
                root_base_url_belongs_to_non_deepseek_provider(&format!(
                    "https://{host}/coding/v1"
                )),
                "https://{host}/coding/v1 belongs to a non-DeepSeek vendor and must be cleared"
            );
        }
        assert!(root_base_url_belongs_to_non_deepseek_provider(
            "https://api.moonshot.cn/v1"
        ));
        assert!(!root_base_url_belongs_to_non_deepseek_provider(
            "https://api.deepseek.com/v1"
        ));
        assert!(!root_base_url_belongs_to_non_deepseek_provider(
            "https://gateway.example/v1"
        ));
    }

    /// Every rung keeps its own label and round-trips through it, and only
    /// the guesses read as unverified.  Two rungs sharing a label would let a
    /// guess be displayed as evidence.
    #[test]
    fn every_context_window_rung_round_trips_its_own_label() {
        let mut seen = Vec::new();
        for source in ContextWindowSource::ALL {
            let label = source.label();
            assert!(!label.is_empty(), "{source:?} must carry a label");
            assert!(
                !seen.contains(&label),
                "{source:?} reuses the label {label}"
            );
            seen.push(label);
            assert_eq!(ContextWindowSource::from_label(label), Some(source));
            assert_eq!(
                source.is_verified(),
                !matches!(
                    source,
                    ContextWindowSource::Fallback | ContextWindowSource::NameSuffixHint
                ),
                "{source:?} misreports whether its window rests on route evidence"
            );
            assert_eq!(
                source.honesty_suffix(),
                if source.is_verified() {
                    ""
                } else {
                    " (unverified)"
                },
                "{source:?} must mark every guess it renders"
            );
        }
        assert_eq!(ContextWindowSource::from_label("configured "), None);
    }

    /// #5441: a window parsed from an `_Nk` model-name suffix is its own
    /// unverified rung — optimistic, unlike the conservative fallback — and
    /// any concrete fact about the route still beats it.
    #[test]
    fn name_suffix_hint_is_its_own_unverified_rung_below_catalog() {
        let resolved = resolve_context_window(ApiProvider::Custom, "qwen3-32b-256k", None, None);

        assert_eq!(resolved.tokens, 256_000);
        assert_eq!(resolved.source, ContextWindowSource::NameSuffixHint);
        assert!(!resolved.source.is_verified());
        assert_eq!(resolved.source.label(), "model-name hint");
        assert_eq!(
            resolved.source.display_label(),
            "model-name hint (unverified)"
        );

        // The ladder is positional and the hint sits below catalog data: an
        // offering that describes the same id wins.
        let offering = Some(RouteLimits {
            context_tokens: Some(131_072),
            ..RouteLimits::default()
        });
        let catalog = resolve_context_window(ApiProvider::Custom, "qwen3-32b-256k", offering, None);
        assert_eq!(catalog.tokens, 131_072);
        assert_eq!(catalog.source, ContextWindowSource::Catalog);
        assert!(catalog.source.is_verified());

        // An operator override beats both, exactly as before.
        let configured = resolve_context_window(
            ApiProvider::Custom,
            "qwen3-32b-256k",
            offering,
            Some(1_048_576),
        );
        assert_eq!(configured.source, ContextWindowSource::Configured);
    }

    /// #5239: an id nothing describes must land on the fallback rung and say
    /// so, rather than borrowing the configured rung's authority for a guess.
    #[test]
    fn unknown_model_resolves_to_the_honest_fallback_rung() {
        let resolved =
            resolve_context_window(ApiProvider::Custom, "private-1m-deployment-v9", None, None);

        assert_eq!(resolved.source, ContextWindowSource::Fallback);
        assert_eq!(resolved.source.label(), "fallback");
        assert!(!resolved.source.is_verified());
        assert_eq!(
            resolved.tokens,
            crate::route_budget::route_context_window_tokens(
                ApiProvider::Custom,
                "private-1m-deployment-v9",
                None,
            )
        );
    }

    /// The same unknown id with an operator override is a configured 1M route,
    /// not a 128K one — and the rung must say which of the two it is.
    #[test]
    fn configured_override_outranks_offering_limits_and_the_fallback() {
        let offering = Some(RouteLimits {
            context_tokens: Some(131_072),
            ..RouteLimits::default()
        });

        for limits in [None, offering] {
            let resolved = resolve_context_window(
                ApiProvider::Custom,
                "private-1m-deployment-v9",
                limits,
                Some(1_048_576),
            );
            assert_eq!(resolved.tokens, 1_048_576);
            assert_eq!(resolved.source, ContextWindowSource::Configured);
        }

        let catalog = resolve_context_window(
            ApiProvider::Custom,
            "private-1m-deployment-v9",
            offering,
            None,
        );
        assert_eq!(catalog.tokens, 131_072);
        assert_eq!(catalog.source, ContextWindowSource::Catalog);
    }

    /// A zero or absent override is not a configuration decision; it must not
    /// promote a guess to the configured rung.
    #[test]
    fn empty_override_and_empty_offering_stay_on_the_fallback_rung() {
        for (limits, over) in [
            (None, Some(0)),
            (
                Some(RouteLimits {
                    context_tokens: Some(0),
                    ..RouteLimits::default()
                }),
                None,
            ),
        ] {
            assert_eq!(
                resolve_context_window(
                    ApiProvider::Custom,
                    "private-1m-deployment-v9",
                    limits,
                    over
                )
                .source,
                ContextWindowSource::Fallback
            );
        }
    }

    #[test]
    fn resolved_runtime_route_keeps_large_config_off_async_stacks() {
        assert!(
            std::mem::size_of::<ResolvedRuntimeRoute>() <= 1024,
            "resolved routes cross several async boundaries and must keep Config boxed"
        );
        assert!(
            std::mem::size_of::<ResolvedRuntimeRoute>() < std::mem::size_of::<Config>(),
            "resolved routes must remain smaller than their scoped Config payload"
        );
    }

    #[test]
    fn provider_route_preflight_missing_key_error_surfaces_reason_and_auth_step() {
        let err = anyhow::anyhow!(
            "Custom provider 'lm-studio' API key not found. Run 'codewhale auth set --provider custom'."
        );
        let formatted = format_provider_route_preflight_error("lm-studio", "local-model", &err);

        assert!(formatted.starts_with("Custom provider 'lm-studio' API key not found."));
        assert!(formatted.contains("Failed to configure provider route lm-studio / local-model."));
        assert!(formatted.contains(
            "Next step: Run /auth or /provider setup lm-studio to configure credentials."
        ));
    }

    #[test]
    fn provider_route_preflight_codex_oauth_errors_surface_the_right_next_step() {
        let missing = anyhow::anyhow!("OpenAI Codex OAuth credentials are unavailable.");
        let missing_formatted =
            format_provider_route_preflight_error("openai-codex", "gpt-5.6-sol", &missing);
        assert!(missing_formatted.contains(
            "Next step: Run `codewhale auth chatgpt` or /provider setup openai-codex to Sign in with ChatGPT; Codex CLI import remains an explicit alternative."
        ));

        let custom = anyhow::anyhow!(
            "Codex OAuth credentials are only available on the official OpenAI Codex route"
        );
        let custom_formatted =
            format_provider_route_preflight_error("openai-codex", "gpt-5.6-sol", &custom);
        assert!(custom_formatted.contains(
            "Next step: Run /provider setup openai-codex and remove its custom base URL; Codex OAuth only works on the official route."
        ));
    }

    #[test]
    fn provider_route_preflight_tls_error_surfaces_route_and_setup_step() {
        let err = anyhow::anyhow!(
            "TLS certificate verification cannot be disabled for provider custom; configure SSL_CERT_FILE with a trusted custom CA bundle instead"
        );
        let formatted = format_provider_route_preflight_error("lm-studio", "local-model", &err);

        assert!(
            formatted
                .starts_with("TLS certificate verification cannot be disabled for provider custom")
        );
        assert!(formatted.contains("Failed to configure provider route lm-studio / local-model."));
        assert!(
            formatted
                .contains("Next step: Run /provider setup lm-studio to fix base URL/TLS settings.")
        );
    }

    #[test]
    fn codex_route_uses_fresh_account_context_and_drops_api_only_limits() {
        let _lock = crate::test_support::lock_test_env();
        let codex_home = tempfile::tempdir().expect("Codex home");
        let _home = crate::test_support::EnvVarGuard::set("CODEX_HOME", codex_home.path());
        std::fs::write(
            codex_home.path().join("models_cache.json"),
            serde_json::to_vec(&serde_json::json!({
                "fetched_at": chrono::Utc::now(),
                "models": [{
                    "slug": crate::config::DEFAULT_OPENAI_CODEX_MODEL,
                    "priority": 1,
                    "context_window": 128000,
                    "supported_reasoning_levels": [{"effort": "high"}]
                }]
            }))
            .expect("serialize cache"),
        )
        .expect("write cache");

        let candidate = resolve_route_candidate(
            ApiProvider::OpenaiCodex,
            Some(crate::config::DEFAULT_OPENAI_CODEX_MODEL),
            None,
            None,
            None,
        )
        .expect("Codex route");

        assert_eq!(candidate.limits().context_tokens, Some(128_000));
        assert_eq!(candidate.limits().input_tokens, None);
        assert_eq!(candidate.limits().output_tokens, None);
        assert_eq!(
            crate::route_budget::route_context_window_tokens(
                ApiProvider::OpenaiCodex,
                crate::config::DEFAULT_OPENAI_CODEX_MODEL,
                Some(candidate.limits()),
            ),
            128_000
        );
    }

    #[test]
    fn codex_switch_without_saved_model_prefers_fresh_roster_head() {
        // #5034: switching to openai-codex with no saved model must land on
        // the roster's current flagship, not the static seed constant.
        let _lock = crate::test_support::lock_test_env();
        let codex_home = tempfile::tempdir().expect("Codex home");
        let _home = crate::test_support::EnvVarGuard::set("CODEX_HOME", codex_home.path());
        std::fs::write(
            codex_home.path().join("models_cache.json"),
            serde_json::to_vec(&serde_json::json!({
                "fetched_at": chrono::Utc::now(),
                "models": [
                    {"slug": "gpt-test-flagship", "priority": 1, "context_window": 256000},
                    {"slug": crate::config::DEFAULT_OPENAI_CODEX_MODEL, "priority": 7}
                ]
            }))
            .expect("serialize cache"),
        )
        .expect("write cache");

        let config = crate::config::Config::default();
        let route = resolve_runtime_route(&config, ApiProvider::OpenaiCodex, None)
            .expect("codex route resolves");
        assert_eq!(route.model, "gpt-test-flagship");

        // An explicit selector or saved provider model still wins.
        let explicit = resolve_runtime_route(
            &config,
            ApiProvider::OpenaiCodex,
            Some(crate::config::DEFAULT_OPENAI_CODEX_MODEL),
        )
        .expect("explicit codex route resolves");
        assert_eq!(explicit.model, crate::config::DEFAULT_OPENAI_CODEX_MODEL);
    }

    #[test]
    fn opencode_go_kimi_k3_route_uses_1m_context() {
        // OpenCode Go may not own a models.dev row for kimi-k3; capability and
        // budget resolution still must use the 1M K3 contract, never the 128K
        // legacy fallback or the 131K max-output field.
        let cap = crate::config::provider_capability(ApiProvider::OpencodeGo, "kimi-k3");
        assert_eq!(cap.context_window, 1_048_576);
        assert_eq!(cap.max_output, Some(131_072));
        assert_ne!(Some(cap.context_window), cap.max_output);

        let candidate =
            resolve_route_candidate(ApiProvider::OpencodeGo, Some("kimi-k3"), None, None, None)
                .expect("OpenCode Go Kimi K3 route");
        assert_eq!(candidate.wire_model_id().as_str(), "kimi-k3");
        // Prefer catalog/route limits when present; otherwise the capability
        // path above is the source of truth for picker/budget display.
        if let Some(ctx) = candidate.limits().context_tokens {
            assert_eq!(ctx, 1_048_576);
        } else {
            assert_eq!(
                crate::route_budget::route_context_window_tokens(
                    ApiProvider::OpencodeGo,
                    "kimi-k3",
                    Some(candidate.limits()),
                ),
                1_048_576
            );
        }
    }

    #[test]
    fn direct_moonshot_k3_route_uses_documented_1m_limits_with_provenance() {
        let candidate =
            resolve_route_candidate(ApiProvider::Moonshot, Some("kimi-k3"), None, None, None)
                .expect("Moonshot Kimi K3 route");

        assert_eq!(candidate.wire_model_id().as_str(), "kimi-k3");
        assert_eq!(candidate.limits().context_tokens, Some(1_048_576));
        assert_eq!(candidate.limits().output_tokens, Some(1_048_576));
        assert!(candidate.applied_limit_overrides().contains(
            &codewhale_config::route::SourcedLimitOverride {
                field: codewhale_config::route::LimitField::OutputTokens,
                value: Some(1_048_576),
                source: codewhale_config::route::OverrideSource::DocumentedRouteOutputMaximum,
            }
        ));
        assert_eq!(
            crate::route_budget::route_context_window_tokens(
                ApiProvider::Moonshot,
                "kimi-k3",
                Some(candidate.limits()),
            ),
            1_048_576
        );
        assert_eq!(
            crate::route_budget::effective_max_output_tokens_for_route(
                ApiProvider::Moonshot,
                "kimi-k3",
                Some(candidate.limits()),
            ),
            65_536,
            "the documented catalogue output ceiling remains a ceiling; the safe default request must not reserve it in full"
        );
    }

    #[test]
    fn kimi_code_bare_k3_keeps_tier_safe_floor_not_legacy_128k() {
        // Bare `k3` membership context is plan-tier dependent (256K on lower
        // tiers, up to 1M on higher ones), so the static route baseline stays
        // the safe floor. Higher entitlements come from an explicit provider
        // `context_window` override — never from assuming the top tier, and
        // never from the 128K legacy default.
        let candidate = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            Some(crate::config::DEFAULT_KIMI_CODE_BASE_URL.to_string()),
            None,
        )
        .expect("Kimi Code K3 route");

        assert_eq!(candidate.wire_model_id().as_str(), "k3");
        assert_eq!(candidate.limits().context_tokens, Some(262_144));
        // Output remains a conservative generic default because the
        // membership API does not publish a distinct maximum. Never project
        // it as context or inherit the direct-platform 1M maximum.
        assert_ne!(
            candidate.limits().context_tokens,
            candidate.limits().output_tokens
        );
        assert_eq!(
            crate::config::provider_capability(
                ApiProvider::Moonshot,
                crate::config::KIMI_CODE_K3_MODEL
            )
            .context_window,
            262_144
        );
        assert_ne!(candidate.limits().output_tokens, Some(1_048_576));
    }

    #[test]
    fn kimi_code_context_resolution_records_precedence_and_rejects_bad_metadata() {
        let base = Some(crate::config::DEFAULT_KIMI_CODE_BASE_URL.to_string());
        let static_floor = resolve_route_candidate_with_context_metadata(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            base.clone(),
            None,
            None,
            None,
        )
        .expect("Kimi Code route");
        assert_eq!(static_floor.context_window.tokens, 262_144);
        assert_eq!(
            static_floor.context_window.source,
            ContextWindowSource::StaticKimiCodeSafeFloor
        );

        let configured = resolve_route_candidate_with_context_metadata(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            base.clone(),
            Some(1_048_576),
            Some(ProviderReportedKimiCodeContext {
                context_tokens: 1_048_576,
                observed_at: Utc::now(),
            }),
            None,
        )
        .expect("configured route");
        assert_eq!(configured.context_window.tokens, 1_048_576);
        assert_eq!(
            configured.context_window.source,
            ContextWindowSource::Configured
        );

        let reported = resolve_route_candidate_with_context_metadata(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            base.clone(),
            None,
            Some(ProviderReportedKimiCodeContext {
                context_tokens: 1_048_576,
                observed_at: Utc::now(),
            }),
            None,
        )
        .expect("fresh documented provider metadata");
        assert_eq!(reported.context_window.tokens, 1_048_576);
        assert_eq!(
            reported.context_window.source,
            ContextWindowSource::ProviderReported
        );

        let stale = resolve_route_candidate_with_context_metadata(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            base,
            None,
            Some(ProviderReportedKimiCodeContext {
                context_tokens: 1_048_576,
                observed_at: Utc::now() - Duration::hours(25),
            }),
            None,
        )
        .expect("stale metadata falls back safely");
        assert_eq!(
            stale.context_window.source,
            ContextWindowSource::StaticKimiCodeSafeFloor
        );

        let generic_err = resolve_route_candidate_with_context_metadata(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            Some(crate::config::DEFAULT_MOONSHOT_BASE_URL.to_string()),
            None,
            Some(ProviderReportedKimiCodeContext {
                context_tokens: 1_048_576,
                observed_at: Utc::now(),
            }),
            None,
        )
        .expect_err("bare k3 is rejected on the direct Moonshot endpoint (#4687)");
        assert!(
            generic_err.contains("kimi-k3"),
            "error should guide the user to kimi-k3: {generic_err}"
        );
    }

    #[test]
    fn kimi_code_k3_context_override_wins_over_conservative_baseline() {
        let candidate = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            Some(crate::config::DEFAULT_KIMI_CODE_BASE_URL.to_string()),
            Some(1_048_576),
        )
        .expect("Kimi Code K3 route");

        assert_eq!(
            candidate.wire_model_id().as_str(),
            crate::config::KIMI_CODE_K3_MODEL,
            "the 1M entitlement changes limits, never the provider wire id"
        );
        assert!(crate::config::is_exact_kimi_code_bare_k3_route(
            ApiProvider::Moonshot,
            &candidate.endpoint().base_url,
            candidate.wire_model_id().as_str(),
        ));
        assert_eq!(candidate.limits().context_tokens, Some(1_048_576));
    }

    /// The K3.1 family inherits the K3 route-limit facts with the same
    /// provenance: the direct spellings get the documented 1M output maximum
    /// (endpoint-aware override), and the membership spellings ride the
    /// plan safe floor — with a fresh 1M entitlement report winning and a
    /// stale one falling back, exactly like bare `k3`.
    #[test]
    fn kimi_k31_routes_inherit_the_k3_documented_limits_with_provenance() {
        let direct = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("kimi-k3.1-pro"),
            None,
            None,
            None,
        )
        .expect("Moonshot K3.1 direct route");
        // The bundled catalog the config resolver reads is still K3-era, so
        // the context may arrive absent here — the capability path (the
        // model-facts rows) is then the source of truth for budget/display,
        // same doctrine as the OpenCode Go route above.
        if let Some(ctx) = direct.limits().context_tokens {
            assert_eq!(ctx, 1_048_576);
        } else {
            assert_eq!(
                crate::route_budget::route_context_window_tokens(
                    ApiProvider::Moonshot,
                    "kimi-k3.1-pro",
                    Some(direct.limits()),
                ),
                1_048_576
            );
        }
        assert_eq!(direct.limits().output_tokens, Some(1_048_576));
        assert!(direct.applied_limit_overrides().contains(
            &codewhale_config::route::SourcedLimitOverride {
                field: codewhale_config::route::LimitField::OutputTokens,
                value: Some(1_048_576),
                source: codewhale_config::route::OverrideSource::DocumentedRouteOutputMaximum,
            }
        ));

        let base = Some(crate::config::DEFAULT_KIMI_CODE_BASE_URL.to_string());
        for spelling in ["k3.1-pro", "k3.1-pro-highspeed"] {
            let floor = resolve_route_candidate_with_context_metadata(
                ApiProvider::Moonshot,
                Some(spelling),
                None,
                base.clone(),
                None,
                None,
                None,
            )
            .expect("membership K3.1 route");
            assert_eq!(floor.context_window.tokens, 262_144, "{spelling}");
            assert_eq!(
                floor.context_window.source,
                ContextWindowSource::StaticKimiCodeSafeFloor,
                "{spelling}"
            );

            let reported = resolve_route_candidate_with_context_metadata(
                ApiProvider::Moonshot,
                Some(spelling),
                None,
                base.clone(),
                None,
                Some(ProviderReportedKimiCodeContext {
                    context_tokens: 1_048_576,
                    observed_at: Utc::now(),
                }),
                None,
            )
            .expect("fresh documented provider metadata");
            assert_eq!(reported.context_window.tokens, 1_048_576, "{spelling}");
            assert_eq!(
                reported.context_window.source,
                ContextWindowSource::ProviderReported,
                "{spelling}"
            );

            let stale = resolve_route_candidate_with_context_metadata(
                ApiProvider::Moonshot,
                Some(spelling),
                None,
                base.clone(),
                None,
                Some(ProviderReportedKimiCodeContext {
                    context_tokens: 1_048_576,
                    observed_at: Utc::now() - Duration::hours(25),
                }),
                None,
            )
            .expect("stale metadata falls back safely");
            assert_eq!(
                stale.context_window.source,
                ContextWindowSource::StaticKimiCodeSafeFloor,
                "{spelling}"
            );
        }
    }

    #[test]
    fn kimi_code_rejects_claude_only_k3_1m_alias_for_selected_and_saved_models() {
        for (selected, saved) in [(Some("k3[1m]"), None), (None, Some("k3[1m]"))] {
            let error = resolve_route_candidate(
                ApiProvider::Moonshot,
                selected,
                saved,
                Some(crate::config::DEFAULT_KIMI_CODE_BASE_URL.to_string()),
                None,
            )
            .expect_err("Claude Code's context hint is not a Kimi Code API model id");

            assert!(error.contains("model = \"k3\""), "{error}");
            assert!(error.contains("context_window = 1048576"), "{error}");
            assert!(error.contains("plan includes 1M context"), "{error}");
            assert!(error.contains("262144 safe default"), "{error}");
        }
    }

    #[test]
    fn k3_route_rejects_cross_paired_model_ids_and_allows_canonical_pairs() {
        use crate::config::{
            DEFAULT_KIMI_CODE_BASE_URL, DEFAULT_MOONSHOT_BASE_URL, KIMI_CODE_K3_MODEL,
            MOONSHOT_KIMI_K3_MODEL, moonshot_k3_route_display_name,
            validate_kimi_code_api_model_id,
        };

        // Canonical pairs succeed.
        validate_kimi_code_api_model_id(
            ApiProvider::Moonshot,
            DEFAULT_KIMI_CODE_BASE_URL,
            KIMI_CODE_K3_MODEL,
        )
        .expect("kimi code + k3");
        validate_kimi_code_api_model_id(
            ApiProvider::Moonshot,
            DEFAULT_MOONSHOT_BASE_URL,
            MOONSHOT_KIMI_K3_MODEL,
        )
        .expect("direct + kimi-k3");

        // Trailing slash normalization still enforces.
        let err = validate_kimi_code_api_model_id(
            ApiProvider::Moonshot,
            "https://api.kimi.com/coding/v1/",
            "kimi-k3",
        )
        .expect_err("kimi code + kimi-k3");
        assert!(err.contains("k3"), "{err}");
        assert!(err.contains("kimi-k3"), "{err}");

        let err = validate_kimi_code_api_model_id(
            ApiProvider::Moonshot,
            "https://api.moonshot.ai/v1/",
            "k3",
        )
        .expect_err("direct + k3");
        assert!(err.contains("kimi-k3"), "{err}");

        // Custom gateway is not rejected for either model id.
        validate_kimi_code_api_model_id(
            ApiProvider::Moonshot,
            "https://gateway.example.com/v1",
            "k3",
        )
        .expect("custom + k3");
        validate_kimi_code_api_model_id(
            ApiProvider::Moonshot,
            "https://gateway.example.com/v1",
            "kimi-k3",
        )
        .expect("custom + kimi-k3");

        // Runtime resolve fails closed the same way.
        let err = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("kimi-k3"),
            None,
            Some(DEFAULT_KIMI_CODE_BASE_URL.to_string()),
            None,
        )
        .expect_err("resolve kimi code + kimi-k3");
        assert!(err.contains("k3"), "{err}");

        let err = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            Some(DEFAULT_MOONSHOT_BASE_URL.to_string()),
            None,
        )
        .expect_err("resolve direct + k3");
        assert!(err.contains("kimi-k3"), "{err}");

        assert_eq!(
            moonshot_k3_route_display_name(DEFAULT_KIMI_CODE_BASE_URL, "k3"),
            Some("Kimi Code membership / k3")
        );
        assert_eq!(
            moonshot_k3_route_display_name(DEFAULT_MOONSHOT_BASE_URL, "kimi-k3"),
            Some("Moonshot direct / kimi-k3")
        );
        // The K3.1 family gets its own family labels instead of falling off
        // the route-header display entirely.
        assert_eq!(
            moonshot_k3_route_display_name(DEFAULT_KIMI_CODE_BASE_URL, "k3.1-pro"),
            Some("Kimi Code membership / k3.1")
        );
        assert_eq!(
            moonshot_k3_route_display_name("https://api.moonshot.cn/v1", "kimi-k3.1-pro"),
            Some("Moonshot direct / kimi-k3.1")
        );
    }

    #[test]
    fn kimi_code_k3_baseline_does_not_leak_to_other_moonshot_routes() {
        let kimi_code_endpoint = Some(crate::config::DEFAULT_KIMI_CODE_BASE_URL.to_string());
        let direct_moonshot = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some(crate::config::MOONSHOT_KIMI_K3_MODEL),
            None,
            Some(crate::config::DEFAULT_MOONSHOT_BASE_URL.to_string()),
            None,
        )
        .expect("direct Moonshot K3 route");
        assert_eq!(direct_moonshot.limits().context_tokens, Some(1_048_576));

        // Bare k3 on the direct platform endpoint is fail-closed (#4687).
        let generic_err = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("k3"),
            None,
            Some(crate::config::DEFAULT_MOONSHOT_BASE_URL.to_string()),
            None,
        )
        .expect_err("bare k3 on direct Moonshot must fail closed");
        assert!(generic_err.contains("kimi-k3"), "{generic_err}");

        // A non-K3 direct model must not inherit the Kimi Code 262k floor.
        let generic_moonshot = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some("moonshot-v1-128k"),
            None,
            Some(crate::config::DEFAULT_MOONSHOT_BASE_URL.to_string()),
            None,
        )
        .expect("generic Moonshot route");
        assert_ne!(generic_moonshot.limits().context_tokens, Some(262_144));

        let kimi_code_default = resolve_route_candidate(
            ApiProvider::Moonshot,
            Some(crate::config::DEFAULT_KIMI_CODE_MODEL),
            None,
            kimi_code_endpoint,
            None,
        )
        .expect("Kimi Code default route");
        assert_ne!(kimi_code_default.limits().context_tokens, Some(262_144));
    }

    #[test]
    fn runtime_route_without_model_uses_target_provider_default() {
        let config = Config {
            provider: Some("openrouter".to_string()),
            providers: Some(ProvidersConfig {
                openrouter: ProviderConfig {
                    model: Some("deepseek/deepseek-v4-pro".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        let route = resolve_runtime_route(&config, ApiProvider::Zai, None)
            .expect("target provider default should resolve");

        assert_eq!(route.model, DEFAULT_ZAI_MODEL);
        assert_eq!(route.config.provider.as_deref(), Some("zai"));
        assert_eq!(
            route
                .config
                .providers
                .as_ref()
                .and_then(|providers| providers.zai.model.as_deref()),
            Some(DEFAULT_ZAI_MODEL)
        );
        assert_eq!(
            route
                .config
                .providers
                .as_ref()
                .and_then(|providers| providers.openrouter.model.as_deref()),
            Some("deepseek/deepseek-v4-pro")
        );
    }

    #[test]
    fn runtime_route_rejects_foreign_direct_model_before_config_snapshot() {
        let config = Config {
            provider: Some("deepseek".to_string()),
            providers: Some(ProvidersConfig {
                deepseek: ProviderConfig {
                    model: Some(DEFAULT_TEXT_MODEL.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = resolve_runtime_route(&config, ApiProvider::Zai, Some("deepseek-v4-pro"))
            .expect_err("foreign direct-provider model should reject");

        assert!(err.contains("not served by direct provider zai"));
        assert_eq!(config.provider.as_deref(), Some("deepseek"));
        assert_eq!(
            config
                .providers
                .as_ref()
                .and_then(|providers| providers.zai.model.as_deref()),
            None
        );
    }

    #[test]
    fn unpinned_spawn_route_is_conservative_and_returns_exact_wire_id() {
        let err = resolve_unpinned_model_candidate(
            ApiProvider::Moonshot,
            "deepseek-v4-pro",
            ApiProvider::Moonshot.default_base_url(),
        )
        .expect_err("official Moonshot cannot inherit a DeepSeek-owned pin");
        assert!(err.contains("deepseek-v4-pro"), "names model: {err}");
        assert!(err.contains("moonshot"), "names route: {err}");
        assert!(err.contains("deepseek"), "names owner: {err}");

        let openrouter = resolve_unpinned_model_candidate(
            ApiProvider::Openrouter,
            "deepseek-v4-pro",
            ApiProvider::Openrouter.default_base_url(),
        )
        .expect("aggregator alias should resolve offline");
        assert_eq!(
            openrouter.wire_model_id().as_str(),
            crate::config::DEFAULT_OPENROUTER_MODEL,
        );

        let vllm = resolve_unpinned_model_candidate(
            ApiProvider::Vllm,
            "deepseek-v4-pro",
            ApiProvider::Vllm.default_base_url(),
        )
        .expect("local runtime model ids stay provider-authoritative");
        assert!(!vllm.wire_model_id().as_str().is_empty());

        let custom = resolve_unpinned_model_candidate(
            ApiProvider::Moonshot,
            "deepseek-v4-pro",
            "https://gateway.example.test/v1",
        )
        .expect("a custom endpoint owns its model namespace");
        assert_eq!(custom.wire_model_id().as_str(), "deepseek-v4-pro");
    }

    fn custom_config(base_url: &str, model: &str) -> Config {
        let mut custom = std::collections::HashMap::new();
        custom.insert(
            "my_thing".to_string(),
            ProviderConfig {
                kind: Some("openai-compatible".to_string()),
                base_url: Some(base_url.to_string()),
                model: Some(model.to_string()),
                api_key_env: Some("EXAMPLE_API_KEY".to_string()),
                ..Default::default()
            },
        );
        Config {
            provider: Some("my_thing".to_string()),
            providers: Some(ProvidersConfig {
                custom,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn custom_provider_resolves_to_custom_endpoint_and_verbatim_model() {
        use codewhale_config::route::RequestProtocol;

        let config = custom_config("https://api.example.com/v1", "vendor/custom-model-v1");
        let route = resolve_runtime_route(&config, ApiProvider::Custom, None)
            .expect("custom provider should resolve");

        // Endpoint + model come from the named table; the prefixed model id is
        // preserved verbatim as the wire id (no provider-prefix sniffing).
        assert_eq!(
            route.candidate.endpoint().base_url,
            "https://api.example.com/v1"
        );
        assert_eq!(
            route.candidate.wire_model_id().as_str(),
            "vendor/custom-model-v1"
        );
        assert_eq!(route.model, "vendor/custom-model-v1");
        assert_eq!(route.candidate.protocol(), RequestProtocol::ChatCompletions);
        // HTTPS endpoint: route is valid with no insecure-http advisory.
        assert!(route.candidate.validation().ok);
        assert!(route.candidate.validation().messages.is_empty());
        // The selected provider name is preserved (not overwritten with "custom").
        assert_eq!(route.config.provider.as_deref(), Some("my_thing"));
    }

    #[test]
    fn custom_provider_context_window_overrides_unknown_route_limit() {
        let mut custom = std::collections::HashMap::new();
        custom.insert(
            "dashscope".to_string(),
            ProviderConfig {
                kind: Some("openai-compatible".to_string()),
                base_url: Some("https://dashscope.example.com/compatible-mode/v1".to_string()),
                model: Some("qwen3.7".to_string()),
                context_window: Some(1_000_000),
                api_key_env: Some("DASHSCOPE_API_KEY".to_string()),
                ..Default::default()
            },
        );
        let config = Config {
            provider: Some("dashscope".to_string()),
            providers: Some(ProvidersConfig {
                custom,
                ..Default::default()
            }),
            ..Config::default()
        };

        let route = resolve_runtime_route(&config, ApiProvider::Custom, None)
            .expect("custom route should resolve");

        assert_eq!(route.model, "qwen3.7");
        assert_eq!(route.candidate.limits().context_tokens, Some(1_000_000));
    }

    #[test]
    fn custom_provider_http_non_loopback_fires_insecure_advisory() {
        let config = custom_config("http://gpu.internal.example:8000/v1", "custom-model-v1");
        let route = resolve_runtime_route(&config, ApiProvider::Custom, None)
            .expect("custom http provider should resolve");

        // Advisory only: the route still validates (ok == true) but warns that
        // credentials would be sent in plaintext over a non-loopback http URL.
        assert!(route.candidate.validation().ok);
        assert!(
            route
                .candidate
                .validation()
                .messages
                .iter()
                .any(|message| message.contains("insecure http")),
            "expected insecure-http advisory, got {:?}",
            route.candidate.validation().messages
        );
        assert_eq!(
            route.candidate.endpoint().base_url,
            "http://gpu.internal.example:8000/v1"
        );
    }

    #[test]
    fn forkguard_embedding_route_limits_preserve_wire_alias() {
        let config = Config {
            provider: Some("vllm".to_string()),
            providers: Some(ProvidersConfig {
                vllm: ProviderConfig {
                    base_url: Some("http://127.0.0.1:8000/v1".to_string()),
                    model: Some("local-wire-alias".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let host_limits = RouteLimits {
            context_tokens: Some(262_144),
            input_tokens: Some(237_568),
            output_tokens: Some(24_576),
        };
        let route = resolve_runtime_route_with_limits(
            &config,
            ApiProvider::Vllm,
            Some("local-wire-alias"),
            host_limits,
        )
        .expect("embedding route with explicit limits");

        assert_eq!(route.model(), "local-wire-alias");
        assert_eq!(route.candidate.limits(), host_limits);
        assert_eq!(
            route.context_window,
            ContextWindowResolution {
                tokens: 262_144,
                source: ContextWindowSource::EmbeddingHost,
            }
        );
        let host_overrides = route
            .candidate
            .applied_limit_overrides()
            .iter()
            .filter(|item| item.source == OverrideSource::EmbeddingHost)
            .count();
        assert_eq!(host_overrides, 3);
    }
}

/// The named-custom table's per-config `wire` dialect must reach the runtime
/// route candidate: `resolve_runtime_route` is the per-turn authority, and
/// the client it binds reads `candidate.protocol()`. A `wire = "responses"`
/// table therefore resolves a Responses candidate (Pinvou PR #625), an
/// `anthropic` table a Messages candidate, and absent/`chat` keep the
/// backward-compatible Chat Completions default.
#[cfg(test)]
mod custom_wire_override_tests {
    use super::*;
    use crate::config::{ProviderConfig, ProvidersConfig};

    #[test]
    fn forkguard_named_table_wire_responses_reaches_the_runtime_candidate() {
        let _env_lock = crate::test_support::lock_test_env();
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("responses"),
            "https://api.openai.com/v1",
            "test-key",
            "gpt-6-sol",
        );
        let route = resolve_runtime_route(&config, ApiProvider::Custom, Some("gpt-6-sol"))
            .expect("named table resolves");
        assert_eq!(
            route.candidate.protocol(),
            WireFormat::Responses,
            "the per-turn candidate must carry the table's Responses wire"
        );
        assert_eq!(
            route.candidate.endpoint().base_url,
            "https://api.openai.com/v1"
        );
        assert_eq!(route.candidate.wire_model_id().as_str(), "gpt-6-sol");
        assert_eq!(route.candidate.endpoint().endpoint_key, "responses");
    }

    #[test]
    fn wire_selected_dual_wire_routes_skip_the_models_probe_route_aware() {
        let config = |wire: Option<&str>, base_url: &str| crate::config::Config {
            provider: Some("minimax".to_string()),
            providers: Some(crate::config::ProvidersConfig {
                minimax: crate::config::ProviderConfig {
                    wire: wire.map(str::to_string),
                    base_url: Some(base_url.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        // Route-awareness: a wire-selected table skips the chat-auth /models
        // probe at ANY explicit URL, not just the vendor hosts (the round-1
        // URL-sniffing shape missed explicit endpoints entirely).
        assert!(
            crate::client::wire_selected_dual_wire_route_skips_models_probe(
                &config(Some("anthropic"), "https://gateway.example/anthropic"),
                ApiProvider::Minimax
            )
        );
        assert!(
            crate::client::wire_selected_dual_wire_route_skips_models_probe(
                &config(Some("anthropic"), crate::config::DEFAULT_MINIMAX_BASE_URL),
                ApiProvider::Minimax
            )
        );
        // A chat-bound table pointed at a vendor URL still probes (and fails
        // honestly) instead of being silently skipped.
        assert!(
            !crate::client::wire_selected_dual_wire_route_skips_models_probe(
                &config(None, crate::config::DEFAULT_MINIMAX_ANTHROPIC_BASE_URL),
                ApiProvider::Minimax
            )
        );
        assert!(
            !crate::client::wire_selected_dual_wire_route_skips_models_probe(
                &config(Some("responses"), "https://gateway.example/anthropic"),
                ApiProvider::Minimax
            )
        );
        // Legacy Messages identities keep their existing routed probe: their
        // default wire format is already AnthropicMessages, so the verifier
        // builds the correct headers and `/anthropic/v1/models` is a real
        // endpoint. Skipping them would accept bad keys unverified.
        for provider in [
            ApiProvider::MinimaxAnthropic,
            ApiProvider::ModelstudioTokenPlanAnthropic,
            ApiProvider::ModelstudioCodingPlanAnthropic,
        ] {
            assert!(
                !crate::client::wire_selected_dual_wire_route_skips_models_probe(
                    &crate::config::Config::default(),
                    provider
                ),
                "{provider:?}: legacy Messages identity must keep probing /models"
            );
        }
        assert!(
            !crate::client::wire_selected_dual_wire_route_skips_models_probe(
                &crate::config::Config::default(),
                ApiProvider::Custom
            )
        );
    }

    #[test]
    fn forkguard_named_table_wire_anthropic_reaches_the_runtime_candidate() {
        let _env_lock = crate::test_support::lock_test_env();
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("anthropic"),
            "https://relay.example.test/v1",
            "test-key",
            "claude-sonnet",
        );
        let route = resolve_runtime_route(&config, ApiProvider::Custom, Some("claude-sonnet"))
            .expect("named table resolves");
        assert_eq!(route.candidate.protocol(), WireFormat::AnthropicMessages);
        assert_eq!(route.candidate.endpoint().endpoint_key, "messages");
    }

    #[test]
    fn forkguard_named_table_without_wire_keeps_the_chat_default() {
        let _env_lock = crate::test_support::lock_test_env();
        for wire in [None, Some("chat")] {
            let config = crate::test_support::custom_named_table_config(
                "pinvou_responses",
                wire,
                "https://relay.example.test/v1",
                "test-key",
                "vendor-model",
            );
            let route = resolve_runtime_route(&config, ApiProvider::Custom, Some("vendor-model"))
                .expect("named table resolves");
            assert_eq!(
                route.candidate.protocol(),
                WireFormat::ChatCompletions,
                "wire {wire:?} keeps the static Chat default"
            );
        }
    }

    /// A typo'd dialect (`wire = "respones"`) must degrade to the legacy
    /// Chat default, not fail the config and not half-resolve to another
    /// wire. Pinned so the silent-degrade contract in the shared dialect
    /// parser stays deliberate.
    #[test]
    fn forkguard_named_table_unrecognized_wire_keeps_the_chat_default() {
        let _env_lock = crate::test_support::lock_test_env();
        let config = crate::test_support::custom_named_table_config(
            "pinvou_responses",
            Some("respones"),
            "https://relay.example.test/v1",
            "test-key",
            "vendor-model",
        );
        assert_eq!(custom_wire_override_for(&config), None);
        let route = resolve_runtime_route(&config, ApiProvider::Custom, Some("vendor-model"))
            .expect("named table resolves");
        assert_eq!(route.candidate.protocol(), WireFormat::ChatCompletions);
    }

    /// Build one config carrying two named custom tables: the ambient
    /// selection (`config.provider`) and a second table a persisted identity
    /// can pin. Each table has a distinct base URL so the test can prove the
    /// wire came from the same table as the endpoint.
    fn two_table_config(ambient: (&str, Option<&str>), pinned: (&str, Option<&str>)) -> Config {
        let table = |name: &str, wire: Option<&str>| {
            (
                name.to_string(),
                ProviderConfig {
                    kind: Some("openai-compatible".to_string()),
                    base_url: Some(format!("https://{name}.example.test/v1")),
                    model: Some("shared-model".to_string()),
                    api_key: Some("test-key".to_string()),
                    wire: wire.map(str::to_string),
                    ..ProviderConfig::default()
                },
            )
        };
        let (ambient_name, ambient_wire) = ambient;
        let (pinned_name, pinned_wire) = pinned;
        let custom = [
            table(ambient_name, ambient_wire),
            table(pinned_name, pinned_wire),
        ]
        .into_iter()
        .collect();
        Config {
            provider: Some(ambient_name.to_string()),
            providers: Some(ProvidersConfig {
                custom,
                ..ProvidersConfig::default()
            }),
            ..Config::default()
        }
    }

    /// Direction (i): a thread pinned to a responses-wire table must keep the
    /// override even while the ambient selection is an ordinary chat table.
    /// The override previously read the ambient config, so pinned turns rode
    /// Chat Completions — the exact mis-route this feature fixes.
    #[test]
    fn forkguard_identity_pinned_route_reads_the_pinned_tables_wire() {
        let _env_lock = crate::test_support::lock_test_env();
        let config = two_table_config(
            ("ambient_chat", None),
            ("pinned_responses", Some("responses")),
        );
        let identity = config
            .resolve_persisted_provider_identity(Some("custom"), Some("pinned_responses"))
            .expect("pinned identity resolves");
        let route = resolve_runtime_route_for_identity(&config, &identity, Some("shared-model"))
            .expect("pinned table resolves");
        assert_eq!(
            route.candidate.protocol(),
            WireFormat::Responses,
            "the pinned table's wire, not the ambient table's"
        );
        assert_eq!(route.candidate.endpoint().endpoint_key, "responses");
        assert_eq!(
            route.candidate.endpoint().base_url,
            "https://pinned_responses.example.test/v1",
            "wire and endpoint must come from the same table"
        );
    }

    /// Direction (ii): an ambient responses-wire selection must not wire its
    /// protocol onto a pinned chat-only relay. The override previously read
    /// the ambient config, so reload/restore installed a Responses candidate
    /// for a `{base}/chat/completions` endpoint — a regression against the
    /// static-policy base for every multi-table setup.
    #[test]
    fn forkguard_ambient_wire_override_does_not_leak_onto_pinned_chat_tables() {
        let _env_lock = crate::test_support::lock_test_env();
        let config = two_table_config(
            ("ambient_responses", Some("responses")),
            ("pinned_chat", None),
        );
        let identity = config
            .resolve_persisted_provider_identity(Some("custom"), Some("pinned_chat"))
            .expect("pinned identity resolves");
        let route = resolve_runtime_route_for_identity(&config, &identity, Some("shared-model"))
            .expect("pinned table resolves");
        assert_eq!(
            route.candidate.protocol(),
            WireFormat::ChatCompletions,
            "a chat-only relay keeps its static wire under a responses ambient selection"
        );
        assert_eq!(
            route.candidate.endpoint().base_url,
            "https://pinned_chat.example.test/v1"
        );
    }

    /// Session restore and per-thread pins resolve through
    /// `resolve_runtime_route_for_identity`, which must re-derive the
    /// wire-selected Messages pair from the identity-scoped table just like
    /// the ambient `resolve_runtime_route`. Pinned for minimax and both Model
    /// Studio plans — the identity path previously had no direct wire pin.
    #[test]
    fn identity_pinned_fixed_dual_wire_routes_resolve_messages_endpoints() {
        let _env_lock = crate::test_support::lock_test_env();
        let _minimax_base = crate::test_support::EnvVarGuard::remove("MINIMAX_BASE_URL");
        let _minimax_anthropic_base =
            crate::test_support::EnvVarGuard::remove("MINIMAX_ANTHROPIC_BASE_URL");
        let _modelstudio_token_base =
            crate::test_support::EnvVarGuard::remove("MODELSTUDIO_TOKEN_PLAN_BASE_URL");
        let _modelstudio_coding_base =
            crate::test_support::EnvVarGuard::remove("MODELSTUDIO_CODING_PLAN_BASE_URL");
        let fixtures = [
            (
                r#"
provider = "minimax"
[providers.minimax]
wire = "anthropic"
api_key = "identity-wire-key"
model = "MiniMax-M3"
"#,
                ApiProvider::Minimax,
                "MiniMax-M3",
                crate::config::DEFAULT_MINIMAX_ANTHROPIC_BASE_URL,
            ),
            (
                r#"
provider = "modelstudio-token-plan"
[providers.modelstudio_token_plan]
wire = "anthropic"
api_key = "identity-wire-key"
model = "qwen3.8-max"
"#,
                ApiProvider::ModelstudioTokenPlan,
                "qwen3.8-max",
                crate::config::MODELSTUDIO_TOKEN_PLAN_ANTHROPIC_BASE_URL,
            ),
            (
                r#"
provider = "modelstudio-coding-plan"
[providers.modelstudio_coding_plan]
wire = "anthropic"
api_key = "identity-wire-key"
model = "qwen3.8-max"
"#,
                ApiProvider::ModelstudioCodingPlan,
                "qwen3.8-max",
                crate::config::MODELSTUDIO_CODING_PLAN_ANTHROPIC_BASE_URL,
            ),
        ];
        for (body, provider, model, expected_url) in fixtures {
            let config: Config = toml::from_str(body).expect("fixed dual-wire config parses");
            let identity = config
                .resolve_persisted_provider_identity(
                    Some(provider.as_str()),
                    Some(provider.as_str()),
                )
                .expect("persisted identity resolves");
            assert_eq!(identity.provider, provider);
            let route = resolve_runtime_route_for_identity(&config, &identity, Some(model))
                .expect("identity-pinned fixed dual-wire route resolves");
            assert_eq!(
                route.candidate.protocol(),
                WireFormat::AnthropicMessages,
                "{provider:?}: identity-pinned restore must keep the Messages wire"
            );
            assert_eq!(route.candidate.endpoint().endpoint_key, "messages");
            assert_eq!(
                route.candidate.endpoint().base_url,
                expected_url,
                "{provider:?}: wire-selected endpoint must match the Messages wire"
            );
        }
    }

    /// An explicit `base_url` always wins over the wire-derived default, even
    /// when it names the family's Chat host. The pair is then Messages at the
    /// configured Chat URL (`wire = "anthropic"` + `base_url =
    /// "https://api.minimax.io/v1"`): a deliberate mismatch that dials the
    /// configured host's `/v1/messages` and fails loudly, rather than silently
    /// rewriting the user's endpoint or quietly dropping back to Chat. The
    /// guided probe skip is route-aware, so it skips here too.
    #[test]
    fn wire_anthropic_with_explicit_chat_host_base_url_keeps_messages_on_configured_url() {
        let _env_lock = crate::test_support::lock_test_env();
        let _minimax_base = crate::test_support::EnvVarGuard::remove("MINIMAX_BASE_URL");
        let _minimax_anthropic_base =
            crate::test_support::EnvVarGuard::remove("MINIMAX_ANTHROPIC_BASE_URL");
        let config: Config = toml::from_str(
            r#"
provider = "minimax"
[providers.minimax]
wire = "anthropic"
base_url = "https://api.minimax.io/v1"
api_key = "explicit-chat-host-key"
model = "MiniMax-M3"
"#,
        )
        .expect("minimax mismatched config parses");
        assert!(
            crate::client::wire_selected_dual_wire_route_skips_models_probe(
                &config,
                ApiProvider::Minimax
            )
        );
        let route = resolve_runtime_route(&config, ApiProvider::Minimax, Some("MiniMax-M3"))
            .expect("mismatched route still resolves");
        assert_eq!(
            route.candidate.protocol(),
            WireFormat::AnthropicMessages,
            "wire = anthropic keeps the Messages protocol"
        );
        assert_eq!(route.candidate.endpoint().endpoint_key, "messages");
        assert_eq!(
            route.candidate.endpoint().base_url,
            "https://api.minimax.io/v1",
            "the configured base_url wins over the wire-derived Anthropic default"
        );
    }
}
