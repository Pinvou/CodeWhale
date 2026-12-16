use super::*;
use crate::llm_client::mock::{MockLlmClient, canned};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const FIXTURE_REFERENCE: &str = "request-only reference fixture";
const QUOTED_NOTICE: &str = "Step budget soft landing: you have used about 80% of your 7 step budget. Stop exploring; write your final, complete report now, in final form, with evidence.";

fn message_op(config: &Config) -> Op {
    let mut op = active_goal_message_op(config, QUOTED_NOTICE, "replacement goal", None);
    if let Op::SendMessage {
        compaction,
        goal_objective,
        allowed_tools,
        ..
    } = &mut op
    {
        compaction.enabled = false;
        *goal_objective = None;
        *allowed_tools = Some(Vec::new());
    }
    op
}

#[tokio::test]
async fn forkguard_primary_request_context_stays_out_of_history_and_refreshes_on_the_warm_engine() {
    let workspace = tempfile::tempdir().expect("workspace");
    let source = workspace.path().join("source.txt");
    std::fs::write(&source, "fixture").expect("source");
    let allowed = Arc::new(AtomicBool::new(true));
    let allowed_at_dispatch = Arc::new(AtomicBool::new(true));
    let checked = Arc::new(AtomicUsize::new(0));
    let config = goal_custom_route_config();
    let mut engine_config = EngineConfig {
        workspace: workspace.path().to_path_buf(),
        model: "local-model".into(),
        snapshots_enabled: false,
        terminal_chrome_enabled: false,
        ..EngineConfig::default()
    };
    engine_config.features.disable(Feature::Mcp);
    let client = Arc::new(MockLlmClient::new(vec![
        canned::simple_text_turn(
            "mock answer"
        );
        4
    ]));
    let (mut engine, handle) =
        Engine::new_with_model_client(engine_config.clone(), &config, client.clone());
    // The ordinary construction path does not own host context.
    assert!(engine.primary_request_context.is_none());
    engine.primary_request_context = Some(Box::new({
        let (source, allowed, checked) = (source.clone(), allowed.clone(), checked.clone());
        let allowed_at_dispatch = allowed_at_dispatch.clone();
        move || {
            checked.fetch_add(1, Ordering::SeqCst);
            if !allowed.load(Ordering::SeqCst) || !source.is_file() {
                return None;
            }
            let (source, allowed) = (source.clone(), allowed.clone());
            let allowed_at_dispatch = allowed_at_dispatch.clone();
            Some(PrimaryRequestContext::new(
                FIXTURE_REFERENCE.into(),
                move || {
                    allowed_at_dispatch.load(Ordering::SeqCst)
                        && allowed.load(Ordering::SeqCst)
                        && source.is_file()
                },
                std::future::pending(),
            ))
        }
    }));
    let run = tokio::spawn(engine.run());

    // A canceled manual compaction never asks the provider and cannot evaluate
    // the primary request's reference provider.
    let compaction_id = "fixture-manual-compaction".to_string();
    handle
        .cancel_compaction(compaction_id.clone())
        .expect("cancel compaction");
    handle
        .send(Op::CompactContext {
            id: compaction_id,
            route: resolved_route_for_test(&config, "local-model"),
            compaction: Box::new(CompactionConfig::default()),
        })
        .await
        .expect("queue canceled compaction");
    wait_for_turn_complete(&handle).await;
    assert_eq!(checked.load(Ordering::SeqCst), 0);

    for index in 0..3 {
        handle.send(message_op(&config)).await.expect("send turn");
        wait_for_turn_complete(&handle).await;
        let request = client.last_request().expect("request payload");
        let prompt = request
            .messages
            .iter()
            .rev()
            .find(|message| {
                message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text == QUOTED_NOTICE)
            })
            })
            .expect("user prompt");
        assert_eq!(prompt.role, Role::User);
        assert!(crate::has_external_user_turn_provenance(prompt));
        let wire_messages = serde_json::to_string(&request.messages).expect("wire messages");
        if index == 0 {
            assert!(
                matches!(&prompt.content[0], ContentBlock::Text { text, .. } if text == FIXTURE_REFERENCE)
            );
            assert!(
                matches!(&prompt.content[1], ContentBlock::Text { text, .. } if text == QUOTED_NOTICE)
            );
            // Collection succeeds but the final check no longer authorizes
            // the request. No transport call may occur with that payload.
            allowed_at_dispatch.store(false, Ordering::SeqCst);
            handle
                .send(message_op(&config))
                .await
                .expect("send revoked turn");
            wait_for_turn_complete(&handle).await;
            assert_eq!(client.call_count(), 1);
            allowed_at_dispatch.store(true, Ordering::SeqCst);
            std::fs::remove_file(&source).expect("withdraw source");
        } else {
            assert!(!wire_messages.contains(FIXTURE_REFERENCE));
            // Even a recovered record cannot widen a withdrawn consent.
            allowed.store(false, Ordering::SeqCst);
            std::fs::write(&source, "fixture").expect("restore source");
        }
        let snapshot = handle
            .get_session_snapshot()
            .await
            .expect("session snapshot");
        assert!(
            !serde_json::to_string(&snapshot.messages)
                .unwrap()
                .contains(FIXTURE_REFERENCE)
        );
    }
    assert_eq!(checked.load(Ordering::SeqCst), 4);
    handle.send(Op::Shutdown).await.expect("shutdown");
    run.await.expect("warm engine");

    let (engine, handle) = Engine::new_with_model_client(engine_config, &config, client.clone());
    let run = tokio::spawn(engine.run());
    handle
        .send(message_op(&config))
        .await
        .expect("send ordinary turn");
    wait_for_turn_complete(&handle).await;
    assert_eq!(checked.load(Ordering::SeqCst), 4);
    let request = client.last_request().expect("ordinary model call");
    assert!(
        !serde_json::to_string(&request.messages)
            .unwrap()
            .contains(FIXTURE_REFERENCE)
    );
    assert!(
        request
            .messages
            .iter()
            .all(|message| !crate::has_external_user_turn_provenance(message))
    );
    handle.send(Op::Shutdown).await.expect("shutdown");
    run.await.expect("ordinary engine");
}

