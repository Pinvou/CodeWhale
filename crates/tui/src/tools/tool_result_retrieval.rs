//! `retrieve_tool_result` - selective retrieval for spilled tool outputs.
//!
//! Exact tool evidence is retained under its origin session. Historical
//! payloads in the global `tool_outputs/` compatibility directory are readable
//! only when a digest-bound ownership sidecar proves they belong to the active
//! session.

use std::fs;
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::spec::{
    ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec, optional_str, optional_u64,
    required_str,
};

const DEFAULT_MAX_BYTES: usize = 8 * 1024;
const HARD_MAX_BYTES: usize = 128 * 1024;
const DEFAULT_LINE_COUNT: usize = 40;
const HARD_LINE_COUNT: usize = 500;
const DEFAULT_MAX_MATCHES: usize = 20;
const HARD_MAX_MATCHES: usize = 100;
const DEFAULT_CONTEXT_LINES: usize = 1;
const HARD_CONTEXT_LINES: usize = 5;

/// Retrieve summaries or slices of a prior spilled tool result.
pub struct RetrieveToolResultTool;

/// Provenance and full bytes for a verified model-facing evidence read.
pub struct ToolResultReadEvidence<'a> {
    pub session_id: &'a str,
    pub tool_name: Option<&'a str>,
    pub bytes: &'a [u8],
    legacy_call_id_digest: Option<&'a str>,
}

impl ToolResultReadEvidence<'_> {
    pub fn has_legacy_tool_call(&self) -> bool {
        self.legacy_call_id_digest.is_some()
    }

    pub fn matches_legacy_tool_call(&self, call_id: &str) -> bool {
        self.legacy_call_id_digest.is_some_and(|digest| {
            digest == crate::tools::truncate::tool_call_identity_digest(call_id)
        })
    }
}

/// An optional host boundary for model-facing retrieval. Local evidence
/// storage and detail views do not use this policy.
#[derive(Clone, Copy, Debug)]
pub struct ToolResultReadPolicy {
    admit: fn(&ToolResultReadEvidence<'_>) -> Result<(), ToolError>,
    render: fn(Value) -> Result<ToolResult, ToolError>,
}

impl ToolResultReadPolicy {
    pub fn new(
        admit: fn(&ToolResultReadEvidence<'_>) -> Result<(), ToolError>,
        render: fn(Value) -> Result<ToolResult, ToolError>,
    ) -> Self {
        Self { admit, render }
    }
}

#[async_trait]
impl ToolSpec for RetrieveToolResultTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    fn name(&self) -> &'static str {
        "retrieve_tool_result"
    }

    fn description(&self) -> &'static str {
        "Inspect retained tool evidence with strict session ownership and bounds. Accepts an artifact id, validated session-relative path, or an ownership-proven legacy call/SHA reference. Unowned legacy-global evidence fails closed. Modes: metadata, summary, head, tail, lines, query, bytes. bytes returns a bounded base64 slice for exact text or binary recovery."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ref": {
                    "type": "string",
                    "description": "Session-owned artifact id (`art_<id>`) or validated artifact-relative path. Legacy call-id/SHA references work only when origin-session ownership was recorded."
                },
                "ref_kind": {
                    "type": "string",
                    "enum": ["artifact", "tool_call_id"],
                    "description": "Defaults to artifact (existing id/path/legacy reference rules). tool_call_id interprets ref as the exact call id supplied to the output writer (use the ref in the recovery hint), using its session artifact writer first and its classic spillover writer on fallback, including ids starting with art_. The returned ref/ref_kind can be reused."
                },
                "mode": {
                    "type": "string",
                    "enum": ["metadata", "summary", "head", "tail", "lines", "query", "bytes"],
                    "description": "Retrieval mode. Defaults to summary."
                },
                "query": {
                    "type": "string",
                    "description": "Case-insensitive substring to search for when mode=query."
                },
                "lines": {
                    "type": "string",
                    "description": "Line selector for mode=lines, e.g. \"10\" or \"10-40\"."
                },
                "start_line": {
                    "type": "integer",
                    "description": "1-based first line for mode=lines."
                },
                "end_line": {
                    "type": "integer",
                    "description": "1-based final line for mode=lines."
                },
                "line_count": {
                    "type": "integer",
                    "description": "Number of lines for head/tail modes. Default 40, hard cap 500."
                },
                "max_bytes": {
                    "type": "integer",
                    "description": "Maximum bytes of excerpt text returned. Default 8192, hard cap 131072."
                },
                "max_matches": {
                    "type": "integer",
                    "description": "Maximum query matches or signal lines returned. Default 20, hard cap 100."
                },
                "context_lines": {
                    "type": "integer",
                    "description": "Extra lines around each query match. Default 1, hard cap 5."
                },
                "generation": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional expected evidence generation; mismatches fail closed."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Zero-based byte offset for mode=bytes."
                },
                "length": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Byte count for mode=bytes, capped at max_bytes."
                }
            },
            "required": ["ref"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let raw_reference = required_str(&input, "ref")?;
        if raw_reference.is_empty() {
            return Err(ToolError::invalid_input("ref cannot be empty"));
        }
        let reference_kind = optional_str(&input, "ref_kind")?.unwrap_or("artifact");
        if !matches!(reference_kind, "artifact" | "tool_call_id") {
            return Err(ToolError::invalid_input(
                "ref_kind must be artifact or tool_call_id",
            ));
        }
        // A raw call id is not an artifact handle: it may already start with
        // art_ or contain characters the writer replaced. Keep the old ref
        // grammar unchanged and make that interpretation explicit.
        let call_reference = (reference_kind == "tool_call_id")
            .then(|| crate::artifacts::artifact_id_for_tool_call(raw_reference));
        let legacy_call_id = call_reference.as_ref().map(|_| raw_reference);
        let reference = call_reference
            .as_deref()
            .unwrap_or_else(|| raw_reference.trim());
        if reference.is_empty() {
            return Err(ToolError::invalid_input("ref cannot be empty"));
        }

        let mode = optional_str(&input, "mode")?
            .unwrap_or("summary")
            .trim()
            .to_ascii_lowercase();
        let max_bytes = clamp_u64(
            optional_u64(&input, "max_bytes", DEFAULT_MAX_BYTES as u64)?,
            1,
            HARD_MAX_BYTES,
        );
        let resolved =
            resolve_spillover_reference(reference, &context.state_namespace, legacy_call_id, true)?;
        let (path, bytes, mut legacy_ownership) = match resolved {
            ResolvedSpilloverReference::ActiveSession(path) => {
                let bytes = fs::read(&path).map_err(|_| {
                    ToolError::execution_failed("evidence is missing or no longer retained")
                })?;
                (path, bytes, None)
            }
            ResolvedSpilloverReference::LegacyGlobal {
                path,
                bytes,
                ownership,
            } => (path, bytes, Some(ownership)),
        };
        let resolved_legacy = legacy_ownership.is_some();
        // An exact classic call-id has its own writer namespace. Its origin
        // and digest were checked above; metadata under the modern normalized
        // handle can be unrelated (or unavailable with the failed writer).
        // Existing artifact/path reference metadata rules remain unchanged.
        let evidence = if resolved_legacy && legacy_call_id.is_some() {
            None
        } else {
            validate_evidence_if_present(
                reference,
                &path,
                &bytes,
                &context.state_namespace,
                &input,
            )?
        };
        if !resolved_legacy && let Some(call_id) = legacy_call_id {
            if let Some(metadata) = evidence.as_ref() {
                if metadata.call_id != call_id {
                    return Err(ToolError::permission_denied(
                        "evidence belongs to another tool call",
                    ));
                }
            } else {
                // Classic session artifacts have no adaptive evidence record.
                // Their own sidecar must bind this copy, not a global alias.
                let ownership =
                    authorize_legacy_spillover(&path, &context.state_namespace, Some(call_id))?;
                validate_owned_spillover_content(&ownership, &bytes)?;
                legacy_ownership = Some(ownership);
            }
        }
        let policy = context.tool_result_read_policy;
        if let Some(policy) = policy {
            // Classic session artifacts reached by an untyped path can have a
            // compatibility sidecar. Expose its call binding only after
            // verifying the sidecar's ownership and exact bytes as well.
            if evidence.is_none() && legacy_ownership.is_none() {
                legacy_ownership =
                    authorize_legacy_spillover(&path, &context.state_namespace, None)
                        .ok()
                        .filter(|ownership| {
                            validate_owned_spillover_content(ownership, &bytes).is_ok()
                        });
            }
            (policy.admit)(&ToolResultReadEvidence {
                session_id: &context.state_namespace,
                tool_name: evidence
                    .as_ref()
                    .map(|metadata| metadata.tool_name.as_str()),
                bytes: &bytes,
                legacy_call_id_digest: legacy_ownership
                    .as_ref()
                    .and_then(|ownership| ownership.tool_call_id_digest.as_deref()),
            })?;
        }
        if mode == "metadata" {
            return retrieved_result(
                json!({
                    "ref": reference,
                    "available": true,
                    "total_bytes": bytes.len(),
                    "evidence": evidence,
                }),
                legacy_call_id,
                policy,
            );
        }
        if mode == "bytes" {
            use base64::Engine as _;
            let offset = input.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let requested = input
                .get("length")
                .and_then(Value::as_u64)
                .unwrap_or(max_bytes as u64) as usize;
            let end = offset
                .saturating_add(requested.min(max_bytes))
                .min(bytes.len());
            let slice = bytes.get(offset.min(bytes.len())..end).unwrap_or_default();
            return retrieved_result(
                json!({
                    "ref": reference,
                    "mode": "bytes",
                    "offset": offset,
                    "returned_bytes": slice.len(),
                    "total_bytes": bytes.len(),
                    "encoding": "base64",
                    "data": base64::engine::general_purpose::STANDARD.encode(slice),
                }),
                legacy_call_id,
                policy,
            );
        }
        let content = String::from_utf8(bytes).map_err(|_| {
            ToolError::execution_failed(
                "evidence encoding is binary; bounded text inspection is unavailable",
            )
        })?;

        let lines: Vec<&str> = content.lines().collect();
        let payload = match mode.as_str() {
            "summary" => build_summary_payload(reference, &content, &lines, &input, max_bytes)?,
            "head" => build_head_tail_payload(reference, "head", &lines, &input, max_bytes)?,
            "tail" => build_head_tail_payload(reference, "tail", &lines, &input, max_bytes)?,
            "lines" => build_lines_payload(reference, &lines, &input, max_bytes)?,
            "query" => build_query_payload(reference, &lines, &input, max_bytes)?,
            other => {
                return Err(ToolError::invalid_input(format!(
                    "unsupported mode `{other}` (expected metadata, summary, head, tail, lines, query, or bytes)"
                )));
            }
        };

        retrieved_result(payload, legacy_call_id, policy)
    }
}

