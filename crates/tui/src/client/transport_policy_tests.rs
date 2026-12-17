//! Real inference-client builders, including the fallback and standalone vision.
use super::*;
use crate::config::{ModelHttpPolicy, ModelRequestAdmission, VisionModelConfig};
use crate::tools::spec::{ToolContext, ToolSpec};
use crate::vision::tools::ImageAnalyzeTool;
use std::net::SocketAddr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio_util::sync::CancellationToken;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method},
};

#[derive(Debug)]
struct FixturePolicy {
    address: SocketAddr,
    calls: AtomicUsize,
}

impl ModelHttpPolicy for FixturePolicy {
    fn configure(
        &self,
        builder: reqwest::ClientBuilder,
        base_url: &str,
    ) -> Result<reqwest::ClientBuilder> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(
            reqwest::Url::parse(base_url)?.host_str() == Some("localhost"),
            "unprepared route"
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-host-policy",
            reqwest::header::HeaderValue::from_static("applied"),
        );
        Ok(builder
            .default_headers(headers)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs("localhost", &[self.address]))
    }
}

#[tokio::test]
async fn forkguard_host_http_policy_reaches_primary_fallback_and_vision() {
    let server = MockServer::start().await;
    // The primary route dials twice (h2 + http1 twins) under its own key;
    // the independent vision route dials once under the vision key.
    let vision_response = ResponseTemplate::new(200).set_body_json(serde_json::json!(
        {"choices":[{"message":{"content":"owned fixture"}}]}
    ));
    Mock::given(method("POST"))
        .and(header("x-host-policy", "applied"))
        .and(header("authorization", "Bearer owned-fixture-key"))
        .respond_with(vision_response.clone())
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("x-host-policy", "applied"))
        .and(header("authorization", "Bearer owned-vision-key"))
        .respond_with(vision_response)
        .expect(1)
        .mount(&server)
        .await;
    let address: SocketAddr = server.uri().trim_start_matches("http://").parse().unwrap();
    let base = format!("http://localhost:{}/v1", address.port());
    let policy = Arc::new(FixturePolicy {
        address,
        calls: AtomicUsize::new(0),
    });
    let config = Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some(base.clone()),
        default_text_model: Some("deepseek-v4-pro".into()),
        model_http_policy: Some(policy.clone()),
        vision_model_http_policy: Some(policy.clone()),
        vision_model: Some(VisionModelConfig {
            model: "owned-vision-model".into(),
            // A distinct key keeps the auxiliary route OFF the parent-reuse
            // fast path: an independent vision credential is a fresh client
            // birth, which is where the vision policy must consult.
            api_key: Some("owned-vision-key".into()),
            base_url: Some(base.clone()),
        }),
        ..Config::default()
    };
    let client = DeepSeekClient::new(&config).unwrap();
    assert_eq!(policy.calls.load(Ordering::SeqCst), 2);
    for transport in [&client.http_client, client.http1_fallback_client()] {
        transport
            .post(format!("{base}/chat/completions"))
            .body("owned fixture")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let vision = ImageAnalyzeTool::new_with_route_client(
        config.clone().vision_model_config().unwrap(),
        Some(client.clone()),
    );
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("sample.png"), b"owned image fixture").unwrap();
    vision
        .execute(
            serde_json::json!({"image_path":"sample.png"}),
            &ToolContext::new(workspace.path().to_path_buf()),
        )
        .await
        .unwrap();
    // The vision dial's auxiliary client birth consults the policy for both
    // transports (h2 + http1 twins), like the primary build does: 2 + 2.
    assert_eq!(policy.calls.load(Ordering::SeqCst), 4);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn forkguard_host_http_policy_construction_denial_fails_closed() {
    let untrusted: Config =
        serde_json::from_value(serde_json::json!({"model_http_policy": {"disable": true}}))
            .unwrap();
    assert!(untrusted.model_http_policy.is_none());
    let policy = Arc::new(FixturePolicy {
        address: "127.0.0.1:9".parse().unwrap(),
        calls: AtomicUsize::new(0),
    });
    let config = Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some("https://unprepared.invalid/v1".into()),
        model_http_policy: Some(policy.clone()),
        ..Config::default()
    };
    assert!(DeepSeekClient::new(&config).is_err());
    assert_eq!(policy.calls.load(Ordering::SeqCst), 1);
    // PR #151 on the post-refactor transport: an independent vision route is
    // a fresh auxiliary build, and that birth is where the vision policy is
    // consulted — one more configure call, then the dial fails closed.
    let parent_config = Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some("https://primary.invalid/v1".into()),
        ..Config::default()
    };
    let parent = DeepSeekClient::new(&parent_config).unwrap();
    let route = DeepSeekClient::auxiliary_json_route_with_policy(
        Some(&parent),
        "https://vision-endpoint.invalid/v1",
        "owned-fixture-key",
        "owned-fixture",
        Some(policy.clone()),
    );
    assert!(route.is_err());
    assert_eq!(policy.calls.load(Ordering::SeqCst), 2);
}

#[derive(Debug)]
struct AdmissionPolicy(ModelRequestAdmission);

impl ModelHttpPolicy for AdmissionPolicy {
    fn configure(
        &self,
        builder: reqwest::ClientBuilder,
        _base_url: &str,
    ) -> Result<reqwest::ClientBuilder> {
        Ok(builder.no_proxy())
    }