#[test]
fn forkguard_primary_request_context_keeps_user_intent_and_tool_pairs_in_order() {
    let mut messages: Vec<Message> = serde_json::from_value(json!([
        {"role":"user", "content":[{"type":"text", "text":"fixture question"}]},
        {"role":"assistant", "content":[{"type":"tool_use", "id":"test", "name":"lookup", "input":{}}]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"test", "content":"fixture result"}]}
    ])).expect("tool conversation");
    messages.push(crate::runtime_handoff::mcp_boot_failure_briefing_message(
        &[("fixture".into(), "unavailable".into())],
    ));
    let text_message = |text| Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text,
            cache_control: None,
        }],
    };
    messages.push(text_message(
        crate::prefix_cache::context_update_message("old locale guide", "new locale guide")
            .expect("fixtures differ"),
    ));
    messages.push(text_message(
        crate::runtime_handoff::step_budget_soft_landing_notice(7),
    ));
    messages.push(text_message(
        crate::runtime_handoff::step_budget_final_report_notice(7),
    ));
    let original = messages.clone();
    assert_eq!(
        crate::user_turn_prompt_indices(&original),
        vec![0, 4, 5, 6],
        "existing edit/rewind positions still count legacy control messages"
    );
    assert!(request_context::prepend_reference(
        &mut messages,
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: FIXTURE_REFERENCE.into(),
                cache_control: None,
            }],
        },
    ));
    assert!(
        matches!(&messages[0].content[0], ContentBlock::Text { text, .. } if text == FIXTURE_REFERENCE)
    );
    assert_eq!(&messages[0].content[1..], original[0].content.as_slice());
    assert_eq!(&messages[1..], &original[1..]);

    let literal = format!(
        "Explain what this notice means:\n{}",
        crate::runtime_handoff::step_budget_soft_landing_notice(7)
    );
    messages.push(text_message(literal));
    assert_eq!(request_context::user_prompt_index(&messages), Some(7));
}