// Replaces execute's three direct serializers so every mode returns the same
// reusable typed reference. A modern artifact handle cannot name a classic
// copy whose filename used a different call-id normalization.
fn retrieved_result(
    mut payload: Value,
    raw_call_id: Option<&str>,
    policy: Option<ToolResultReadPolicy>,
) -> Result<ToolResult, ToolError> {
    if let Some(raw_call_id) = raw_call_id
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("ref".into(), Value::String(raw_call_id.to_owned()));
        object.insert("ref_kind".into(), Value::String("tool_call_id".into()));
    }
    if let Some(policy) = policy {
        return (policy.render)(payload);
    }
    ToolResult::json(&payload)
        .map_err(|err| ToolError::execution_failed(format!("failed to serialize result: {err}")))
}

fn validate_evidence_if_present(
    reference: &str,
    path: &std::path::Path,
    bytes: &[u8],
    session_id: &str,
    input: &Value,
) -> Result<Option<crate::tools::large_output_router::EvidenceArtifact>, ToolError> {
    let handle = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| stem.starts_with("art_"))
        .or_else(|| {
            reference
                .trim()
                .starts_with("art_")
                .then(|| reference.trim())
        });
    let Some(handle) = handle else {
        return Ok(None);
    };
    let metadata =
        match crate::tools::large_output_router::read_evidence_metadata(session_id, handle) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(ToolError::permission_denied(
                    "evidence belongs to another session",
                ));
            }
            Err(_) => return Err(ToolError::execution_failed("evidence metadata is corrupt")),
        };
    if metadata.origin_session != session_id || metadata.handle != handle {
        return Err(ToolError::permission_denied(
            "evidence belongs to another session",
        ));
    }
    if metadata.redacted {
        return Err(ToolError::permission_denied("evidence has been redacted"));
    }
    if crate::tools::large_output_router::evidence_is_expired(
        &metadata,
        crate::tools::large_output_router::unix_millis_now(),
    ) {
        return Err(ToolError::execution_failed(
            "evidence retention has expired",
        ));
    }
    if input
        .get("generation")
        .and_then(Value::as_u64)
        .is_some_and(|generation| generation != u64::from(metadata.generation))
    {
        return Err(ToolError::execution_failed(
            "evidence generation does not match",
        ));
    }
    if metadata.size_bytes != u64::try_from(bytes.len()).unwrap_or(u64::MAX)
        || metadata.digest != crate::hashing::sha256_hex(bytes)
    {
        return Err(ToolError::execution_failed("evidence content is corrupt"));
    }
    Ok(Some(metadata))
}

