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

#[derive(Debug)]
enum DirectModelsRead {
    Health(anyhow::Result<bool>),
    Catalog(Result<ProviderCatalogDelta, CatalogRefreshError>),
}

async fn read_models_direct(client: &DeepSeekClient, catalog: bool) -> DirectModelsRead {
    if catalog {
        DirectModelsRead::Catalog(client.fetch_catalog_delta().await)
    } else {
        DirectModelsRead::Health(client.health_check().await)
    }
}

fn assert_revoked_direct_read(outcome: DirectModelsRead) {
    match outcome {
        DirectModelsRead::Health(Err(error)) => assert!(
            matches!(
                error.downcast_ref::<LlmError>(),
                Some(LlmError::Other(message))
                    if message == "host model request admission revoked"
            ),
            "health_check must fail with the typed revoked error, got {error:?}"
        ),
        DirectModelsRead::Catalog(Err(CatalogRefreshError::Network)) => {}
        other => panic!("direct models read must be rejected as revoked, got {other:?}"),
    }
}

fn admission_fixture(current: &Arc<AtomicBool>) -> (ModelRequestAdmission, CancellationToken) {
    let cancelled = CancellationToken::new();
    let admission = ModelRequestAdmission::new(
        {
            let current = current.clone();
            move || current.load(Ordering::SeqCst)
        },
        cancelled.clone(),
    );
    (admission, cancelled)
}

fn admission_client(server: &MockServer, admission: ModelRequestAdmission) -> DeepSeekClient {
    DeepSeekClient::new(&Config {
        provider: Some("deepseek".into()),
        api_key: Some("owned-fixture-key".into()),
        base_url: Some(format!("{}/v1", server.uri())),
        model_http_policy: Some(Arc::new(AdmissionPolicy(admission))),
        ..Config::default()
    })
    .unwrap()
}

#[tokio::test]
async fn forkguard_route_level_admission_guards_redirects_on_the_base_clients() {
    use wiremock::matchers::path;

    for status in [307u16, 308u16] {
        for http1 in [false, true] {
            let server = MockServer::start().await;
            let current = Arc::new(AtomicBool::new(true));
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with({
                    let current = current.clone();
                    move |_: &wiremock::Request| {
                        current.store(false, Ordering::SeqCst);
                        ResponseTemplate::new(status).insert_header("Location", "/approved")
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
            let (admission, _) = admission_fixture(&current);
            let client = admission_client(&server, admission);
            let transport = if http1 {
                client.http1_fallback_client()
            } else {
                &client.http_client
            };
            let response = transport
                .post(format!("{}/v1/chat/completions", server.uri()))
                .body("fixture")
                .send()
                .await
                .expect("request completes");
            assert_eq!(
                response.status(),
                reqwest::StatusCode::from_u16(status).unwrap(),
                "revocation at the {status} redirect must stop the follow, not resend the body"
            );
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url.path(), "/v1/chat/completions");
            assert!(
                requests
                    .iter()
                    .all(|request| request.url.path() != "/approved"),
                "{status} redirect after revocation must not be followed (http1={http1})"
            );
        }
    }
}

#[tokio::test]
async fn forkguard_route_level_admission_guards_direct_models_reads() {
    use wiremock::matchers::path;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "deepseek-chat"}]
        })))
        .expect(0)
        .mount(&server)
        .await;

    // Separate clients and admissions keep each direct read's guard
    // independent: health_check cancels only its own admission token.
    let health_current = Arc::new(AtomicBool::new(false));
    let (health_admission, health_cancelled) = admission_fixture(&health_current);
    let health_client = admission_client(&server, health_admission);
    assert_revoked_direct_read(read_models_direct(&health_client, false).await);
    assert!(health_cancelled.is_cancelled());

    let catalog_current = Arc::new(AtomicBool::new(false));
    let (catalog_admission, catalog_cancelled) = admission_fixture(&catalog_current);
    let catalog_client = admission_client(&server, catalog_admission);
    assert_revoked_direct_read(read_models_direct(&catalog_client, true).await);
    assert!(catalog_cancelled.is_cancelled());

    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "revoked direct /models reads must not dial the provider"
    );
}