#[test]
fn forkguard_conversational_edit_preserves_admitted_legacy_notice_quotes() {
    let text = crate::runtime_handoff::step_budget_soft_landing_notice(7);
    let legacy_notice = Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text,
            cache_control: None,
        }],
    };
    let mut quote = legacy_notice.clone();
    quote.content.push(crate::external_user_turn_metadata());
    let mut messages = vec![quote, legacy_notice];
    assert_eq!(
        crate::edit_last_conversational_turn_target(&messages),
        crate::EditLastTurnTarget::Editable(0)
    );
    assert_eq!(
        crate::edit_last_turn_target(&messages),
        crate::EditLastTurnTarget::Editable(1)
    );
    assert_eq!(crate::user_turn_prompt_indices(&messages), vec![0, 1]);
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ImageUrl {
            image_url: crate::models::ImageUrlContent {
                url: "file:///fixture".into(),
            },
        }],
    });
    assert_eq!(
        crate::edit_last_conversational_turn_target(&messages),
        crate::EditLastTurnTarget::Unsupported
    );
}

#[tokio::test]
async fn forkguard_request_input_context_preserves_ordinary_provenance_and_restored_history() {
    let workspace = tempfile::tempdir().unwrap();
    let config = goal_custom_route_config();
    let mut engine_config = EngineConfig {
        workspace: workspace.path().to_path_buf(),
        model: "local-model".into(),
        snapshots_enabled: false,
        terminal_chrome_enabled: false,
        host: crate::core::engine::EngineHostOptions {
            omit_legacy_context_updates: true,
            primary_request_input_context: Some(PrimaryRequestInputContext::new(|| {
                Some(PrimaryRequestContext::new(
                    FIXTURE_REFERENCE.into(),
                    || true,
                    std::future::pending(),
                ))
            })),
            ..Default::default()
        },
        ..EngineConfig::default()
    };
    engine_config.features.disable(Feature::Mcp);
    let client = Arc::new(MockLlmClient::new(vec![canned::simple_text_turn("answer")]));
    let (engine, handle) = Engine::new_with_model_client(engine_config, &config, client.clone());
    let run = tokio::spawn(engine.run());
    let old = crate::prefix_cache::context_update_message("private legacy line without marker", "")
        .unwrap();
    let current =
        crate::prefix_cache::context_update_message_for_host("", "current project rule", true)
            .unwrap();
    let public_example =
        crate::prefix_cache::context_update_message("public example line", "").unwrap();
    let human = format!("{public_example}\nI am quoting the notice to ask about it.");
    let restores = [old, current, human].map(|text| Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text,
            cache_control: None,
        }],
    });
    handle
        .send(Op::SyncSession {
            session_id: None,
            messages: restores.to_vec(),
            system_prompt: None,
            system_prompt_override: false,
            model: "local-model".into(),
            workspace: workspace.path().to_path_buf(),
            workspace_roots: Vec::new(),
            mode: AppMode::Agent,
        })
        .await
        .unwrap();
    let mut op = message_op(&config);
    if let Op::SendMessage { provenance, .. } = &mut op {
        *provenance = UserInputProvenance::Runtime;
    }
    handle.send(op).await.unwrap();
    wait_for_turn_complete(&handle).await;
    let request = client.last_request().unwrap();
    let rows = request
        .messages
        .iter()
        .map(|message| serde_json::to_string(message).unwrap())
        .collect::<Vec<_>>();
    assert!(!rows[0].contains("private legacy line without marker"));
    assert!(rows[1].contains("current project rule"));
    assert!(rows[2].contains("I am quoting the notice"));
    let runtime_input = rows
        .iter()
        .find(|row| row.contains(FIXTURE_REFERENCE))
        .unwrap();
    assert!(runtime_input.contains("runtime (non-authoritative)"));
    let saved = handle.get_session_snapshot().await.unwrap();
    assert_eq!(&saved.messages[..restores.len()], &restores);
    assert!(
        !serde_json::to_string(&saved.messages)
            .unwrap()
            .contains(FIXTURE_REFERENCE)
    );
    assert!(
        saved
            .messages
            .iter()
            .all(|message| !crate::has_external_user_turn_provenance(message))
    );
    handle.send(Op::Shutdown).await.unwrap();
    run.await.unwrap();
}

