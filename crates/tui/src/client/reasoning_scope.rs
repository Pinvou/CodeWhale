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
    #[cfg(windows)]
    let mut pending = tempfile::Builder::new().make_in(
        &home,
        crate::external_credentials::create_private_windows_file,
    )?;
    #[cfg(not(windows))]
    let mut pending = tempfile::NamedTempFile::new_in(&home)?;
    let mut key = [0; KEY_BYTES];
    ring::rand::SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("failed to generate replay key"))?;
    pending.write_all(&key)?;
    pending.as_file().sync_all()?;
    match pending.persist_noclobber(&path) {
        Ok(_) => read_key(&path),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => read_key(&path),
        Err(err) => Err(err.error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_scope_binds_tenant_headers_and_account_without_serializing_them() {
        let home = tempfile::tempdir().unwrap();
        let key = load_or_create_key(home.path()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer fixture-only-key".parse().unwrap());
        let endpoint = "https://models.example.invalid/v1?tenant=fixture-tenant";
        let captured = scope(&key, endpoint, &headers, Some("account-a"), None).unwrap();
        assert_eq!(
            captured,
            scope(
                &load_or_create_key(home.path()).unwrap(),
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
    }

    #[test]
    fn persisted_replay_proofs_require_the_original_runtime_key() {
        let home = tempfile::tempdir().unwrap();
        let restore_scope = || {
            let key = load_or_create_key(home.path()).unwrap();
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
        load_or_create_key(home.path()).unwrap();
        let path = home.path().join(KEY_FILE);
        for length in [KEY_BYTES - 1, KEY_BYTES + 1] {
            let malformed = vec![0; length];
            fs::write(&path, &malformed).unwrap();
            assert!(load_or_create_key(home.path()).is_err());
            assert_eq!(fs::read(&path).unwrap(), malformed);
        }
    }

    #[cfg(unix)]
    #[test]
    fn replay_key_is_private_and_rejects_group_or_other_access() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        load_or_create_key(home.path()).unwrap();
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
