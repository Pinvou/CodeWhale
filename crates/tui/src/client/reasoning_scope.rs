use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::header::HeaderMap;
use ring::{hmac, rand::SecureRandom};
use subtle::ConstantTimeEq;

use crate::models::{ContentBlock, Message, MessageRequest, OpaqueReasoningState};

const KEY_BYTES: usize = 32;
pub(super) const KEY_FILE: &str = "responses-replay-key";
const MIXED_PROOF_PREFIX: &str = "mixed-v1:";
pub(super) const MAX_MIXED_REPLAY_BYTES: usize = 1024 * 1024;

fn mixed_proof_parts(proof: &str) -> Option<(&str, &str)> {
    let (tag, output) = proof.strip_prefix(MIXED_PROOF_PREFIX)?.split_once(':')?;
    (tag.len() == 43 && output.len() <= (MAX_MIXED_REPLAY_BYTES * 4).div_ceil(3))
        .then_some((tag, output))
}

fn has_mixed_proof(state: &OpaqueReasoningState) -> bool {
    state
        .endpoint
        .as_deref()
        .is_some_and(|proof| proof.starts_with(MIXED_PROOF_PREFIX))
}

/// Estimate replayed JSON bytes from the unpadded base64 length, without
/// decoding, verifying, or counting the local proof envelope as model input.
pub(crate) fn mixed_responses_replay_bytes(state: &OpaqueReasoningState) -> usize {
    state
        .endpoint
        .as_deref()
        .and_then(mixed_proof_parts)
        .map_or(0, |(_, output)| output.len() * 3 / 4)
}

pub(crate) fn omit_mixed_responses_proof(state: &mut OpaqueReasoningState) {
    if has_mixed_proof(state) {
        state.endpoint = None;
    }
}

pub(super) fn has_mixed_history(messages: &[Message]) -> bool {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| match block {
            ContentBlock::Thinking {
                state: Some(state), ..
            } => has_mixed_proof(state),
            _ => false,
        })
}

pub(super) fn has_authenticated_transport(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    if url.scheme() == "https" {
        return true;
    }
    // In-process unit tests use controlled loopback peers to exercise SSE.
    #[cfg(test)]
    if url.scheme() == "http"
        && url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback())
    {
        return true;
    }
    false
}

#[derive(Clone)]
pub(super) struct ReplayScope {
    tag: String,
    key: hmac::Key,
}

/// Feed the existing JSON proof identity directly into HMAC instead of
/// allocating a second potentially large copy of encrypted reasoning.
struct MacWriter<'a>(&'a mut hmac::Context);

impl Write for MacWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ReplayScope {
    pub(super) fn tag(&self) -> &str {
        &self.tag
    }

    fn authenticate_item(
        &self,
        state: &OpaqueReasoningState,
        mixed_output: Option<&[u8]>,
    ) -> Option<hmac::Tag> {
        if state.encrypted_content.len() > MAX_MIXED_REPLAY_BYTES {
            return None;
        }
        let mut context = hmac::Context::with_key(&self.key);
        if mixed_output.is_some() {
            context.update(b"responses-mixed-output-v1\0");
        }
        serde_json::to_writer(
            MacWriter(&mut context),
            &(
                "responses-replay-item-v2",
                &self.tag,
                &state.provider,
                &state.api,
                &state.model,
                &state.id,
                &state.encrypted_content,
            ),
        )
        .ok()?;
        if let Some(output) = mixed_output {
            context.update(&[0]);
            context.update(output);
        }
        Some(context.sign())
    }

    pub(super) fn sign_item(&self, state: &OpaqueReasoningState) -> Option<String> {
        let tag = self.authenticate_item(state, None)?;
        Some(format!("v2:{}", URL_SAFE_NO_PAD.encode(tag.as_ref())))
    }

    pub(super) fn verifies_item(&self, state: &OpaqueReasoningState) -> bool {
        let Some(encoded) = state
            .endpoint
            .as_deref()
            .and_then(|value| value.strip_prefix("v2:"))
        else {
            return false;
        };
        if encoded.len() != 43 {
            return false;
        }
        let (Ok(tag), Some(expected)) = (
            URL_SAFE_NO_PAD.decode(encoded),
            self.authenticate_item(state, None),
        ) else {
            return false;
        };
        bool::from(expected.as_ref().ct_eq(tag.as_slice()))
    }