#[tokio::test]
async fn forkguard_warm_engine_interrupts_only_the_stream_carrying_revoked_input() {
    warm_engine_interrupts_revoked_reference(false).await;
}

#[tokio::test]
async fn forkguard_warm_engine_interrupts_only_the_stream_carrying_revoked_conversation_reference()
{
    warm_engine_interrupts_revoked_reference(true).await;
}

#[tokio::test]
async fn forkguard_prepared_stream_requires_both_reference_admissions() {
    use crate::config::ModelRequestAdmission;
    use tokio_util::sync::CancellationToken;

    for revoked_reference in 0..3 {
        let tokens = [
            CancellationToken::new(),
            CancellationToken::new(),
            CancellationToken::new(),
        ];
        let [conversation, input] = [tokens[0].clone(), tokens[1].clone()].map(|token| {
            PrimaryRequestContext::new(FIXTURE_REFERENCE.into(), || true, std::future::pending())
                .with_request_admission(ModelRequestAdmission::new(|| true, token))
        });
        let history = ModelRequestAdmission::new(|| true, tokens[2].clone());
        let prepared =
            request_context::request_admission(Some(&conversation), Some(&input), Some(&history))
                .expect("combined admission");
        assert!(prepared.check());
        tokens[revoked_reference].cancel();
        tokio::time::timeout(Duration::from_secs(1), prepared.revoked())
            .await
            .unwrap();
        assert!(!prepared.check());
    }
}