/// Read a complete text receipt for a host's primary-request projection.
/// Only the exact call's bounded, verified session artifact is eligible.
pub fn read_session_tool_receipt(
    session_id: &str,
    call_id: &str,
    tool_name: &str,
) -> Option<String> {
    use std::io::Read;

    let reference = crate::artifacts::artifact_id_for_tool_call(call_id);
    let ResolvedSpilloverReference::ActiveSession(path) =
        resolve_spillover_reference(&reference, session_id, Some(call_id), false).ok()?
    else {
        return None;
    };
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .ok()?
        .take((HARD_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > HARD_MAX_BYTES {
        return None;
    }
    match validate_evidence_if_present(&reference, &path, &bytes, session_id, &Value::Null).ok()? {
        Some(metadata) => {
            if metadata.call_id != call_id || !metadata.tool_name.eq_ignore_ascii_case(tool_name) {
                return None;
            }
        }
        None => {
            let ownership = authorize_legacy_spillover(&path, session_id, Some(call_id)).ok()?;
            validate_owned_spillover_content(&ownership, &bytes).ok()?;
        }
    }
    String::from_utf8(bytes).ok()
}

enum ResolvedSpilloverReference {
    ActiveSession(PathBuf),
    LegacyGlobal {
        path: PathBuf,
        bytes: Vec<u8>,
        ownership: crate::tools::truncate::LegacySpilloverOwnership,
    },
}

fn authorize_legacy_spillover(
    path: &std::path::Path,
    session_id: &str,
    call_id: Option<&str>,
) -> Result<crate::tools::truncate::LegacySpilloverOwnership, ToolError> {
    if session_id.trim().is_empty() {
        return Err(ToolError::permission_denied(
            "legacy evidence has no verifiable session owner",
        ));
    }
    let ownership = match crate::tools::truncate::read_legacy_spillover_ownership(path) {
        Ok(ownership) => ownership,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::permission_denied(
                "legacy evidence has no verifiable session owner",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ToolError::permission_denied(
                "legacy evidence ownership proof is invalid",
            ));
        }
        Err(_) => {
            return Err(ToolError::execution_failed(
                "legacy evidence ownership metadata is corrupt",
            ));
        }
    };
    if !ownership.belongs_to(session_id) {
        return Err(ToolError::permission_denied(
            "legacy evidence belongs to another session",
        ));
    }
    if let Some(call_id) = call_id
        && ownership.tool_call_id_digest.as_deref()
            != Some(crate::tools::truncate::tool_call_identity_digest(call_id).as_str())
    {
        return Err(ToolError::permission_denied(
            "evidence has no matching tool-call identity",
        ));
    }
    Ok(ownership)
}

fn validate_owned_spillover_content(
    ownership: &crate::tools::truncate::LegacySpilloverOwnership,
    bytes: &[u8],
) -> Result<(), ToolError> {
    if !ownership.matches_payload(
        u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        &crate::hashing::sha256_hex(bytes),
    ) {
        return Err(ToolError::execution_failed(
            "legacy evidence content is corrupt",
        ));
    }
    Ok(())
}

/// Read a file already resolved inside an allowed legacy output directory.
pub(crate) fn read_verified_legacy_spillover(
    path: &std::path::Path,
    session_id: &str,
    call_id: Option<&str>,
) -> Result<(Vec<u8>, crate::tools::truncate::LegacySpilloverOwnership), ToolError> {
    let ownership = authorize_legacy_spillover(path, session_id, call_id)?;
    let bytes = fs::read(path)
        .map_err(|_| ToolError::execution_failed("evidence is missing or no longer retained"))?;
    validate_owned_spillover_content(&ownership, &bytes)?;
    Ok((bytes, ownership))
}

/// Resolve a tool-result ref without weakening its ownership boundary.
///
/// Current-session artifacts always win over same-named global compatibility
/// files. A legacy call-id, SHA, relative path, or absolute path can resolve,
/// but the caller must validate its ownership sidecar before reading bytes.
fn resolve_spillover_reference(
    reference: &str,
    session_id: &str,
    legacy_call_id: Option<&str>,
    allow_legacy: bool,
) -> Result<ResolvedSpilloverReference, ToolError> {
    use crate::tools::truncate::{
        legacy_spillover_file_name, legacy_spillover_sha_file_name, legacy_spillover_storage_roots,
    };

    let legacy_roots = if allow_legacy {
        legacy_spillover_storage_roots()
    } else {
        Vec::new()
    };
    if allow_legacy && legacy_roots.is_empty() {
        return Err(ToolError::execution_failed(
            "retained evidence storage is unavailable",
        ));
    }
    let legacy_roots_canonical: Vec<_> = legacy_roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .filter(|root| root.is_dir())
        .collect();

    let session_artifacts_roots = crate::artifacts::session_artifact_read_paths(
        session_id,
        std::path::Path::new(crate::artifacts::ARTIFACTS_DIR_NAME),
    );
    let session_artifacts_roots_canonical: Vec<_> = session_artifacts_roots
        .iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect();

    let trimmed = reference.trim();
    let stripped = trimmed
        .strip_prefix("tool_result:")
        .unwrap_or(trimmed)
        .trim();

    let mut tried = 0_usize;
    let mut first_legacy_rejection = None;
    let mut try_path =
        |candidate: PathBuf, tried: &mut usize| -> Option<ResolvedSpilloverReference> {
            *tried = (*tried).saturating_add(1);

            // Reject symlinks at the leaf BEFORE canonicalizing so an
            // attacker who can write under `<sid>/artifacts/` cannot
            // plant a symlink to `/etc/passwd` and read it back through
            // `retrieve_tool_result`. canonicalize() would happily
            // follow such a link and then pass the `starts_with(root)`
            // check because of the resolved-then-compare order. Both session and
            // compatibility roots reject leaf symlinks. Legacy
            // compatibility files also need a separate ownership sidecar below.
            if let Ok(meta) = std::fs::symlink_metadata(&candidate)
                && meta.file_type().is_symlink()
            {
                return None;
            }

            let canonical = candidate.canonicalize().ok()?;
            if !canonical.is_file() {
                return None;
            }
            let inside_legacy = legacy_roots_canonical
                .iter()
                .any(|root| canonical.starts_with(root));
            let inside_session = session_artifacts_roots_canonical
                .iter()
                .any(|root| canonical.starts_with(root));
            if inside_session {
                Some(ResolvedSpilloverReference::ActiveSession(canonical))
            } else if inside_legacy {
                match read_verified_legacy_spillover(&canonical, session_id, legacy_call_id) {
                    Ok((bytes, ownership)) => Some(ResolvedSpilloverReference::LegacyGlobal {
                        path: canonical,
                        bytes,
                        ownership,
                    }),
                    Err(error) => {
                        // A stale or foreign file in one root cannot shadow a
                        // verified reference in the other storage layout.
                        first_legacy_rejection.get_or_insert(error);
                        None
                    }
                }
            } else {
                None
            }
        };

    // Form 1/3: absolute path. Validate it lives under one of the allowed roots.
    let raw_path = PathBuf::from(stripped);
    if raw_path.is_absolute() {
        if let Some(found) = try_path(raw_path, &mut tried) {
            return Ok(found);
        }
        return Err(first_legacy_rejection.unwrap_or_else(|| {
            ToolError::permission_denied("evidence path is not owned by the active session")
        }));
    }

    // Session artifact paths take priority over legacy-global lookups.
    let looks_like_path = stripped.ends_with(".txt")
        || stripped.contains('/')
        || (std::path::MAIN_SEPARATOR != '/' && stripped.contains(std::path::MAIN_SEPARATOR));
    if looks_like_path {
        let rel = stripped.strip_prefix("artifacts/").unwrap_or(stripped);
        for sa_root in &session_artifacts_roots {
            if let Some(found) = try_path(sa_root.join(rel), &mut tried) {
                return Ok(found);
            }
        }
        for root in &legacy_roots {
            if let Some(found) = try_path(root.join(stripped), &mut tried) {
                return Ok(found);
            }
        }
        return Err(
            first_legacy_rejection.unwrap_or_else(|| not_found(reference, tried, legacy_call_id))
        );
    }

    let file_name = if stripped.starts_with("art_") {
        format!("{stripped}.txt")
    } else {
        format!("art_{stripped}.txt")
    };
    for sa_root in &session_artifacts_roots {
        if let Some(found) = try_path(sa_root.join(&file_name), &mut tried) {
            return Ok(found);
        }
    }

    if let Some(raw_call_id) = legacy_call_id {
        // Classic spillover drops unsupported characters; the session writer
        // replaces them. Resolve the exact original id through that writer,
        // never through modern aliases or the default artifact grammar.
        if let Some(name) = legacy_spillover_file_name(raw_call_id) {
            for root in &legacy_roots {
                if let Some(found) = try_path(root.join(&name), &mut tried) {
                    return Ok(found);
                }
            }
        }
        return Err(
            first_legacy_rejection.unwrap_or_else(|| not_found(reference, tried, legacy_call_id))
        );
    }

    // `sha:<hex>` or bare 64-hex resolves only as legacy-global evidence and
    // therefore still requires an ownership sidecar in the caller.
    let sha_candidate = stripped
        .strip_prefix("sha:")
        .or_else(|| stripped.strip_prefix("sha_"))
        .unwrap_or(stripped)
        .trim();
    let names = [
        legacy_spillover_sha_file_name(sha_candidate),
        // An `art_<id>` may name a historical `<id>.txt` file.
        stripped
            .strip_prefix("art_")
            .and_then(legacy_spillover_file_name),
        legacy_spillover_file_name(stripped),
    ];
    for name in names.into_iter().flatten() {
        for root in &legacy_roots {
            if let Some(found) = try_path(root.join(&name), &mut tried) {
                return Ok(found);
            }
        }
    }

    Err(first_legacy_rejection.unwrap_or_else(|| not_found(reference, tried, legacy_call_id)))
}

/// Missing evidence is distinct without revealing storage roots or generated
/// session identifiers to the model.
fn not_found(reference: &str, tried: usize, raw_call_id: Option<&str>) -> ToolError {
    if let Some(call_id) = raw_call_id {
        return ToolError::execution_failed(format!(
            "retained evidence for tool call {call_id:?} was not found for the active session \
             ({tried} bounded candidate forms checked). Retry with the exact ref from the \
             original recovery hint and ref_kind=\"tool_call_id\"."
        ));
    }
    ToolError::execution_failed(format!(
        "retained evidence `{reference}` was not found for the active session \
         ({tried} bounded candidate forms checked). Use the session-owned \
         `art_<id>` handle from the original receipt."
    ))
}

fn build_summary_payload(
    reference: &str,
    content: &str,
    lines: &[&str],
    input: &Value,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    let max_matches = clamp_u64(
        optional_u64(input, "max_matches", DEFAULT_MAX_MATCHES as u64)?,
        1,
        HARD_MAX_MATCHES,
    );
    let signal_lines = collect_signal_lines(lines, max_matches);
    let head_count = DEFAULT_LINE_COUNT.min(lines.len());
    let tail_count = DEFAULT_LINE_COUNT.min(lines.len());
    let head = render_numbered_lines(
        lines
            .iter()
            .take(head_count)
            .enumerate()
            .map(|(idx, line)| (idx + 1, *line)),
        max_bytes / 2,
    );
    let tail_start = lines.len().saturating_sub(tail_count);
    let tail = render_numbered_lines(
        lines
            .iter()
            .enumerate()
            .skip(tail_start)
            .map(|(idx, line)| (idx + 1, *line)),
        max_bytes / 2,
    );

    Ok(json!({
        "ref": reference,
        "mode": "summary",
        "total_bytes": content.len(),
        "total_lines": lines.len(),
        "non_empty_lines": lines.iter().filter(|line| !line.trim().is_empty()).count(),
        "signal_lines": signal_lines,
        "head": head,
        "tail": tail,
        "hint": "This is the summary slice; call again with this ref to retrieve more. The \
                 available modes on this session are listed in this tool's description \
                 (unrestricted sessions also offer mode=head, tail, lines, or query)."
    }))
}

fn build_head_tail_payload(
    reference: &str,
    mode: &str,
    lines: &[&str],
    input: &Value,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    let count = clamp_u64(
        optional_u64(input, "line_count", DEFAULT_LINE_COUNT as u64)?,
        1,
        HARD_LINE_COUNT,
    );
    let selected: Vec<(usize, &str)> = if mode == "head" {
        lines
            .iter()
            .take(count)
            .enumerate()
            .map(|(idx, line)| (idx + 1, *line))
            .collect()
    } else {
        let start = lines.len().saturating_sub(count);
        lines
            .iter()
            .enumerate()
            .skip(start)
            .map(|(idx, line)| (idx + 1, *line))
            .collect()
    };
    let excerpt = render_numbered_lines(selected.iter().copied(), max_bytes);

    Ok(json!({
        "ref": reference,
        "mode": mode,
        "total_lines": lines.len(),
        "line_count": count,
        "excerpt": excerpt,
    }))
}

fn build_lines_payload(
    reference: &str,
    lines: &[&str],
    input: &Value,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    let (start, end) = parse_line_selector(input)?;
    let excerpt = if start > lines.len() {
        String::new()
    } else {
        let end = end.min(lines.len());
        render_numbered_lines(
            lines
                .iter()
                .enumerate()
                .skip(start - 1)
                .take(end.saturating_sub(start) + 1)
                .map(|(idx, line)| (idx + 1, *line)),
            max_bytes,
        )
    };

    Ok(json!({
        "ref": reference,
        "mode": "lines",
        "total_lines": lines.len(),
        "start_line": start,
        "end_line": end.min(lines.len()),
        "excerpt": excerpt,
    }))
}

fn build_query_payload(
    reference: &str,
    lines: &[&str],
    input: &Value,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    let query = optional_str(input, "query")?
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| ToolError::invalid_input("query is required when mode=query"))?;
    let query_lower = query.to_lowercase();
    let max_matches = clamp_u64(
        optional_u64(input, "max_matches", DEFAULT_MAX_MATCHES as u64)?,
        1,
        HARD_MAX_MATCHES,
    );
    let context_lines = clamp_u64(
        optional_u64(input, "context_lines", DEFAULT_CONTEXT_LINES as u64)?,
        0,
        HARD_CONTEXT_LINES,
    );

    let mut matched_lines = 0usize;
    let mut results = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if !line.to_lowercase().contains(&query_lower) {
            continue;
        }
        matched_lines += 1;
        if results.len() >= max_matches {
            continue;
        }
        let start = idx.saturating_sub(context_lines);
        let end = (idx + context_lines).min(lines.len().saturating_sub(1));
        let excerpt = render_numbered_lines(
            lines
                .iter()
                .enumerate()
                .skip(start)
                .take(end.saturating_sub(start) + 1)
                .map(|(line_idx, text)| (line_idx + 1, *text)),
            max_bytes / max_matches.max(1),
        );
        results.push(json!({
            "line": idx + 1,
            "excerpt": excerpt,
        }));
    }

    Ok(json!({
        "ref": reference,
        "mode": "query",
        "query": query,
        "total_lines": lines.len(),
        "matched_lines": matched_lines,
        "matches_returned": results.len(),
        "results": results,
    }))
}