    pub(super) fn sign_mixed_output(
        &self,
        state: &OpaqueReasoningState,
        output: &[serde_json::Value],
    ) -> Option<String> {
        let mut counter = crate::utils::CountingWriter::new();
        serde_json::to_writer(&mut counter, output).ok()?;
        if counter.count() > MAX_MIXED_REPLAY_BYTES {
            return None;
        }
        let mut encoded = Vec::with_capacity(counter.count());
        serde_json::to_writer(&mut encoded, output).ok()?;
        let tag = self.authenticate_item(state, Some(&encoded))?;
        Some(format!(
            "{MIXED_PROOF_PREFIX}{}:{}",
            URL_SAFE_NO_PAD.encode(tag.as_ref()),
            URL_SAFE_NO_PAD.encode(encoded)
        ))
    }

    pub(super) fn verified_mixed_output(
        &self,
        state: &OpaqueReasoningState,
    ) -> Option<(Vec<serde_json::Value>, usize)> {
        let (tag, output) = mixed_proof_parts(state.endpoint.as_deref()?)?;
        let output = URL_SAFE_NO_PAD.decode(output).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        let expected = self.authenticate_item(state, Some(&output))?;
        if !bool::from(expected.as_ref().ct_eq(tag.as_slice())) {
            return None;
        }
        Some((serde_json::from_slice(&output).ok()?, output.len()))
    }

    pub(super) fn verify_request_items(&self, request: &mut MessageRequest) {
        for message in &mut request.messages {
            for block in &mut message.content {
                if let ContentBlock::Thinking {
                    state: Some(state), ..
                } = block
                {
                    // The mixed-output proof is verified together with its
                    // persisted assistant message by the Responses encoder.
                    // Ordinary items retain the existing in-memory marker.
                    if !has_mixed_proof(state) {
                        state.endpoint = self.verifies_item(state).then(|| self.tag.clone());
                    }
                }
            }
        }
    }
}

pub(super) fn for_route(
    base_url: &str,
    default_headers: &HeaderMap,
    codex_account: Option<&str>,
    host_scope: Option<&[u8]>,
) -> Result<ReplayScope> {
    #[cfg(test)]
    let home = crate::test_support::unsealed_test_state_root();
    #[cfg(not(test))]
    let home = codewhale_paths::codewhale_home()?.context("missing CodeWhale runtime home")?;

    #[cfg(test)]
    let key = load_or_create_fixture_key(&home).context("loading Responses replay key")?;
    #[cfg(not(test))]
    let key = load_or_create_key(&home).context("loading Responses replay key")?;
    let tag = scope(&key, base_url, default_headers, codex_account, host_scope)?;
    Ok(ReplayScope {
        tag,
        key: hmac::Key::new(hmac::HMAC_SHA256, &key),
    })
}

fn scope(
    key: &[u8; KEY_BYTES],
    base_url: &str,
    default_headers: &HeaderMap,
    codex_account: Option<&str>,
    host_scope: Option<&[u8]>,
) -> Result<String> {
    // Include each configured wire header, even if its name has no recognizable
    // auth prefix. A gateway can select its tenant through any header or query.
    let headers: BTreeMap<_, _> = default_headers
        .keys()
        .map(|name| {
            (
                name.as_str(),
                default_headers
                    .get_all(name)
                    .iter()
                    .map(|value| value.as_bytes())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let input = serde_json::to_vec(&(
        "responses-replay-v2",
        base_url,
        headers,
        codex_account,
        host_scope,
    ))?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&key, &input);
    Ok(format!("v2:{}", crate::hashing::hex_bytes(tag.as_ref())))
}

fn read_key(path: &Path) -> Result<[u8; KEY_BYTES]> {
    let mut bytes = Vec::new();
    crate::external_credentials::open_secure_regular_file(path, true)?
        .take((KEY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("invalid replay key length"))
}

fn private_replay_key_tempfile(home: &Path) -> io::Result<tempfile::NamedTempFile> {
    #[cfg(windows)]
    {
        tempfile::Builder::new().make_in(
            home,
            crate::external_credentials::create_private_windows_file,
        )
    }
    #[cfg(not(windows))]
    {
        tempfile::NamedTempFile::new_in(home)
    }
}

#[cfg(windows)]
fn publish_replay_key(pending: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    pending
        .persist_noclobber(path)
        .map(|_| ())
        .map_err(|error| error.error)
}

#[cfg(any(
    target_os = "android",
    target_os = "linux",
    target_vendor = "apple",
    target_os = "redox",
))]
fn publish_replay_key(pending: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;

    // A hard-link fallback can leave two names for the key after a crash,
    // which the secure single-link reader correctly rejects. Only publish
    // through an atomic rename that cannot replace another creator's key.
    renameat_with(CWD, pending.path(), CWD, path, RenameFlags::NOREPLACE).map_err(|error| {
        if matches!(error, Errno::NOSYS | Errno::INVAL | Errno::NOTSUP) {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem does not support atomic replay key publication",
            )
        } else {
            error.into()
        }
    })?;
    // The temporary name is gone. Disarm cleanup so another file created
    // at that old name cannot be removed when the temporary handle drops.
    pending.keep().map(|_| ()).map_err(|error| error.error)
}

