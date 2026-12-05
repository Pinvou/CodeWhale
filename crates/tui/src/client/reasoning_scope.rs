use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::header::HeaderMap;
use ring::{hmac, rand::SecureRandom};

use crate::models::{ContentBlock, MessageRequest, OpaqueReasoningState};

const KEY_BYTES: usize = 32;
const KEY_FILE: &str = "responses-replay-key";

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

impl ReplayScope {
    pub(super) fn tag(&self) -> &str {
        &self.tag
    }

    fn item_identity(&self, state: &OpaqueReasoningState) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "responses-replay-item-v2",
            &self.tag,
            &state.provider,
            &state.api,
            &state.model,
            &state.id,
            &state.encrypted_content,
        ))?)
    }

    pub(super) fn sign_item(&self, state: &OpaqueReasoningState) -> Option<String> {
        let bytes = self.item_identity(state).ok()?;
        Some(format!(
            "v2:{}",
            URL_SAFE_NO_PAD.encode(hmac::sign(&self.key, &bytes).as_ref())
        ))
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
        let (Ok(tag), Ok(bytes)) = (URL_SAFE_NO_PAD.decode(encoded), self.item_identity(state))
        else {
            return false;
        };
        hmac::verify(&self.key, &bytes, &tag).is_ok()
    }

    pub(super) fn verify_request_items(&self, request: &mut MessageRequest) {
        for message in &mut request.messages {
            for block in &mut message.content {
                if let ContentBlock::Thinking {
                    state: Some(state), ..
                } = block
                {
                    // The adapter receives only an in-memory route marker.
                    // A serialized marker alone is never accepted as proof.
                    state.endpoint = self.verifies_item(state).then(|| self.tag.clone());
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
}