fn parse_line_selector(input: &Value) -> Result<(usize, usize), ToolError> {
    let explicit_start = input.get("start_line").and_then(Value::as_u64);
    let explicit_end = input.get("end_line").and_then(Value::as_u64);
    if explicit_start.is_some() || explicit_end.is_some() {
        let start = explicit_start.ok_or_else(|| {
            ToolError::invalid_input("start_line is required when end_line is supplied")
        })?;
        let end = explicit_end.unwrap_or(start);
        return validate_line_range(start as usize, end as usize);
    }

    let spec = optional_str(input, "lines")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolError::invalid_input(
                "mode=lines requires `lines` (for example \"10-40\") or start_line/end_line",
            )
        })?;

    if let Some((start, end)) = spec.split_once('-') {
        let start = parse_positive_line(start.trim(), "lines start")?;
        let end = parse_positive_line(end.trim(), "lines end")?;
        validate_line_range(start, end)
    } else {
        let line = parse_positive_line(spec, "lines")?;
        validate_line_range(line, line)
    }
}

fn validate_line_range(start: usize, end: usize) -> Result<(usize, usize), ToolError> {
    if start == 0 || end == 0 {
        return Err(ToolError::invalid_input("line numbers are 1-based"));
    }
    if end < start {
        return Err(ToolError::invalid_input(
            "end_line must be greater than or equal to start_line",
        ));
    }
    Ok((start, end))
}

fn parse_positive_line(raw: &str, field: &str) -> Result<usize, ToolError> {
    raw.parse::<usize>().map_err(|_| {
        ToolError::invalid_input(format!("{field} must be a positive integer line number"))
    })
}

fn collect_signal_lines(lines: &[&str], max_matches: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if !is_signal_line(line) {
            continue;
        }
        out.push(json!({
            "line": idx + 1,
            "text": truncate_line(line.trim(), 300),
        }));
        if out.len() >= max_matches {
            break;
        }
    }
    out
}