    fn request_admission(&self) -> Option<ModelRequestAdmission> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn forkguard_host_request_admission_checks_each_model_dispatch() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer owned-fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices":[{"message":{"content":"owned fixture"}}]
        })))
        .expect(2)
        .mount(&server)
        .await;
    let current = Arc::new(AtomicBool::new(true));
    let cancelled = CancellationToken::new();
    let admission = ModelRequestAdmission::new(
        {
            let current = current.clone();
            move || current.load(Ordering::SeqCst)
        },
        cancelled.clone(),
    );
    let base = format!("{}/v1", server.uri());
    let client = DeepSeekClient::new(&Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some(base.clone()),
        model_http_policy: Some(Arc::new(AdmissionPolicy(admission))),
        ..Config::default()
    })
    .unwrap();
    let url = format!("{base}/chat/completions");
    let body = serde_json::json!({"model":"owned fixture", "messages":[]});
    // A non-streaming call (such as compaction) can be the first dispatch.
    client.send_json_with_retry(&url, &body).await.unwrap();
    let open_stream = || {
        client.open_stream_json_with_retry(
            client.http1_fallback_client(),
            &url,
            &body,
            stream_entry::StreamHttpPolicy::Http1Only,
        )
    };
    open_stream().await.unwrap();

    current.store(false, Ordering::SeqCst);
    let denied = open_stream().await.unwrap_err();
    assert!(matches!(
        denied.downcast_ref::<LlmError>(),
        Some(LlmError::Other(_))
    ));
    assert!(cancelled.is_cancelled());
    current.store(true, Ordering::SeqCst);
    assert!(
        client
            .clone()
            .send_json_with_retry(&url, &body)
            .await
            .is_err()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn route_level_admission_guards_redirects_on_the_base_client() {
    use wiremock::matchers::path;

    let server = MockServer::start().await;
    let current = Arc::new(AtomicBool::new(true));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let current = current.clone();
            move |_: &wiremock::Request| {
                current.store(false, Ordering::SeqCst);
                ResponseTemplate::new(307).insert_header("Location", "/approved")
            }
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/approved"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let admission = ModelRequestAdmission::new(
        {
            let current = current.clone();
            move || current.load(Ordering::SeqCst)
        },
        CancellationToken::new(),
    );
    let client = DeepSeekClient::new(&Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some(format!("{}/v1", server.uri())),
        model_http_policy: Some(Arc::new(AdmissionPolicy(admission))),
        ..Config::default()
    })
    .unwrap();
    let response = client
        .http_client
        .post(format!("{}/v1/chat/completions", server.uri()))
        .body("fixture")
        .send()
        .await
        .expect("request completes");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::TEMPORARY_REDIRECT,
        "revocation at the redirect must stop the follow, not resend the body"
    );
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/approved")
            .count(),
        0
    );
}

#[tokio::test]
async fn route_level_admission_guards_direct_models_reads() {
    let server = MockServer::start().await;
    let current = Arc::new(AtomicBool::new(false));
    let admission = ModelRequestAdmission::new(
        {
            let current = current.clone();
            move || current.load(Ordering::SeqCst)
        },
        CancellationToken::new(),
    );
    let client = DeepSeekClient::new(&Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some(format!("{}/v1", server.uri())),
        model_http_policy: Some(Arc::new(AdmissionPolicy(admission))),
        ..Config::default()
    })
    .unwrap();
    assert!(client.health_check().await.is_err());
    assert!(client.fetch_catalog_delta().await.is_err());
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "revoked direct /models reads must not dial the provider"
    );
}

#[tokio::test]
async fn forkguard_prepared_input_admission_guards_redirect_and_stream_reopen() {
    use wiremock::matchers::path;

    let server = MockServer::start().await;
    let current = Arc::new(AtomicBool::new(true));
    let revoke_at_redirect = Arc::new(AtomicBool::new(false));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let current = current.clone();
            let revoke_at_redirect = revoke_at_redirect.clone();
            move |_: &wiremock::Request| {
                if revoke_at_redirect.load(Ordering::SeqCst) {
                    current.store(false, Ordering::SeqCst);
                }
                ResponseTemplate::new(307).insert_header("Location", "/approved")
            }
        })
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/approved"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let client = DeepSeekClient::new(&Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some(format!("{}/v1", server.uri())),
        ..Config::default()
    })
    .unwrap();
    let request: MessageRequest = serde_json::from_value(serde_json::json!({
        "model":"deepseek-chat", "messages":[{"role":"user", "content":[{"type":"text", "text":"fixture"}]}],
        "max_tokens":16, "stream":true,
    })).unwrap();
    let mut call = client.prepare_stream_call(request.clone()).unwrap();
    call.request_admission = Some(ModelRequestAdmission::new(
        {
            let current = current.clone();
            move || current.load(Ordering::SeqCst)
        },
        CancellationToken::new(),
    ));
    let operation_id = uuid::Uuid::new_v4();
    let stream = client
        .create_prepared_message_stream_for_operation(call.clone(), operation_id)
        .await
        .unwrap();
    drop(stream);

    revoke_at_redirect.store(true, Ordering::SeqCst);
    assert!(
        client
            .create_prepared_message_stream_for_operation(call.clone(), operation_id)
            .await
            .is_err()
    );
    current.store(true, Ordering::SeqCst);
    assert!(
        client
            .create_prepared_message_stream_for_operation(call, operation_id)
            .await
            .is_err()
    );

    // The failed guard applies only to the prepared body which carried it.
    let plain = client.prepare_stream_call(request).unwrap();
    let stream = client
        .create_prepared_message_stream_for_operation(plain, uuid::Uuid::new_v4())
        .await
        .unwrap();
    drop(stream);
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
}