async fn warm_engine_interrupts_revoked_reference(conversation_reference: bool) {
    use crate::config::ModelRequestAdmission;
    use crate::llm_client::PreparedStreamCall;
    use std::sync::Mutex;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    struct StreamingFixture {
        requests: Mutex<Vec<crate::models::MessageRequest>>,
        admissions: Mutex<Vec<Option<ModelRequestAdmission>>>,
        protected_started: Arc<Notify>,
        plain_started: Arc<Notify>,
        release_plain: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl crate::core::model_client::ModelClient for StreamingFixture {
        fn provider_name(&self) -> &str {
            "request-context-fixture"
        }

        fn model(&self) -> &str {
            "local-model"
        }

        async fn create_message(
            &self,
            _request: crate::models::MessageRequest,
        ) -> anyhow::Result<crate::models::MessageResponse> {
            anyhow::bail!("this fixture serves only primary model streams")
        }

        async fn create_message_stream(
            &self,
            request: crate::models::MessageRequest,
        ) -> anyhow::Result<crate::llm_client::StreamEventBox> {
            let count = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                requests.len()
            };
            let (started, release) = match count {
                1 => {
                    let events = canned::tool_call_turn(
                        "fixture-read",
                        "File",
                        r#"{"action":"read","path":"README.md"}"#,
                    );
                    return Ok(Box::pin(futures_util::stream::iter(
                        events.into_iter().map(Ok),
                    )));
                }
                2 => (self.protected_started.clone(), None),
                3 => (self.plain_started.clone(), Some(self.release_plain.clone())),
                _ => anyhow::bail!("unexpected repeat of a completed step"),
            };
            Ok(Box::pin(async_stream::stream! {
                let mut events = canned::simple_text_turn("Continued without a replay.").into_iter();
                for event in events.by_ref().take(3) {
                    yield Ok(event);
                }
                started.notify_one();
                if let Some(release) = release {
                    release.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
                for event in events {
                    yield Ok(event);
                }
            }))
        }

        async fn create_prepared_message_stream_for_operation(
            &self,
            prepared: PreparedStreamCall,
            _operation_id: uuid::Uuid,
        ) -> anyhow::Result<crate::llm_client::StreamEventBox> {
            let carries_reference = prepared.request.messages.iter().any(|message| {
                message.content.iter().any(|block| {
                    matches!(block, ContentBlock::Text { text, .. } if text == FIXTURE_REFERENCE)
                })
            });
            let admission = prepared.request_admission;
            assert_eq!(admission.is_some(), carries_reference);
            assert!(admission.as_ref().is_none_or(ModelRequestAdmission::check));
            self.admissions.lock().unwrap().push(admission);
            self.create_message_stream(prepared.request).await
        }

        async fn health_check(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    async fn terminal(handle: &EngineHandle, successful_reads: &mut usize) -> TurnOutcomeStatus {
        let mut events = handle.rx_event.write().await;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            match event {
                Event::ToolCallComplete { id, result, .. } if id == "fixture-read" => {
                    let result = result.unwrap();
                    assert!(result.success && result.content.contains("tool action succeeded"));
                    *successful_reads += 1;
                }
                Event::TurnComplete { status, .. } => return status,
                _ => {}
            }
        }
    }

    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("README.md"), "tool action succeeded").unwrap();
    let captured = CancellationToken::new();
    let current = Arc::new(Mutex::new(Some(captured.clone())));
    let context = {
        let current = current.clone();
        move || {
            let permission = current.lock().unwrap().clone()?;
            let check = permission.clone();
            let transport_check = permission.clone();
            let admission = ModelRequestAdmission::new(
                move || !transport_check.is_cancelled(),
                permission.clone(),
            );
            Some(
                PrimaryRequestContext::new(
                    FIXTURE_REFERENCE.to_owned(),
                    move || !check.is_cancelled(),
                    async move { permission.cancelled().await },
                )
                .with_request_admission(admission),
            )
        }
    };
    let client = Arc::new(StreamingFixture {
        requests: Mutex::new(Vec::new()),
        admissions: Mutex::new(Vec::new()),
        protected_started: Arc::new(Notify::new()),
        plain_started: Arc::new(Notify::new()),
        release_plain: Arc::new(Notify::new()),
    });
    let config = Config::default();
    let send = |text: &str| {
        let mut op = external_user_message_op(text, AppMode::Agent, &config);
        if let Op::SendMessage { compaction, .. } = &mut op {
            compaction.enabled = false;
        }
        op
    };
    let (mut engine, handle) = Engine::new_with_model_client(
        deterministic_engine_config(workspace.path()),
        &config,
        client.clone(),
    );
    if conversation_reference {
        engine.primary_request_context = Some(Box::new(context));
    } else {
        engine.config.host.primary_request_input_context =
            Some(PrimaryRequestInputContext::new(context));
    }
    let running = tokio::spawn(engine.run());
    handle
        .send(send("Read the fixture, then explain it."))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.protected_started.notified())
        .await
        .unwrap();
    *current.lock().unwrap() = None;
    captured.cancel();
    assert!(
        !client.admissions.lock().unwrap()[1]
            .as_ref()
            .unwrap()
            .check()
    );
    let mut successful_reads = 0;
    assert_eq!(
        terminal(&handle, &mut successful_reads).await,
        TurnOutcomeStatus::Interrupted
    );
    assert_eq!(successful_reads, 1);

    handle
        .send(send("Continue from the completed read."))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.plain_started.notified())
        .await
        .unwrap();
    // The new generation was never attached to this already-started stream.
    let unrelated = CancellationToken::new();
    *current.lock().unwrap() = Some(unrelated.clone());
    *current.lock().unwrap() = None;
    unrelated.cancel();
    client.release_plain.notify_one();
    assert_eq!(
        terminal(&handle, &mut successful_reads).await,
        TurnOutcomeStatus::Completed
    );
    assert_eq!(successful_reads, 1);
    {
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in &requests[..2] {
            assert!(
                serde_json::to_string(&request.messages)
                    .unwrap()
                    .contains(FIXTURE_REFERENCE)
            );
        }
        let continued = serde_json::to_string(&requests[2].messages).unwrap();
        assert!(continued.contains("tool action succeeded"));
        assert!(!continued.contains(FIXTURE_REFERENCE));
    }
    handle.send(Op::Shutdown).await.unwrap();
    running.await.unwrap();
}