fn is_signal_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    [
        "error",
        "failed",
        "failure",
        "panic",
        "warning",
        "exception",
        "traceback",
        "assertion",
        "exit code",
        "test result",
        "thread '",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn render_numbered_lines<'a>(
    lines: impl IntoIterator<Item = (usize, &'a str)>,
    max_bytes: usize,
) -> String {
    let mut rendered = String::new();
    for (line_no, line) in lines {
        rendered.push_str(&format!("{line_no}: {line}\n"));
        if rendered.len() > max_bytes {
            break;
        }
    }
    truncate_text(&rendered, max_bytes)
}

fn truncate_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.trim_end_matches('\n').to_string();
    }
    let note = "\n[truncated to max_bytes]";
    let budget = max_bytes.saturating_sub(note.len()).max(1);
    let cut = (0..=budget)
        .rev()
        .find(|idx| text.is_char_boundary(*idx))
        .unwrap_or(0);
    format!("{}{}", text[..cut].trim_end_matches('\n'), note)
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let mut out: String = line.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn clamp_u64(value: u64, min: usize, max: usize) -> usize {
    (value as usize).clamp(min, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use tempfile::tempdir;

    struct SpilloverRootGuard {
        prior: Option<PathBuf>,
    }

    impl Drop for SpilloverRootGuard {
        fn drop(&mut self) {
            crate::tools::truncate::set_test_spillover_root(self.prior.take());
        }
    }

    fn set_spillover_root(path: PathBuf) -> SpilloverRootGuard {
        let prior = crate::tools::truncate::set_test_spillover_root(Some(path));
        SpilloverRootGuard { prior }
    }

    fn context() -> ToolContext {
        let tmp = tempdir().unwrap();
        ToolContext::new(tmp.path())
    }

    fn test_lock() -> MutexGuard<'static, ()> {
        crate::tools::truncate::TEST_SPILLOVER_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn execute_tool(input: Value) -> Result<ToolResult, ToolError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(RetrieveToolResultTool.execute(input, &context()))
    }

    fn execute_tool_in_session(input: Value, session_id: &str) -> Result<ToolResult, ToolError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut context = context();
        context.state_namespace = session_id.to_string();
        runtime.block_on(RetrieveToolResultTool.execute(input, &context))
    }

    fn publish_test_evidence(
        session_id: &str,
        handle: &str,
        bytes: &[u8],
        expired: bool,
    ) -> crate::tools::large_output_router::EvidenceArtifact {
        publish_test_evidence_for_call(
            session_id,
            handle,
            handle.trim_start_matches("art_"),
            bytes,
            expired,
        )
    }

    fn publish_test_evidence_for_call(
        session_id: &str,
        handle: &str,
        call_id: &str,
        bytes: &[u8],
        expired: bool,
    ) -> crate::tools::large_output_router::EvidenceArtifact {
        let relative = crate::artifacts::session_artifact_relative_path(handle);
        crate::artifacts::write_session_relative_immutable(session_id, &relative, bytes).unwrap();
        let now = crate::tools::large_output_router::unix_millis_now();
        let artifact = crate::tools::large_output_router::EvidenceArtifact {
            handle: handle.to_string(),
            digest: crate::hashing::sha256_hex(bytes),
            size_bytes: bytes.len() as u64,
            content_type: "application/octet-stream".to_string(),
            tool_name: "exec_shell".to_string(),
            call_id: call_id.to_string(),
            origin_session: session_id.to_string(),
            generation: 1,
            redacted: false,
            encoding: "binary".to_string(),
            retention_state: if expired {
                crate::tools::large_output_router::EvidenceRetentionState::Expired
            } else {
                crate::tools::large_output_router::EvidenceRetentionState::Live
            },
            created_at_unix_ms: now,
            retain_until_unix_ms: now.saturating_add(60_000),
            storage_path: relative,
        };
        crate::tools::large_output_router::publish_evidence_metadata(session_id, &artifact)
            .unwrap();
        artifact
    }

    fn write_owned_legacy(id: &str, content: &str, session_id: &str) -> PathBuf {
        let path = crate::tools::truncate::write_spillover(id, content).unwrap();
        crate::tools::truncate::publish_spillover_ownership_for_call(
            &path,
            session_id,
            id,
            content.as_bytes(),
        )
        .unwrap();
        path
    }

    #[test]
    fn forkguard_request_projection_reads_only_the_exact_session_tool_receipt() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let session = "projected-receipt-fixture";
        let call_id = "current-call";
        let handle = crate::artifacts::artifact_id_for_tool_call(call_id);
        publish_test_evidence_for_call(session, &handle, call_id, b"fixture receipt", false);
        assert_eq!(
            read_session_tool_receipt(session, call_id, "exec_shell").as_deref(),
            Some("fixture receipt")
        );
        assert!(read_session_tool_receipt(session, call_id, "read_file").is_none());
    }

    #[test]
    fn forkguard_host_evidence_admission_covers_all_projections_without_adding_tools() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let session = "model-evidence-policy-fixture";
        let mut context = context();
        context.state_namespace = session.to_owned();
        let policy = ToolResultReadPolicy::new(
            |source| {
                assert_eq!(source.session_id, "model-evidence-policy-fixture");
                assert!(source.tool_name == Some("exec_shell") || source.has_legacy_tool_call());
                if source.bytes.starts_with(b"Pending approval")
                    || source.matches_legacy_tool_call("call_pending_legacy")
                {
                    return Err(ToolError::permission_denied(
                        "evidence needs a fresh review",
                    ));
                }
                Ok(())
            },
            |mut payload| {
                payload["fixture_approved"] = json!(true);
                ToolResult::json(&payload)
                    .map_err(|error| ToolError::execution_failed(error.to_string()))
            },
        );
        let default_context = context.clone();
        context.tool_result_read_policy = Some(policy);
        let disabled = crate::tools::ToolRegistryBuilder::new().build(context.clone());
        assert!(disabled.get("retrieve_tool_result").is_none());
        let registry = crate::tools::ToolRegistryBuilder::new()
            .with_tool_result_retrieval_tool()
            .build(context.clone());
        let reader = registry.get("retrieve_tool_result").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        publish_test_evidence(
            session,
            "art_call_pending",
            b"Pending approval for the draft",
            false,
        );
        publish_test_evidence(
            session,
            "art_call_approved",
            b"Approved inventory worksheet",
            false,
        );
        let classic_pending =
            write_owned_legacy("call_pending_legacy", "Several inventory rows", session);
        write_owned_legacy(
            "call_approved_legacy",
            "Approved worksheet revision",
            session,
        );

        for (reference, ref_kind) in [
            ("art_call_pending", "artifact"),
            ("call_pending_legacy", "tool_call_id"),
            (classic_pending.to_str().unwrap(), "artifact"),
        ] {
            for mode in [
                "metadata", "summary", "head", "tail", "lines", "query", "bytes",
            ] {
                let result = runtime.block_on(reader.execute(
                    json!({"ref":reference,"ref_kind":ref_kind,"mode":mode,
                           "lines":"1","query":"inventory","length":12}),
                    &context,
                ));
                assert!(matches!(result, Err(ToolError::PermissionDenied { .. })));
            }
        }
        for (reference, ref_kind) in [
            ("art_call_approved", "artifact"),
            ("call_approved_legacy", "tool_call_id"),
        ] {
            let result = runtime
                .block_on(reader.execute(
                    json!({"ref":reference,"ref_kind":ref_kind,"mode":"head"}),
                    &context,
                ))
                .unwrap();
            let projected: Value = serde_json::from_str(&result.content).unwrap();
            assert!(projected["excerpt"].as_str().unwrap().contains("Approved"));
            assert_eq!(projected["fixture_approved"], true);
        }
        let ordinary = runtime
            .block_on(reader.execute(
                json!({"ref":"art_call_approved","mode":"head"}),
                &default_context,
            ))
            .unwrap();
        let ordinary: Value = serde_json::from_str(&ordinary.content).unwrap();
        assert_eq!(ordinary["excerpt"], "1: Approved inventory worksheet");
        assert!(ordinary.get("fixture_approved").is_none());
        assert_eq!(
            fs::read_to_string(classic_pending).unwrap(),
            "Several inventory rows"
        );
    }

    fn write_owned_sha(content: &str, session_id: &str) -> (String, PathBuf) {
        let sha = crate::hashing::sha256_hex(content.as_bytes());
        let path = crate::tools::truncate::write_sha_spillover(&sha, content).unwrap();
        crate::tools::truncate::publish_legacy_spillover_ownership(
            &path,
            session_id,
            content.as_bytes(),
        )
        .unwrap();
        (sha, path)
    }

    #[test]
    fn typed_art_prefixed_call_ids_do_not_alias_default_artifact_handles() {
        let _spill = test_lock();
        let _artifacts = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let raw_call_id = "art_prefixed_call";
        let handle = crate::artifacts::artifact_id_for_tool_call(raw_call_id);
        for storage in ["adaptive", "classic-session", "classic-global"] {
            let session = format!("typed-prefix-{storage}");
            publish_test_evidence_for_call(
                &session,
                raw_call_id,
                "prefixed_call",
                b"DEFAULT ARTIFACT",
                false,
            );
            match storage {
                "adaptive" => {
                    publish_test_evidence_for_call(
                        &session,
                        &handle,
                        raw_call_id,
                        b"EXACT TYPED CALL",
                        false,
                    );
                }
                "classic-session" => {
                    let (path, _) = crate::artifacts::write_session_artifact(
                        &session,
                        &handle,
                        "EXACT TYPED CALL",
                    )
                    .unwrap();
                    crate::tools::truncate::publish_spillover_ownership_for_call(
                        &path,
                        &session,
                        raw_call_id,
                        b"EXACT TYPED CALL",
                    )
                    .unwrap();
                }
                _ => {
                    write_owned_legacy(raw_call_id, "EXACT TYPED CALL", &session);
                }
            }
            let default = execute_tool_in_session(json!({"ref":raw_call_id}), &session).unwrap();
            assert!(default.content.contains("DEFAULT ARTIFACT"), "{storage}");
            let typed = execute_tool_in_session(
                json!({"ref":raw_call_id,"ref_kind":"tool_call_id"}),
                &session,
            )
            .unwrap();
            let typed: Value = serde_json::from_str(&typed.content).unwrap();
            assert!(typed.to_string().contains("EXACT TYPED CALL"), "{storage}");
            assert!(!typed.to_string().contains("DEFAULT ARTIFACT"), "{storage}");
            assert_eq!(typed["ref"], raw_call_id);
            assert_eq!(typed["ref_kind"], "tool_call_id");
            let reused = execute_tool_in_session(
                json!({"ref":typed["ref"],"ref_kind":typed["ref_kind"],"mode":"metadata"}),
                &session,
            )
            .unwrap();
            assert!(reused.content.contains("available"));
        }
    }

    #[test]
    fn typed_missing_evidence_preserves_the_raw_call_namespace_in_recovery_advice() {
        let _spill = test_lock();
        let _artifacts = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let error = execute_tool_in_session(
            json!({"ref":"art_missing.call","ref_kind":"tool_call_id"}),
            "missing-typed-call-owner",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("art_missing.call"), "{error}");
        assert!(error.contains("ref_kind=\"tool_call_id\""), "{error}");
        assert!(!error.contains("art_art_missing_call"), "{error}");
        assert!(!error.contains("session-owned `art_<id>`"), "{error}");
    }

    #[test]
    fn typed_call_id_keeps_exact_legacy_namespace_and_session_artifact_priority() {
        let _spill = test_lock();
        let _artifacts = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let session = "typed-classic-owner";
        write_owned_legacy("call_legacy", "WRONG NORMALIZED ALIAS", session);
        let input = json!({"ref":"call.legacy","ref_kind":"tool_call_id","mode":"tail"});
        let missing = execute_tool_in_session(input.clone(), session)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("not found"), "{missing}");
        write_owned_legacy("call.legacy", "EXACT CLASSIC END", session);
        let legacy = execute_tool_in_session(input.clone(), session).unwrap();
        assert!(legacy.content.contains("EXACT CLASSIC END"));
        assert!(!legacy.content.contains("WRONG"));
        // A current session artifact still wins over the exact classic copy,
        // and its metadata generation checks cannot fall back after failure.
        let handle = crate::artifacts::artifact_id_for_tool_call("call.legacy");
        publish_test_evidence_for_call(
            session,
            &handle,
            "call.legacy",
            b"CURRENT SESSION END",
            false,
        );
        let current = execute_tool_in_session(input, session).unwrap();
        let current: Value = serde_json::from_str(&current.content).unwrap();
        assert!(current.to_string().contains("CURRENT SESSION END"));
        assert!(!current.to_string().contains("EXACT CLASSIC"));
        assert_eq!(current["ref"], "call.legacy");
        assert_eq!(current["ref_kind"], "tool_call_id");
        let mismatch = execute_tool_in_session(
            json!({"ref":current["ref"],"ref_kind":current["ref_kind"],"generation":2}),
            session,
        )
        .unwrap_err()
        .to_string();
        assert!(mismatch.contains("generation"), "{mismatch}");
        let next = execute_tool_in_session(
            json!({"ref":current["ref"],"ref_kind":current["ref_kind"],"mode":"metadata"}),
            session,
        )
        .unwrap();
        assert!(next.content.contains("available"));
    }

    #[test]
    fn typed_call_identity_is_checked_for_every_mode_and_storage_kind() {
        let _spill = test_lock();
        let _artifacts = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let owner_id = "call.legacy";
        let handle = crate::artifacts::artifact_id_for_tool_call(owner_id);
        for storage in ["global", "classic-session", "adaptive-session"] {
            let session = format!("bound-{storage}");
            let other_id = if storage == "global" {
                "calllegacy"
            } else {
                "call_legacy"
            };
            match storage {
                "global" => {
                    write_owned_legacy(owner_id, "NEW\nEND", &session);
                }
                "classic-session" => {
                    let (path, _) =
                        crate::artifacts::write_session_artifact(&session, &handle, "NEW\nEND")
                            .unwrap();
                    crate::tools::truncate::publish_spillover_ownership_for_call(
                        &path,
                        &session,
                        owner_id,
                        b"NEW\nEND",
                    )
                    .unwrap();
                }
                _ => {
                    publish_test_evidence_for_call(&session, &handle, owner_id, b"NEW\nEND", false);
                }
            }
            for mode in [
                "metadata", "bytes", "summary", "head", "tail", "lines", "query",
            ] {
                let wrong = execute_tool_in_session(
                    json!({"ref":other_id,"ref_kind":"tool_call_id","mode":mode,"query":"NEW","lines":"1-2"}),
                    &session,
                )
                .unwrap_err()
                .to_string();
                assert!(
                    wrong.contains("tool-call identity") || wrong.contains("another tool call"),
                    "{storage}/{mode}: {wrong}"
                );
                let next = execute_tool_in_session(
                    json!({"ref":owner_id,"ref_kind":"tool_call_id","mode":mode,"query":"NEW","lines":"1-2"}),
                    &session,
                )
                .unwrap();
                let value: Value = serde_json::from_str(&next.content).unwrap();
                assert_eq!(value["ref"], owner_id, "{storage}/{mode}");
                assert_eq!(value["ref_kind"], "tool_call_id", "{storage}/{mode}");
            }
        }
    }

    #[test]
    fn typed_call_requires_binding_while_default_legacy_reference_keeps_its_contract() {
        let _spill = test_lock();
        let _artifacts = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let _restore = scopeguard_for_test(crate::artifacts::set_test_artifact_sessions_root(
            Some(tmp.path().join("sessions")),
        ));
        let session = "unbound-classic";
        let path = crate::tools::truncate::write_spillover("call-unbound", "NEW END").unwrap();
        crate::tools::truncate::publish_legacy_spillover_ownership(&path, session, b"NEW END")
            .unwrap();
        let error = execute_tool_in_session(
            json!({"ref":"call-unbound","ref_kind":"tool_call_id"}),
            session,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("tool-call identity"), "{error}");
        let default = execute_tool_in_session(json!({"ref":"call-unbound"}), session).unwrap();
        assert!(default.content.contains("NEW END"));
        let handle = crate::artifacts::artifact_id_for_tool_call("call-session-unbound");
        crate::artifacts::write_session_artifact(session, &handle, "NEW SESSION END").unwrap();
        let error = execute_tool_in_session(
            json!({"ref":"call-session-unbound","ref_kind":"tool_call_id"}),
            session,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("no verifiable session owner"), "{error}");
        let default = execute_tool_in_session(json!({"ref":handle}), session).unwrap();
        assert!(default.content.contains("NEW SESSION END"));
    }

    #[test]
    fn summary_reads_spillover_by_tool_call_id() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let session_id = "session-legacy-summary";
        write_owned_legacy(
            "call-abc",
            "checking crate\nerror[E0425]: missing value\nwarning: unused import\nfinished",
            session_id,
        );

        let result = execute_tool_in_session(json!({"ref": "call-abc"}), session_id).unwrap();

        assert!(result.success);
        let body: Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(body["mode"], "summary");
        assert!(body["signal_lines"].to_string().contains("error[E0425]"));
        assert!(body["signal_lines"].to_string().contains("warning"));
    }

    #[test]
    fn adaptive_evidence_binary_bytes_are_exact_and_bounded() {
        let _spill = test_lock();
        let _artifact = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let prior =
            crate::artifacts::set_test_artifact_sessions_root(Some(tmp.path().join("sessions")));
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::artifacts::set_test_artifact_sessions_root(self.0.take());
            }
        }
        let _restore = Restore(prior);
        let bytes = b"\0\xffbinary\nDEEP_SENTINEL\x80tail";
        publish_test_evidence("session-a", "art_call-binary", bytes, false);

        let result = execute_tool_in_session(
            json!({"ref": "art_call-binary", "mode": "bytes", "offset": 0, "length": 1024}),
            "session-a",
        )
        .unwrap();
        let body: Value = serde_json::from_str(&result.content).unwrap();
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(body["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, bytes);
        assert_eq!(body["total_bytes"], bytes.len());
    }

    #[test]
    fn adaptive_evidence_retrieves_after_restart_without_memory_state() {
        let _spill = test_lock();
        let _artifact = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let prior =
            crate::artifacts::set_test_artifact_sessions_root(Some(tmp.path().join("sessions")));
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::artifacts::set_test_artifact_sessions_root(self.0.take());
            }
        }
        let _restore = Restore(prior);

        let bytes = b"restart-proof\nDEEP_RESTART_SENTINEL\nend";
        publish_test_evidence("session-restart", "art_call-restart", bytes, false);

        // Construct two independent contexts to model process teardown and
        // resume. Retrieval must depend only on the sealed session artifact
        // and metadata, never an in-memory routing table from publication.
        let first = execute_tool_in_session(
            json!({"ref": "art_call-restart", "mode": "metadata"}),
            "session-restart",
        )
        .unwrap();
        drop(first);
        let resumed = execute_tool_in_session(
            json!({"ref": "art_call-restart", "mode": "bytes", "length": 4096}),
            "session-restart",
        )
        .unwrap();
        let body: Value = serde_json::from_str(&resumed.content).unwrap();
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(body["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, bytes);
        assert_eq!(body["total_bytes"], bytes.len());
    }

    #[test]
    fn adaptive_evidence_distinguishes_corrupt_expired_and_generation_mismatch() {
        let _spill = test_lock();
        let _artifact = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().unwrap();
        let _root = set_spillover_root(tmp.path().join("tool_outputs"));
        let prior =
            crate::artifacts::set_test_artifact_sessions_root(Some(tmp.path().join("sessions")));
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::artifacts::set_test_artifact_sessions_root(self.0.take());
            }
        }
        let _restore = Restore(prior);

        publish_test_evidence("session-a", "art_call-expired", b"expired", true);
        let expired = execute_tool_in_session(json!({"ref": "art_call-expired"}), "session-a")
            .unwrap_err()
            .to_string();
        assert!(expired.contains("expired"), "{expired}");

        let artifact = publish_test_evidence("session-a", "art_call-corrupt", b"original", false);
        let absolute =
            crate::artifacts::session_artifact_absolute_path("session-a", &artifact.storage_path)
                .unwrap();
        std::fs::write(absolute, b"changed").unwrap();
        let corrupt = execute_tool_in_session(json!({"ref": "art_call-corrupt"}), "session-a")
            .unwrap_err()
            .to_string();
        assert!(corrupt.contains("corrupt"), "{corrupt}");

        publish_test_evidence("session-a", "art_call-generation", b"stable", false);
        let mismatch = execute_tool_in_session(
            json!({"ref": "art_call-generation", "generation": 2}),
            "session-a",
        )
        .unwrap_err()
        .to_string();
        assert!(mismatch.contains("generation"), "{mismatch}");
    }

    #[test]
    fn query_returns_matching_line_with_context() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let session_id = "session-legacy-query";
        write_owned_legacy(
            "call-query",
            "one\ntwo before\nneedle here\nafter\nlast",
            session_id,
        );

        let result = execute_tool_in_session(
            json!({
                "ref": "tool_result:call-query",
                "mode": "query",
                "query": "needle",
                "context_lines": 1
            }),
            session_id,
        )
        .unwrap();

        let body: Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(body["matched_lines"], 1);
        let rendered = body["results"].to_string();
        assert!(rendered.contains("2: two before"));
        assert!(rendered.contains("3: needle here"));
        assert!(rendered.contains("4: after"));
    }

    #[test]
    fn lines_mode_accepts_filename_inside_spillover_root() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("tool_outputs");
        let _guard = set_spillover_root(root.clone());
        let session_id = "session-legacy-lines";
        write_owned_legacy("call-lines", "a\nb\nc\nd", session_id);

        let result = execute_tool_in_session(
            json!({
                "ref": "call-lines.txt",
                "mode": "lines",
                "lines": "2-3"
            }),
            session_id,
        )
        .unwrap();

        let body: Value = serde_json::from_str(&result.content).unwrap();
        let excerpt = body["excerpt"].as_str().unwrap();
        assert!(excerpt.contains("2: b"));
        assert!(excerpt.contains("3: c"));
        assert!(!excerpt.contains("1: a"));
        assert!(!excerpt.contains("4: d"));
    }

    #[test]
    fn rejects_path_outside_spillover_root() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("tool_outputs");
        fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "secret").unwrap();
        let _guard = set_spillover_root(root);

        let err = execute_tool(json!({"ref": outside.display().to_string()})).unwrap_err();

        // Unauthorized is distinct but non-leaking: no outside path detail is
        // echoed beyond the caller-supplied ref.
        let msg = err.to_string();
        assert!(
            msg.contains("authorize") && msg.contains("active session"),
            "expected non-leaking authorization diagnostic, got: {msg}"
        );
    }

    #[test]
    fn resolves_sha_reference_from_wire_dedup() {
        // A SHA-keyed lookup — emulates what happens when the model
        // sees a `<TOOL_RESULT_REF sha="..." />` block and passes the
        // SHA to retrieve_tool_result.
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let body = "checking crate ... error[E0425]: cannot find value\n".repeat(80);
        let session_id = "session-legacy-sha";
        let (sha, _) = write_owned_sha(&body, session_id);

        // Form: `sha:<hex>`
        let result =
            execute_tool_in_session(json!({"ref": format!("sha:{sha}")}), session_id).unwrap();
        assert!(result.success, "sha:<hex> form should resolve");

        // Form: bare 64-hex
        let result = execute_tool_in_session(json!({"ref": &sha}), session_id).unwrap();
        assert!(result.success, "bare 64-hex form should resolve");
    }

    #[test]
    fn resolves_art_prefix_to_legacy_spillover_id() {
        // The model commonly sees `id: art_call_xyz` in artifact
        // ref blocks. retrieve_tool_result should strip the `art_`
        // prefix and find the legacy `<id>.txt` file if no
        // session-artifact equivalent exists.
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let session_id = "session-legacy-art-prefix";
        write_owned_legacy("call_xyz", "line1\nline2\nline3", session_id);

        let result = execute_tool_in_session(json!({"ref": "art_call_xyz"}), session_id).unwrap();
        assert!(result.success, "art_ prefix should resolve to legacy id");
    }

    #[test]
    fn unowned_and_foreign_legacy_spillovers_fail_closed_without_leaking_content() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let sentinel = "SESSION_A_PRIVATE_SENTINEL";

        crate::tools::truncate::write_spillover("call-unowned", sentinel).unwrap();
        let unowned =
            execute_tool_in_session(json!({"ref": "call-unowned", "mode": "bytes"}), "session-b")
                .unwrap_err()
                .to_string();
        assert!(unowned.contains("no verifiable session owner"), "{unowned}");
        assert!(!unowned.contains(sentinel), "{unowned}");
        assert!(
            !unowned.contains(tmp.path().to_string_lossy().as_ref()),
            "{unowned}"
        );

        write_owned_legacy("call-foreign", sentinel, "session-a");
        let foreign =
            execute_tool_in_session(json!({"ref": "call-foreign", "mode": "bytes"}), "session-b")
                .unwrap_err()
                .to_string();
        assert!(foreign.contains("another session"), "{foreign}");
        assert!(!foreign.contains(sentinel), "{foreign}");
        assert!(
            !foreign.contains(tmp.path().to_string_lossy().as_ref()),
            "{foreign}"
        );
    }

    #[test]
    fn owned_legacy_digest_mismatch_is_distinct_from_unauthorized() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let path = write_owned_legacy("call-corrupt-owned", "original", "session-a");
        std::fs::write(path, "changed").unwrap();

        let error = execute_tool_in_session(json!({"ref": "call-corrupt-owned"}), "session-a")
            .unwrap_err()
            .to_string();
        assert!(error.contains("content is corrupt"), "{error}");
        assert!(!error.contains("another session"), "{error}");
    }

    #[test]
    fn forkguard_legacy_tool_result_reads_both_verified_storage_roots() {
        use crate::test_support::{EnvVarGuard, lock_test_env};
        use crate::tools::truncate::{
            legacy_spillover_sha_file_name, legacy_spillover_storage_roots,
            publish_spillover_ownership_for_call,
        };

        let _env = lock_test_env();
        let _spillover = test_lock();
        let temp = tempdir().unwrap();
        let _home = EnvVarGuard::set("HOME", temp.path());
        let _profile = EnvVarGuard::set("USERPROFILE", temp.path());
        let roots = legacy_spillover_storage_roots();
        assert_eq!(roots.len(), 2);
        for root in &roots {
            fs::create_dir_all(root).unwrap();
        }
        let owner = "work-two-layouts";
        let call = "call-retained";
        let body = b"synthetic retained output from the older layout";
        let historic = roots[1].join("call-retained.txt");
        fs::write(&historic, body).unwrap();
        publish_spillover_ownership_for_call(&historic, owner, call, body).unwrap();
        let primary = roots[0].join("call-retained.txt");
        fs::write(&primary, b"an incomplete newer copy").unwrap();
        publish_spillover_ownership_for_call(&primary, owner, call, body).unwrap();

        let sha = crate::hashing::sha256_hex(body);
        let historical_sha = roots[1].join(legacy_spillover_sha_file_name(&sha).unwrap());
        fs::write(&historical_sha, body).unwrap();
        publish_spillover_ownership_for_call(&historical_sha, owner, call, body).unwrap();

        for reference in [
            json!({"ref": call, "ref_kind":"tool_call_id", "mode":"tail"}),
            json!({"ref": historic, "mode":"tail"}),
            json!({"ref": format!("sha:{sha}"), "mode":"tail"}),
        ] {
            let result = execute_tool_in_session(reference, owner).unwrap();
            assert!(result.content.contains(std::str::from_utf8(body).unwrap()));
        }
        assert!(read_session_tool_receipt(owner, call, "fixture").is_none());
    }

    #[test]
    fn not_found_error_lists_tried_candidates_and_accepted_forms() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _guard = set_spillover_root(tmp.path().join("tool_outputs"));
        fs::create_dir_all(tmp.path().join("tool_outputs")).unwrap();

        let err = execute_tool(json!({"ref": "definitely_missing_id"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"), "got: {msg}");
        assert!(msg.contains("active session"), "got: {msg}");
        assert!(msg.contains("art_<id>"), "got: {msg}");
        assert!(!msg.contains("tool_outputs"), "storage root leaked: {msg}");
        assert!(
            !msg.contains(tmp.path().to_string_lossy().as_ref()),
            "path leaked: {msg}"
        );
    }

    #[test]
    fn resolves_art_prefix_via_session_artifacts() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _spill_guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let _art_guard = {
            let prior = crate::artifacts::set_test_artifact_sessions_root(Some(
                tmp.path().join("sessions"),
            ));
            scopeguard_for_test(prior)
        };
        let session_id = "session-abc";
        let body = "this is the canonical session artifact body, not a legacy file";
        crate::artifacts::write_session_artifact(session_id, "art_call_real", body).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let workspace_tmp = tempdir().unwrap();
        let ctx = ToolContext::new(workspace_tmp.path()).with_state_namespace(session_id);
        let result = runtime
            .block_on(RetrieveToolResultTool.execute(json!({"ref": "art_call_real"}), &ctx))
            .expect("art_<id> should resolve via session artifacts");
        assert!(result.success);
        let payload: Value = serde_json::from_str(&result.content).unwrap();
        assert!(
            payload
                .to_string()
                .contains("canonical session artifact body"),
            "summary should pull from session artifact, got: {payload}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_inside_session_artifacts() {
        let _lock = test_lock();
        let tmp = tempdir().unwrap();
        let _spill_guard = set_spillover_root(tmp.path().join("tool_outputs"));
        let _art_guard = {
            let prior = crate::artifacts::set_test_artifact_sessions_root(Some(
                tmp.path().join("sessions"),
            ));
            scopeguard_for_test(prior)
        };
        let session_id = "session-xyz";
        // Plant a sensitive file outside the artifact dir.
        let secret = tmp.path().join("secret.txt");
        fs::write(&secret, "do not leak").unwrap();
        // Create the artifact dir, then drop a symlink inside it
        // pointing at the secret.
        let art_dir = tmp
            .path()
            .join("sessions")
            .join(session_id)
            .join("artifacts");
        fs::create_dir_all(&art_dir).unwrap();
        std::os::unix::fs::symlink(&secret, art_dir.join("art_evil.txt")).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let workspace_tmp = tempdir().unwrap();
        let ctx = ToolContext::new(workspace_tmp.path()).with_state_namespace(session_id);
        let result =
            runtime.block_on(RetrieveToolResultTool.execute(json!({"ref": "art_evil"}), &ctx));
        let err = result.expect_err("symlink artifact must not resolve");
        assert!(
            err.to_string().contains("not found"),
            "expected `not found`, got: {err}"
        );
    }

    struct ArtifactRootGuard {
        prior: Option<PathBuf>,
    }
    impl Drop for ArtifactRootGuard {
        fn drop(&mut self) {
            crate::artifacts::set_test_artifact_sessions_root(self.prior.take());
        }
    }
    fn scopeguard_for_test(prior: Option<PathBuf>) -> ArtifactRootGuard {
        ArtifactRootGuard { prior }
    }

    /// The real schema through the real pipeline: every parameter except
    /// `ref` is optional, so the strict pass removes all of them and the
    /// tool ships `strict: true` able only to summarize — six of seven
    /// modes (`metadata`, `head`, `tail`, `lines`, `query`, and offset
    /// `bytes`) become unreachable while the generic removal note tells
    /// the model never to send exactly the parameters that select and
    /// feed them. The per-tool contract is the
    /// `STRICT_REMOVAL_CONTEXT_NOTES` entry (schema_sanitize.rs): this
    /// pin keeps the schema shape and the note sentence honest, and the
    /// census manifest pin (core/engine/tests.rs) keeps the entry
    /// itself from being deleted.
    #[test]
    fn strict_mode_keeps_retrieval_strict_with_its_summary_only_note() {
        let tool = RetrieveToolResultTool;
        let schema = tool.input_schema();
        assert_eq!(schema["required"], json!(["ref"]));
        assert!(schema["properties"]["mode"].is_object());
        assert!(schema["properties"]["query"].is_object());
        assert!(schema["properties"]["lines"].is_object());

        let mut tools = vec![crate::models::Tool {
            tool_type: None,
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            input_schema: schema.clone(),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }];

        assert!(
            crate::tools::schema_sanitize::prepare_tools_for_strict_mode(&mut tools),
            "retrieve_tool_result keeps strict mode: the `ref`+summary path stays fully functional"
        );
        let shipped = &tools[0];
        assert_eq!(shipped.strict, Some(true));
        let shipped_properties = shipped
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("the shipped schema carries a properties map");
        assert_eq!(
            shipped_properties.keys().collect::<Vec<_>>(),
            vec!["ref"],
            "strict ships `ref` alone; every mode-selecting parameter is removed"
        );
        let (_, note) = crate::tools::schema_sanitize::STRICT_REMOVAL_CONTEXT_NOTES
            .iter()
            .find(|(name, _)| *name == "retrieve_tool_result")
            .expect("the context-note entry must exist — a deletion turns the census manifest and this expect red together");
        assert!(
            shipped.description.contains(note),
            "the context note must render verbatim; got: {}",
            shipped.description
        );
        // The generic removal note names every removed optional, so the
        // description must disclose `mode` as a removed parameter — the
        // capability loss itself is what the context note above names.
        assert!(
            shipped.description.contains("must not be sent:")
                && shipped.description.contains("`mode`"),
            "the generic removal note must render and disclose `mode` as removed; got: {}",
            shipped.description
        );
    }
}