#[cfg(not(any(
    windows,
    target_os = "android",
    target_os = "linux",
    target_vendor = "apple",
    target_os = "redox",
)))]
fn publish_replay_key(_pending: tempfile::NamedTempFile, _path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "platform does not support atomic replay key publication",
    ))
}

fn load_or_create_key(home: &Path) -> Result<[u8; KEY_BYTES]> {
    fs::create_dir_all(home)?;
    let home = fs::canonicalize(home)?;
    let path = home.join(KEY_FILE);
    match read_key(&path) {
        Ok(key) => return Ok(key),
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) => {}
        Err(err) => return Err(err),
    }
    let mut pending = private_replay_key_tempfile(&home)?;
    let mut key = [0; KEY_BYTES];
    ring::rand::SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("failed to generate replay key"))?;
    pending.write_all(&key)?;
    pending.as_file().sync_all()?;
    match publish_replay_key(pending, &path) {
        Ok(()) => read_key(&path),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_key(&path),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
fn load_or_create_fixture_key(home: &Path) -> Result<[u8; KEY_BYTES]> {
    // On Unix platforms without atomic publication, replay itself still
    // supports existing private keys. Pre-provision isolated test fixtures
    // there; the dedicated production-path test covers creation refusal.
    #[cfg(all(
        unix,
        not(any(
            target_os = "android",
            target_os = "linux",
            target_vendor = "apple",
            target_os = "redox",
        )),
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        static FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = FIXTURE_LOCK.lock().unwrap();
        let path = fs::canonicalize(home)?.join(KEY_FILE);
        if !path.try_exists()? {
            let mut key = [0; KEY_BYTES];
            ring::rand::SystemRandom::new()
                .fill(&mut key)
                .map_err(|_| anyhow!("failed to generate fixture replay key"))?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?
                .write_all(&key)?;
        }
    }
    load_or_create_key(home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_replay_witness_counts_toward_context_pressure() {
        use crate::compaction::{
            CompactionConfig, CompactionDecision, CompactionRefusal, PreparedCompactionEnvelope,
            compaction_decision_with_billed, estimate_input_tokens_for_pressure,
            estimate_tokens_for_message,
        };
        use crate::models::Role;

        let scope = ReplayScope {
            tag: "fixture-route".to_owned(),
            key: hmac::Key::new(hmac::HMAC_SHA256, &[1; KEY_BYTES]),
        };
        let mut state = OpaqueReasoningState {
            provider: "custom/test".to_owned(),
            api: "openai-responses".to_owned(),
            model: "test-model".to_owned(),
            id: Some("rs_fixture".to_owned()),
            encrypted_content: "opaque-fixture".repeat(512),
            endpoint: None,
        };
        let text = "Reviewing the fixture.".repeat(64);
        let arguments = serde_json::json!({"label": "fixture".repeat(256)});
        let output = [
            serde_json::json!({"type":"reasoning", "id":"rs_fixture", "summary":[],
                "encrypted_content":state.encrypted_content}),
            serde_json::json!({"type":"message", "id":"msg_fixture", "role":"assistant",
                "status":"completed", "content":[{"type":"output_text", "text":text, "annotations":[]}]}),
            serde_json::json!({"type":"function_call", "id":"fc_fixture", "call_id":"call_fixture",
                "name":"fixture_tool", "status":"completed", "arguments":arguments.to_string()}),
        ];
        state.endpoint = scope.sign_mixed_output(&state, &output);
        assert_eq!(scope.verified_mixed_output(&state).unwrap().0, output);
        let wire_bytes = serde_json::to_vec(&output).unwrap().len();
        assert_eq!(mixed_responses_replay_bytes(&state), wire_bytes);
        let proof_tokens = wire_bytes.div_ceil(4);
        let mut message = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                    state: Some(state.clone()),
                    redacted_data: None,
                    reasoning_details: None,
                },
                ContentBlock::Text {
                    text,
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_fixture".to_owned(),
                    name: "fixture_tool".to_owned(),
                    input: arguments,
                    caller: None,
                    thought_signature: None,
                },
            ],
        };
        let witness_message = message.clone();
        let mixed_pressure =
            estimate_input_tokens_for_pressure(std::slice::from_ref(&message), None);
        let mixed_tokens = estimate_tokens_for_message(&message, true);
        let without_thinking = estimate_tokens_for_message(&message, false);
        let ContentBlock::Thinking {
            state: Some(ordinary),
            ..
        } = &mut message.content[0]
        else {
            unreachable!();
        };
        ordinary.endpoint = scope.sign_item(ordinary);
        assert_eq!(mixed_responses_replay_bytes(ordinary), 0);
        let ordinary_tokens = estimate_tokens_for_message(&message, true);
        assert!(proof_tokens > ordinary_tokens);
        assert_eq!(mixed_tokens, ordinary_tokens);
        let ordinary_pressure =
            estimate_input_tokens_for_pressure(std::slice::from_ref(&message), None);
        assert_eq!(
            mixed_pressure - ordinary_pressure,
            proof_tokens - ordinary_tokens
        );
        assert_eq!(
            estimate_tokens_for_message(&message, false),
            without_thinking
        );

        let prompt = |text: &str| Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
                cache_control: None,
            }],
        };
        let result: Message = serde_json::from_value(serde_json::json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_fixture", "content": "done"}
            ]
        }))
        .unwrap();
        let earlier = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "Earlier reply.".to_owned(),
                cache_control: None,
            }],
        };
        let mut messages = vec![
            prompt("Earlier question."),
            earlier.clone(),
            prompt("Another question."),
            earlier,
            prompt("Review the fixture."),
            witness_message,
            result,
        ];
        let prepared = PreparedCompactionEnvelope::new(CompactionConfig {
            enabled: true,
            token_threshold: proof_tokens,
            ..Default::default()
        });
        assert!(matches!(
            compaction_decision_with_billed(&messages, None, &prepared, None),
            CompactionDecision::Refused(CompactionRefusal::RetainedFloor { .. })
        ));
        // The witness alone can fit while its normal, bounded tool result
        // puts the retained last round beyond the trigger.
        let mut aggregate = messages.clone();
        let bounded_result: Message = serde_json::from_value(serde_json::json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_fixture",
                    "content": "fixture result ".repeat(500)}
            ]
        }))
        .unwrap();
        *aggregate.last_mut().unwrap() = bounded_result;
        let aggregate_threshold = proof_tokens.saturating_add(1024);
        let aggregate_prepared = PreparedCompactionEnvelope::new(CompactionConfig {
            enabled: true,
            token_threshold: aggregate_threshold,
            ..Default::default()
        });
        assert!(estimate_input_tokens_for_pressure(&aggregate, None) >= aggregate_threshold);
        assert!(matches!(
            compaction_decision_with_billed(&aggregate, None, &aggregate_prepared, None),
            CompactionDecision::Refused(CompactionRefusal::RetainedFloor { .. })
        ));
        // Older tool results within the same last round are mechanically
        // pruned before summary. The old history still requires a summary;
        // the pruned round can now fit, without discarding its witness.
        aggregate[1].content = vec![ContentBlock::Text {
            text: "older conversation context ".repeat(5000),
            cache_control: None,
        }];
        for index in 0..3 {
            let id = format!("call_extra_{index}");
            let tool: Message = serde_json::from_value(serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": id, "name": "fixture_tool", "input": {"label": index}}
                ]
            }))
            .unwrap();
            let output: Message = serde_json::from_value(serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": id, "content": "done"}
                ]
            }))
            .unwrap();
            aggregate.extend([tool, output]);
        }
        assert!(estimate_tokens_for_message(&aggregate[1], true) > aggregate_threshold);
        assert!(matches!(
            compaction_decision_with_billed(&aggregate, None, &aggregate_prepared, None),
            CompactionDecision::Compact
        ));
        let next_tool: Message = serde_json::from_value(serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "tool_use", "id": "call_next", "name": "fixture_tool", "input": {"label": "next"}}
            ]
        }))
        .unwrap();
        let next_result: Message = serde_json::from_value(serde_json::json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_next", "content": "done"}
            ]
        }))
        .unwrap();
        messages.extend([prompt("Continue the review."), next_tool, next_result]);
        assert!(matches!(
            compaction_decision_with_billed(&messages, None, &prepared, None),
            CompactionDecision::Compact
        ));
    }

    #[test]
    fn replay_scope_binds_tenant_headers_and_account_without_serializing_them() {
        let home = tempfile::tempdir().unwrap();
        let key = load_or_create_fixture_key(home.path()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer fixture-only-key".parse().unwrap());
        let endpoint = "https://models.example.invalid/v1?tenant=fixture-tenant";
        let captured = scope(&key, endpoint, &headers, Some("account-a"), None).unwrap();
        assert_eq!(
            captured,
            scope(
                &load_or_create_fixture_key(home.path()).unwrap(),
                endpoint,
                &headers,
                Some("account-a"),
                None,
            )
            .unwrap()
        );
        assert_ne!(
            captured,
            scope(
                &key,
                "https://models.example.invalid/v1?tenant=other",
                &headers,
                Some("account-a"),
                None,
            )
            .unwrap()
        );
        assert_ne!(
            captured,
            scope(&key, endpoint, &headers, Some("account-b"), None).unwrap()
        );
        assert_ne!(
            scope(&key, endpoint, &headers, Some("account-a"), Some(b"host-a")).unwrap(),
            scope(&key, endpoint, &headers, Some("account-a"), Some(b"host-b")).unwrap(),
        );
        headers.insert(
            "authorization",
            "Bearer replacement-fixture".parse().unwrap(),
        );
        assert_ne!(
            captured,
            scope(&key, endpoint, &headers, Some("account-a"), None).unwrap()
        );
        for value in ["fixture-tenant", "fixture-only-key", "account-a"] {
            assert!(!captured.contains(value));
        }
    }

    #[test]
    fn replay_proof_authenticates_the_exact_opaque_item_and_route() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[1; KEY_BYTES]);
        let scope = ReplayScope {
            tag: "test-route".to_owned(),
            key: key.clone(),
        };
        let mut captured = OpaqueReasoningState {
            provider: "custom/test".to_owned(),
            api: "openai-responses".to_owned(),
            model: "test-model".to_owned(),
            id: Some("rs_test".to_owned()),
            encrypted_content: "test-fixture".to_owned(),
            endpoint: None,
        };
        captured.endpoint = scope.sign_item(&captured);
        assert!(scope.verifies_item(&captured));
        let mut mixed = captured.clone();
        let mut output = [serde_json::json!({"type": "message", "phase": "commentary"})];
        mixed.endpoint = scope.sign_mixed_output(&mixed, &output);
        assert_eq!(scope.verified_mixed_output(&mixed).unwrap().0, output);
        let (tag, _) = mixed_proof_parts(mixed.endpoint.as_deref().unwrap()).unwrap();
        output[0]["phase"] = serde_json::json!("final_answer");
        mixed.endpoint = Some(format!(
            "{MIXED_PROOF_PREFIX}{tag}:{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&output).unwrap())
        ));
        assert!(scope.verified_mixed_output(&mixed).is_none());
        assert!(
            !ReplayScope {
                tag: "other-route".to_owned(),
                key,
            }
            .verifies_item(&captured)
        );
        let mut different_item = captured.clone();
        different_item.id = Some("rs_different".to_owned());
        assert!(!scope.verifies_item(&different_item));
        captured.encrypted_content = "different-test-fixture".to_owned();
        assert!(!scope.verifies_item(&captured));
    }

    #[test]
    fn streamed_proofs_are_byte_compatible_with_persisted_legacy_proofs() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[2; KEY_BYTES]);
        let scope = ReplayScope {
            tag: "fixture-route".to_owned(),
            key: key.clone(),
        };
        let mut state = OpaqueReasoningState {
            provider: "fixture/provider".to_owned(),
            api: "openai-responses".to_owned(),
            model: "fixture-model".to_owned(),
            id: Some("fixture-id".to_owned()),
            encrypted_content: "opaque \" \\ \n 漢字".repeat(16_384),
            endpoint: None,
        };
        let legacy_item = serde_json::to_vec(&(
            "responses-replay-item-v2",
            &scope.tag,
            &state.provider,
            &state.api,
            &state.model,
            &state.id,
            &state.encrypted_content,
        ))
        .unwrap();
        let proof = format!(
            "v2:{}",
            URL_SAFE_NO_PAD.encode(hmac::sign(&key, &legacy_item).as_ref())
        );
        assert_eq!(scope.sign_item(&state).as_deref(), Some(proof.as_str()));
        state.endpoint = Some(proof);
        assert!(scope.verifies_item(&state));

        let output = [serde_json::json!({"type":"message","content":"fixture\ntext"})];
        let encoded = serde_json::to_vec(&output).unwrap();
        let mut legacy_mixed = b"responses-mixed-output-v1\0".to_vec();
        legacy_mixed.extend_from_slice(&legacy_item);
        legacy_mixed.push(0);
        legacy_mixed.extend_from_slice(&encoded);
        let proof = format!(
            "{MIXED_PROOF_PREFIX}{}:{}",
            URL_SAFE_NO_PAD.encode(hmac::sign(&key, &legacy_mixed).as_ref()),
            URL_SAFE_NO_PAD.encode(encoded)
        );
        assert_eq!(
            scope.sign_mixed_output(&state, &output).as_deref(),
            Some(proof.as_str())
        );
        state.endpoint = Some(proof);
        assert_eq!(scope.verified_mixed_output(&state).unwrap().0, output);
        state.encrypted_content.push('x');
        assert!(scope.verified_mixed_output(&state).is_none());

        let mut largest_output = vec![serde_json::json!("a".repeat(MAX_MIXED_REPLAY_BYTES - 4))];
        let wire_bytes = serde_json::to_vec(&largest_output).unwrap();
        assert_eq!(wire_bytes.len(), MAX_MIXED_REPLAY_BYTES);
        let largest_proof = scope.sign_mixed_output(&state, &largest_output).unwrap();
        state.endpoint = Some(largest_proof.clone());
        let (verified, size) = scope.verified_mixed_output(&state).unwrap();
        assert_eq!(verified, largest_output);
        assert_eq!(size, MAX_MIXED_REPLAY_BYTES);

        let extended_proof = format!("{largest_proof}AA");
        assert!(mixed_proof_parts(&extended_proof).is_none());
        state.endpoint = Some(extended_proof);
        assert!(scope.verified_mixed_output(&state).is_none());
        largest_output[0] = serde_json::json!("a".repeat(MAX_MIXED_REPLAY_BYTES - 3));
        assert!(scope.sign_mixed_output(&state, &largest_output).is_none());

        state.encrypted_content = "a".repeat(MAX_MIXED_REPLAY_BYTES);
        state.endpoint = scope.sign_item(&state);
        assert!(scope.verifies_item(&state));
        state.endpoint = scope.sign_mixed_output(&state, &output);
        assert_eq!(scope.verified_mixed_output(&state).unwrap().0, output);
        state.encrypted_content.push('a');
        assert!(scope.sign_item(&state).is_none());
        assert!(scope.sign_mixed_output(&state, &output).is_none());
        assert!(scope.verified_mixed_output(&state).is_none());
    }

    #[test]
    fn persisted_replay_proofs_require_the_original_runtime_key() {
        let home = tempfile::tempdir().unwrap();
        let restore_scope = || {
            let key = load_or_create_fixture_key(home.path()).unwrap();
            ReplayScope {
                tag: scope(
                    &key,
                    "https://models.example.invalid/v1",
                    &HeaderMap::new(),
                    None,
                    None,
                )
                .unwrap(),
                key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            }
        };
        let original = restore_scope();
        let mut ordinary = OpaqueReasoningState {
            provider: "custom/test".to_owned(),
            api: "openai-responses".to_owned(),
            model: "test-model".to_owned(),
            id: Some("rs_test".to_owned()),
            encrypted_content: "test-fixture".to_owned(),
            endpoint: None,
        };
        ordinary.endpoint = original.sign_item(&ordinary);
        let output = [serde_json::json!({"type": "message", "phase": "commentary"})];
        let mut mixed = ordinary.clone();
        mixed.endpoint = original.sign_mixed_output(&mixed, &output);
        let saved = serde_json::to_vec(&(ordinary, mixed)).unwrap();
        let (ordinary, mixed): (OpaqueReasoningState, OpaqueReasoningState) =
            serde_json::from_slice(&saved).unwrap();

        let restored = restore_scope();
        assert!(restored.verifies_item(&ordinary));
        assert_eq!(restored.verified_mixed_output(&mixed).unwrap().0, output);

        fs::remove_file(home.path().join(KEY_FILE)).unwrap();
        let recreated = restore_scope();
        assert_ne!(restored.tag(), recreated.tag());
        assert!(!recreated.verifies_item(&ordinary));
        assert!(recreated.verified_mixed_output(&mixed).is_none());
        let mut new_item = ordinary;
        new_item.endpoint = recreated.sign_item(&new_item);
        assert!(recreated.verifies_item(&new_item));
    }

    #[test]
    fn replay_key_rejects_invalid_lengths_without_replacing_the_file() {
        let home = tempfile::tempdir().unwrap();
        load_or_create_fixture_key(home.path()).unwrap();
        let path = home.path().join(KEY_FILE);
        for length in [KEY_BYTES - 1, KEY_BYTES + 1] {
            let malformed = vec![0; length];
            fs::write(&path, &malformed).unwrap();
            assert!(load_or_create_key(home.path()).is_err());
            assert_eq!(fs::read(&path).unwrap(), malformed);
        }
    }

    #[cfg(any(
        windows,
        target_os = "android",
        target_os = "linux",
        target_vendor = "apple",
        target_os = "redox",
    ))]
    #[test]
    fn replay_key_concurrent_creators_and_late_publication_preserve_the_winner() {
        let directory = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(directory.path()).unwrap();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let creators: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        load_or_create_key(&home).unwrap()
                    })
                })
                .collect();
            let keys: Vec<_> = creators
                .into_iter()
                .map(|creator| creator.join().unwrap())
                .collect();
            let winner = read_key(&home.join(KEY_FILE)).unwrap();
            assert!(keys.iter().all(|key| *key == winner));
            // A key that was already published before a later attempt must
            // also be preserved, independently of thread scheduling.
            let mut pending = private_replay_key_tempfile(&home).unwrap();
            let mut replacement = winner;
            replacement[0] ^= 1;
            pending.write_all(&replacement).unwrap();
            pending.as_file().sync_all().unwrap();
            let temp_path = pending.path().to_owned();
            assert_eq!(
                publish_replay_key(pending, &home.join(KEY_FILE))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert!(!temp_path.exists());
            assert_eq!(read_key(&home.join(KEY_FILE)).unwrap(), winner);
            assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
        });
    }

    #[cfg(all(
        unix,
        not(any(
            target_os = "android",
            target_os = "linux",
            target_vendor = "apple",
            target_os = "redox",
        )),
    ))]
    #[test]
    fn replay_key_unsupported_platform_refuses_creation_but_reads_existing_key() {
        use std::os::unix::fs::OpenOptionsExt;

        let directory = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(directory.path()).unwrap();
        let error = load_or_create_key(&home).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        let key = [7; KEY_BYTES];
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.join(KEY_FILE))
            .unwrap()
            .write_all(&key)
            .unwrap();
        assert_eq!(load_or_create_key(&home).unwrap(), key);
    }

    #[cfg(unix)]
    #[test]
    fn replay_key_is_private_and_rejects_group_or_other_access() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        load_or_create_fixture_key(home.path()).unwrap();
        let path = home.path().join(KEY_FILE);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create_key(home.path()).is_err());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
}