#[tokio::test]
async fn forkguard_route_level_admission_revokes_inflight_direct_models_reads() {
    use std::time::Duration;
    use wiremock::matchers::path;

    // Each read gets a fresh server/admission so its pending request is
    // cancelled by the token while the provider is still holding the response.
    for catalog in [false, true] {
        let server = MockServer::start().await;
        let arrived = Arc::new(tokio::sync::Notify::new());
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with({
                let arrived = arrived.clone();
                move |_: &wiremock::Request| {
                    arrived.notify_one();
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({
                            "data": [{"id": "deepseek-chat"}]
                        }))
                        .set_delay(Duration::from_secs(5))
                }
            })
            .expect(1)
            .mount(&server)
            .await;

        let current = Arc::new(AtomicBool::new(true));
        let (admission, cancelled) = admission_fixture(&current);
        let client = admission_client(&server, admission);
        let task = tokio::spawn(async move { read_models_direct(&client, catalog).await });
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("direct read must reach the provider");
        cancelled.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("revocation token must abort the in-flight request")
            .unwrap();
        assert_revoked_direct_read(outcome);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn forkguard_route_level_admission_rejects_post_response_closure_revocation() {
    use std::time::Duration;
    use wiremock::matchers::path;

    for catalog in [false, true] {
        let server = MockServer::start().await;
        let arrived = Arc::new(tokio::sync::Notify::new());
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with({
                let arrived = arrived.clone();
                move |_: &wiremock::Request| {
                    arrived.notify_one();
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({
                            "data": [{"id": "deepseek-chat"}]
                        }))
                        .set_delay(Duration::from_millis(150))
                }
            })
            .expect(1)
            .mount(&server)
            .await;

        let current = Arc::new(AtomicBool::new(true));
        let (admission, cancelled) = admission_fixture(&current);
        let client = admission_client(&server, admission);
        let task = tokio::spawn(async move { read_models_direct(&client, catalog).await });
        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("direct read must reach the provider");
        // Closure-only revocation: the host flips admission without cancelling
        // the token, while the delayed response is still in flight.
        current.store(false, Ordering::SeqCst);
        assert!(!cancelled.is_cancelled());
        let outcome = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("delayed response must complete")
            .unwrap();
        assert_revoked_direct_read(outcome);
        assert!(
            cancelled.is_cancelled(),
            "the post-response admission check must enforce revocation"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn forkguard_route_level_admission_rechecks_health_after_rate_limit_wait() {
    use std::time::{Duration, Instant};
    use wiremock::matchers::path;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "deepseek-chat"}]
        })))
        .expect(0)
        .mount(&server)
        .await;

    let current = Arc::new(AtomicBool::new(true));
    let (admission, cancelled) = admission_fixture(&current);
    let client = admission_client(&server, admission);
    {
        let mut limiter = client.rate_limiter.lock().await;
        limiter.enabled = true;
        limiter.capacity = 1.0;
        limiter.tokens = 0.0;
        limiter.refill_per_sec = 2.0;
        limiter.last_refill = Instant::now();
    }
    let health = tokio::spawn({
        let client = client.clone();
        async move { client.health_check().await }
    });
    // Wait until health_check has consumed the token and entered the sleep.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        {
            let limiter = client.rate_limiter.lock().await;
            if limiter.tokens < 0.0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "health_check never entered the rate-limit wait"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Closure-only revocation while the rate-limit wait sleeps.
    current.store(false, Ordering::SeqCst);
    assert!(!cancelled.is_cancelled());
    let error = tokio::time::timeout(Duration::from_secs(2), health)
        .await
        .expect("throttled health_check must return after the wait")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<LlmError>(),
            Some(LlmError::Other(message))
                if message == "host model request admission revoked"
        ),
        "health_check must reject revocation during throttling, got {error:?}"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "a revoked health_check must not dial the provider after throttling"
    );
}

#[tokio::test]
async fn forkguard_prepared_stream_rechecks_closure_only_admission_per_event() {
    use futures_util::StreamExt;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer owned-fixture-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"second\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let current = Arc::new(AtomicBool::new(true));
    let (admission, cancelled) = admission_fixture(&current);
    let client = admission_client(&server, admission);
    let request: MessageRequest = serde_json::from_value(serde_json::json!({
        "model":"deepseek-chat", "messages":[{"role":"user", "content":[{"type":"text", "text":"fixture"}]}],
        "max_tokens":16, "stream":true,
    }))
    .unwrap();
    let mut stream = client
        .create_message_stream_for_operation(request, uuid::Uuid::new_v4())
        .await
        .unwrap();
    stream
        .next()
        .await
        .expect("stream must yield the first event")
        .expect("first event stays admitted");

    // Closure-only revocation: the host flips the route authority without
    // cancelling the admission token.
    current.store(false, Ordering::SeqCst);
    assert!(!cancelled.is_cancelled());
    let error = stream
        .next()
        .await
        .expect("revoked stream must yield an error item")
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<LlmError>(),
            Some(LlmError::Other(message))
                if message == "host model request admission revoked"
        ),
        "per-event admission check must reject the revoked stream, got {error:?}"
    );
    assert!(
        stream.next().await.is_none(),
        "revoked stream must stop emitting events"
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
