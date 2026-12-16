//! Approval + user-input handshake for the agent loop.
//!
//! Extracted from `core/engine.rs` (P1.3). The agent loop blocks on these
//! two futures whenever a tool requires explicit approval (`await_tool_approval`)
//! or whenever a tool requests live user input (`await_user_input`). Channels
//! and engine state stay private to the parent module.

use crate::approval_log::{ApprovalOutcome, ApprovalReceipt};
use crate::core::events::Event;
use crate::tools::spec::ToolError;
use crate::tools::user_input::{UserInputRequest, UserInputResponse};
use tokio::sync::oneshot;

use super::Engine;

#[derive(Debug)]
pub(super) enum ApprovalDecision {
    Approved {
        id: String,
        /// Acknowledges consumption back to the decision's caller: `true`
        /// when the engine applied the decision (committed for the matching
        /// id, or routed it to a waiting child), `false` when it was stale
        /// or its outcome could not be committed.
        ack: Option<oneshot::Sender<bool>>,
    },
    Denied {
        id: String,
        /// See `Approved::ack`.
        ack: Option<oneshot::Sender<bool>>,
    },
    /// Retry a tool with an elevated sandbox policy.
    RetryWithPolicy {
        id: String,
        policy: crate::sandbox::SandboxPolicy,
        /// See `Approved::ack`.
        ack: Option<oneshot::Sender<bool>>,
    },
}

impl ApprovalDecision {
    /// Resolve the decision's ack, if its caller still waits on one. A
    /// dropped ack (no `Some` sender left) is read by the caller as a
    /// failed delivery.
    pub(super) fn resolve_ack(&mut self, consumed: bool) {
        let ack = match self {
            Self::Approved { ack, .. }
            | Self::Denied { ack, .. }
            | Self::RetryWithPolicy { ack, .. } => ack.take(),
        };
        if let Some(ack) = ack {
            let _ = ack.send(consumed);
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum UserInputDecision {
    Submitted {
        id: String,
        response: UserInputResponse,
    },
    Cancelled {
        id: String,
    },
}

/// Result of awaiting tool approval from the user.
#[derive(Debug)]
pub(super) enum ApprovalResult {
    /// User approved the tool execution.
    Approved,
    /// User denied the tool execution.
    Denied,
    /// User requested retry with an elevated sandbox policy.
    RetryWithPolicy(crate::sandbox::SandboxPolicy),
}

impl Engine {
    async fn commit_approval_receipt(&self, receipt: ApprovalReceipt) -> Result<(), ToolError> {
        let store = self.approval_receipt_store.clone().map_err(|error| {
            tracing::warn!(
                target: "approval",
                %error,
                "approval receipt store is unavailable"
            );
            ToolError::execution_failed(
                "Approval evidence could not be committed; tool execution was blocked.".to_string(),
            )
        })?;
        let session_id = self.session.id.clone();
        let write = tokio::task::spawn_blocking(move || store.append(&session_id, &receipt))
            .await
            .map_err(|error| {
                tracing::warn!(
                    target: "approval",
                    %error,
                    "approval receipt writer did not complete"
                );
                ToolError::execution_failed(
                    "Approval evidence could not be committed; tool execution was blocked."
                        .to_string(),
                )
            })?;
        write.map_err(|error| {
            tracing::warn!(
                target: "approval",
                error_kind = ?error.kind(),
                "approval receipt write failed"
            );
            ToolError::execution_failed(
                "Approval evidence could not be committed; tool execution was blocked.".to_string(),
            )
        })
    }

    async fn commit_approval_outcome(
        &self,
        tool_id: &str,
        outcome: ApprovalOutcome,
    ) -> Result<(), ToolError> {
        self.commit_approval_receipt(ApprovalReceipt::decided(tool_id, outcome))
            .await
    }

    /// Commit `outcome` for `tool_id` and resolve the decision caller's ack:
    /// `true` only when the durable receipt committed, so a failed write
    /// nacks the decision instead of letting the caller believe an
    /// uncommitted approval took effect.
    async fn commit_approval_outcome_and_ack(
        &self,
        tool_id: &str,
        outcome: ApprovalOutcome,
        mut ack: Option<oneshot::Sender<bool>>,
    ) -> Result<(), ToolError> {
        match self.commit_approval_outcome(tool_id, outcome).await {
            Ok(()) => {
                if let Some(ack) = ack.take() {
                    let _ = ack.send(true);
                }
                Ok(())
            }
            Err(error) => {
                if let Some(ack) = ack.take() {
                    let _ = ack.send(false);
                }
                Err(error)
            }
        }
    }

    pub(super) async fn request_tool_approval(
        &mut self,
        tool_id: &str,
        tool_name: &str,
        event: Event,
    ) -> Result<ApprovalResult, ToolError> {
        self.commit_approval_receipt(ApprovalReceipt::asked(tool_id, tool_name))
            .await?;
        if self.tx_event.send(event).await.is_err() {
            self.commit_approval_outcome(tool_id, ApprovalOutcome::Unavailable)
                .await?;
            return Err(ToolError::execution_failed(
                "Approval request could not reach its decision host; tool execution was blocked."
                    .to_string(),
            ));
        }
        // R1: the per-turn wall-clock budget bounds what the agent spends on
        // its own, not how long a person takes to answer. Pause it across the
        // human decision — otherwise an approval prompt left open would fail
        // the turn (and discard the work just approved) the moment the user
        // came back. Every non-unwinding exit of `await_tool_approval` runs
        // through the resume below; a panic unwinds out of `run_turn`, which
        // restarts the clock on its next turn anyway.
        self.turn_wall_clock.begin_human_wait();
        let decision = self.await_tool_approval(tool_id).await;
        self.turn_wall_clock.end_human_wait();
        decision
    }

    /// Format a cancellation suffix when the engine knows the cause.
    /// Some internal cancellation paths still use the raw token while
    /// #1541 is open; those keep the legacy message without a guessed
    /// reason.
    fn cancel_reason_suffix(&self) -> String {
        let reason = match self.cancel_reason.lock() {
            Ok(slot) => *slot,
            Err(poisoned) => *poisoned.into_inner(),
        };
        match reason {
            Some(reason) => format!(" (reason: {})", reason.describe()),
            None => String::new(),
        }
    }

    pub(super) async fn await_tool_approval(
        &mut self,
        tool_id: &str,
    ) -> Result<ApprovalResult, ToolError> {
        loop {
            tokio::select! {
                _ = self.cancel_token.cancelled() => {
                    let suffix = self.cancel_reason_suffix();
                    self.commit_approval_outcome(tool_id, ApprovalOutcome::Cancelled).await?;
                    return Err(ToolError::cancelled(
                        format!("Request cancelled while awaiting approval{suffix}"),
                    ));
                }
                decision = self.rx_approval.recv() => {
                    let Some(mut decision) = decision else {
                        self.commit_approval_outcome(tool_id, ApprovalOutcome::Unavailable).await?;
                        return Err(ToolError::execution_failed(
                            "Approval channel closed — engine is shutting down. \
                             The approval modal can no longer reach the engine; \
                             this is typically a teardown race, not a user action."
                                .to_string(),
                        ));
                    };
                    match decision {
                        ApprovalDecision::Approved { id, ack } if id == tool_id => {
                            self.commit_approval_outcome_and_ack(
                                tool_id,
                                ApprovalOutcome::ApprovedOnce,
                                ack,
                            ).await?;
                            return Ok(ApprovalResult::Approved);
                        }
                        ApprovalDecision::Denied { id, ack } if id == tool_id => {
                            self.commit_approval_outcome_and_ack(
                                tool_id,
                                ApprovalOutcome::Denied,
                                ack,
                            ).await?;
                            return Ok(ApprovalResult::Denied);
                        }
                        ApprovalDecision::RetryWithPolicy { id, policy, ack } if id == tool_id => {
                            self.commit_approval_outcome_and_ack(
                                tool_id,
                                ApprovalOutcome::RetryWithPolicy { policy: policy.clone() },
                                ack,
                            ).await?;
                            return Ok(ApprovalResult::RetryWithPolicy(policy));
                        }
                        // A child prompt answered while the parent itself is
                        // waiting: hand it to the child instead of dropping
                        // it. A stale non-child id has no waiter here, so its
                        // caller is nacked instead of left hanging.
                        ref mut other => {
                            let routed = self.route_child_approval_decision(other).await;
                            other.resolve_ack(routed);
                            continue;
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn await_user_input(
        &mut self,
        tool_id: &str,
        request: UserInputRequest,
    ) -> Result<UserInputResponse, ToolError> {
        // Same contract as the approval wait above (R1): the per-turn
        // wall-clock budget bounds what the agent spends on its own, not
        // how long a person takes to answer. Without this pause an answer
        // submitted past the budget would be collected and then discarded
        // with the failed turn at the next provider boundary.
        self.turn_wall_clock.begin_human_wait();
        let result = self.await_user_input_decision(tool_id, request).await;
        self.turn_wall_clock.end_human_wait();
        result
    }

    async fn await_user_input_decision(
        &mut self,
        tool_id: &str,
        request: UserInputRequest,
    ) -> Result<UserInputResponse, ToolError> {
        let _ = self
            .tx_event
            .send(Event::UserInputRequired {
                id: tool_id.to_string(),
                request,
            })
            .await;

        loop {
            tokio::select! {
                _ = self.cancel_token.cancelled() => {
                    let suffix = self.cancel_reason_suffix();
                    return Err(ToolError::cancelled(
                        format!("Request cancelled while awaiting user input{suffix}"),
                    ));
                }
                // No wall-clock cap: the response is human-paced and may
                // take arbitrarily long (mirrors the unbounded tool-approval
                // wait). The human wait is excluded from the turn wall clock
                // by the wrapper above; cancellation and channel teardown
                // end the wait instead.
                result = self.rx_user_input.recv() => {
                    match result {
                        Some(decision) => {
                            match decision {
                                UserInputDecision::Submitted { id, response } if id == tool_id => {
                                    return Ok(response);
                                }
                                UserInputDecision::Cancelled { id } if id == tool_id => {
                                    return Err(ToolError::cancelled(
                                        "User input cancelled".to_string(),
                                    ));
                                }
                                _ => continue,
                            }
                        }
                        None => {
                            return Err(ToolError::execution_failed(
                                "User input channel closed".to_string(),
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::core::engine::EngineConfig;
    use crate::sandbox::SandboxPolicy;
    use std::time::Duration;

    fn approval_event(tool_id: &str) -> Event {
        Event::ApprovalRequired {
            id: tool_id.to_string(),
            tool_name: "exec_shell".to_string(),
            description: "run a keyless approval test".to_string(),
            input: serde_json::json!({"command": "true"}),
            approval_key: format!("key-{tool_id}"),
            approval_grouping_key: "exec_shell:true".to_string(),
            intent_summary: None,
            approval_force_prompt: false,
        }
    }

    #[tokio::test]
    async fn forkguard_host_approval_receipts_use_the_configured_directory() {
        enum Decision {
            Approve,
            Deny,
            Cancel,
            Retry,
        }
        let cases = [
            (Decision::Approve, ApprovalOutcome::ApprovedOnce),
            (Decision::Deny, ApprovalOutcome::Denied),
            (Decision::Cancel, ApprovalOutcome::Cancelled),
            (
                Decision::Retry,
                ApprovalOutcome::RetryWithPolicy {
                    policy: SandboxPolicy::DangerFullAccess,
                },
            ),
        ];

        for (index, (decision, expected)) in cases.into_iter().enumerate() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().join("prepared-receipts");
            std::fs::create_dir(&root).unwrap();
            let (mut engine, handle) = Engine::new(
                EngineConfig {
                    host: crate::core::engine::EngineHostOptions {
                        host_approval_receipts_dir: Some(root.clone()),
                        ..Default::default()
                    },
                    ..EngineConfig::default()
                },
                &Config::default(),
            );
            let store = crate::approval_log::ApprovalReceiptStore::new(root);
            let session_id = engine.session.id.clone();
            let tool_id = format!("tool-{index}");
            let event = approval_event(&tool_id);
            let pending_tool_id = tool_id.clone();
            let task = tokio::spawn(async move {
                engine
                    .request_tool_approval(&pending_tool_id, "exec_shell", event)
                    .await
            });

            let emitted = handle
                .rx_event
                .write()
                .await
                .recv()
                .await
                .expect("approval event");
            assert!(matches!(emitted, Event::ApprovalRequired { .. }));
            match decision {
                Decision::Approve => handle.approve_tool_call(&tool_id).await.expect("approve"),
                Decision::Deny => handle.deny_tool_call(&tool_id).await.expect("deny"),
                Decision::Cancel => handle.cancel(),
                Decision::Retry => handle
                    .retry_tool_with_policy(&tool_id, SandboxPolicy::DangerFullAccess)
                    .await
                    .expect("retry"),
            }

            let result = task.await.expect("approval task");
            match expected {
                ApprovalOutcome::ApprovedOnce => {
                    assert!(matches!(result, Ok(ApprovalResult::Approved)));
                }
                ApprovalOutcome::Denied => {
                    assert!(matches!(result, Ok(ApprovalResult::Denied)));
                }
                ApprovalOutcome::Cancelled => assert!(result.is_err()),
                ApprovalOutcome::RetryWithPolicy { .. } => {
                    assert!(matches!(result, Ok(ApprovalResult::RetryWithPolicy(_))));
                }
                ApprovalOutcome::Unavailable => unreachable!(),
            }
            let replay = store.replay(&session_id).expect("replay approvals");
            assert_eq!(replay.completed.len(), 1);
            assert_eq!(replay.completed[0].outcome, expected);
            assert!(replay.unmatched_asks.is_empty());
        }
    }

    #[tokio::test]
    async fn closed_approval_channel_is_persisted_as_unavailable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut engine, handle) = Engine::new(EngineConfig::default(), &Config::default());
        let store = crate::approval_log::ApprovalReceiptStore::new(tmp.path().join("sessions"));
        engine.approval_receipt_store = Ok(store.clone());
        let session_id = engine.session.id.clone();
        let events = handle.rx_event.clone();
        drop(handle);

        let task = tokio::spawn(async move {
            engine
                .request_tool_approval(
                    "tool-unavailable",
                    "exec_shell",
                    approval_event("tool-unavailable"),
                )
                .await
        });
        let emitted = events
            .write()
            .await
            .recv()
            .await
            .expect("approval event before channel closure is observed");
        assert!(matches!(emitted, Event::ApprovalRequired { .. }));
        assert!(task.await.expect("approval task").is_err());

        let replay = store.replay(&session_id).expect("replay approvals");
        assert_eq!(replay.completed.len(), 1);
        assert_eq!(replay.completed[0].outcome, ApprovalOutcome::Unavailable);
    }

    #[tokio::test]
    async fn stale_approval_decision_cannot_grant_current_request() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut engine, handle) = Engine::new(EngineConfig::default(), &Config::default());
        let store = crate::approval_log::ApprovalReceiptStore::new(tmp.path().join("sessions"));
        engine.approval_receipt_store = Ok(store.clone());
        let session_id = engine.session.id.clone();
        let mut task = tokio::spawn(async move {
            engine
                .request_tool_approval("tool-current", "exec_shell", approval_event("tool-current"))
                .await
        });

        let emitted = handle
            .rx_event
            .write()
            .await
            .recv()
            .await
            .expect("approval event");
        assert!(matches!(emitted, Event::ApprovalRequired { .. }));
        // A stale non-child id has no waiter: the caller is nacked instead of
        // being told its decision was accepted.
        assert!(
            handle.approve_tool_call("tool-stale").await.is_err(),
            "a stale decision must not report success"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut task)
                .await
                .is_err(),
            "a stale decision must not grant or close the current request"
        );
        // The stale decision must not have written any receipt: the ask is
        // still the only recorded entry for the session.
        let replay = store
            .replay(&session_id)
            .expect("replay after stale attempt");
        assert!(replay.completed.is_empty());
        assert_eq!(replay.unmatched_asks.len(), 1);
        handle
            .deny_tool_call("tool-current")
            .await
            .expect("deny current request");
        assert!(matches!(
            task.await.expect("approval task"),
            Ok(ApprovalResult::Denied)
        ));

        let replay = store.replay(&session_id).expect("replay approvals");
        assert_eq!(replay.completed.len(), 1);
        assert_eq!(replay.completed[0].outcome, ApprovalOutcome::Denied);
        assert!(replay.unmatched_asks.is_empty());
    }

    #[tokio::test]
    async fn terminal_receipt_failure_never_returns_a_grant() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut engine, handle) = Engine::new(EngineConfig::default(), &Config::default());
        let store = crate::approval_log::ApprovalReceiptStore::new(tmp.path().join("sessions"));
        engine.approval_receipt_store = Ok(store.clone());
        let session_id = engine.session.id.clone();
        let task = tokio::spawn(async move {
            engine
                .request_tool_approval(
                    "tool-write-fails",
                    "exec_shell",
                    approval_event("tool-write-fails"),
                )
                .await
        });

        let emitted = handle
            .rx_event
            .write()
            .await
            .recv()
            .await
            .expect("approval event");
        assert!(matches!(emitted, Event::ApprovalRequired { .. }));
        let log_path = store
            .sessions_dir()
            .join(session_id)
            .join("approval_receipts.jsonl");
        std::fs::remove_file(&log_path).expect("remove log after durable ask");
        std::fs::create_dir(&log_path).expect("replace log with unwritable directory");
        // The failed durable commit nacks the decision, so the caller learns
        // its approval never took effect instead of reading a bare enqueue
        // as success.
        assert!(
            handle.approve_tool_call("tool-write-fails").await.is_err(),
            "a decision whose outcome could not be committed must not report success"
        );

        assert!(
            task.await.expect("approval task").is_err(),
            "an approval decision without a committed terminal receipt must not grant execution"
        );
    }

    fn user_input_request() -> UserInputRequest {
        UserInputRequest {
            questions: vec![crate::tools::user_input::UserInputQuestion {
                header: "Confirm".to_string(),
                id: "confirm".to_string(),
                question: "Proceed?".to_string(),
                options: vec![
                    crate::tools::user_input::UserInputOption {
                        label: "yes".to_string(),
                        description: "proceed".to_string(),
                    },
                    crate::tools::user_input::UserInputOption {
                        label: "no".to_string(),
                        description: "stop".to_string(),
                    },
                ],
                allow_free_text: false,
                multi_select: false,
            }],
        }
    }

    #[tokio::test]
    async fn cancel_user_input_resolves_the_headless_wait_deterministically() {
        // The headless exec agent's `UserInputRequired` arm resolves the
        // otherwise-unbounded engine wait with `handle.cancel_user_input`;
        // this pins the engine side of that contract: the cancellation is
        // delivered (never dropped behind the approval multiplexer), the
        // wait returns promptly with the deterministic cancelled error, and
        // a cancellation for a *different* id does not end the wait.
        let (mut engine, handle) = Engine::new(EngineConfig::default(), &Config::default());
        let request = user_input_request();
        let task =
            tokio::spawn(async move { engine.await_user_input("call_headless", request).await });

        let emitted = handle
            .rx_event
            .write()
            .await
            .recv()
            .await
            .expect("user input event");
        let Event::UserInputRequired { id, .. } = emitted else {
            panic!("expected UserInputRequired, got {emitted:?}");
        };
        assert_eq!(id, "call_headless");

        // A decision for a different tool id must not resolve the wait:
        // the loop re-serves it rather than dropping the waiter. If the
        // unrelated cancellation *did* end the wait, the task below would
        // already be finished before the matching cancellation arrives.
        handle
            .cancel_user_input("call_unrelated")
            .await
            .expect("deliver unrelated cancellation");
        // Give the engine a scheduling opportunity to mis-consume it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !task.is_finished(),
            "a cancellation for a different tool id must not end the wait"
        );

        // The matching cancellation is the one that resolves the wait.
        handle
            .cancel_user_input("call_headless")
            .await
            .expect("deliver cancellation");

        let resolved = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the cancelled wait must resolve promptly")
            .expect("engine task");
        let rendered = format!("{resolved:?}");
        assert!(
            rendered.to_lowercase().contains("cancel"),
            "the wait must end as a cancelled error, got {resolved:?}"
        );
    }

    /// Spawn a native thread that acquires the receipt write lock, reports
    /// once it holds it, keeps the lock for `hold_for`, then releases. The
    /// engine's decided-receipt append then blocks exactly like slow
    /// persistence (contended file lock or fsync) would, with no code-level
    /// seam. The lock file must already exist (the durable ask creates it).
    fn hold_receipt_lock_for(
        lock_path: &std::path::Path,
        hold_for: Duration,
    ) -> (std::sync::mpsc::Receiver<()>, std::thread::JoinHandle<()>) {
        let lock_path = lock_path.to_path_buf();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let lock_file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .expect("open receipt lock");
            let mut receipt_lock = fd_lock::RwLock::new(lock_file);
            let guard = receipt_lock.write().expect("acquire receipt lock");
            held_tx.send(()).expect("report held receipt lock");
            std::thread::sleep(hold_for);
            drop(guard);
        });
        (held_rx, holder)
    }

    #[tokio::test]
    async fn slow_receipt_commit_converges_on_the_real_outcome() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut engine, mut handle) = Engine::new(EngineConfig::default(), &Config::default());
        let store = crate::approval_log::ApprovalReceiptStore::new(tmp.path().join("sessions"));
        engine.approval_receipt_store = Ok(store.clone());
        let session_id = engine.session.id.clone();
        handle
            .set_approval_ack_windows_for_test(Duration::from_millis(150), Duration::from_secs(5));
        let task = tokio::spawn(async move {
            engine
                .request_tool_approval(
                    "tool-slow-commit",
                    "exec_shell",
                    approval_event("tool-slow-commit"),
                )
                .await
        });

        let emitted = handle
            .rx_event
            .write()
            .await
            .recv()
            .await
            .expect("approval event");
        assert!(matches!(emitted, Event::ApprovalRequired { .. }));

        // Hold the receipt lock so the engine's decided-receipt append
        // blocks past the fast ack deadline, exactly like slow persistence
        // (file lock or fsync) would.
        let lock_path = store
            .sessions_dir()
            .join(&session_id)
            .join("approval_receipts.lock");
        let (held, holder) = hold_receipt_lock_for(&lock_path, Duration::from_millis(400));
        held.recv()
            .expect("holder thread must hold the receipt lock");

        // The ack deadline (150ms) expires, but the settle window keeps the
        // receiver alive and reports the real outcome once persistence
        // lands. Reporting "not applied" here would be the false refusal:
        // the receipt commits and the tool proceeds right after it.
        handle
            .approve_tool_call("tool-slow-commit")
            .await
            .expect("a slow commit crossing the ack deadline must converge on applied");

        assert!(matches!(
            task.await.expect("approval task"),
            Ok(ApprovalResult::Approved)
        ));
        let replay = store.replay(&session_id).expect("replay approvals");
        assert_eq!(replay.completed.len(), 1);
        assert_eq!(replay.completed[0].outcome, ApprovalOutcome::ApprovedOnce);
        assert!(replay.unmatched_asks.is_empty());
        holder.join().expect("holder thread");
    }

    #[tokio::test]
    async fn settle_expiry_reports_unknown_outcome_not_refusal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut engine, mut handle) = Engine::new(EngineConfig::default(), &Config::default());
        let store = crate::approval_log::ApprovalReceiptStore::new(tmp.path().join("sessions"));
        engine.approval_receipt_store = Ok(store.clone());
        let session_id = engine.session.id.clone();
        handle.set_approval_ack_windows_for_test(
            Duration::from_millis(120),
            Duration::from_millis(250),
        );
        let mut task = tokio::spawn(async move {
            engine
                .request_tool_approval(
                    "tool-still-committing",
                    "exec_shell",
                    approval_event("tool-still-committing"),
                )
                .await
        });

        let emitted = handle
            .rx_event
            .write()
            .await
            .recv()
            .await
            .expect("approval event");
        assert!(matches!(emitted, Event::ApprovalRequired { .. }));

        // Hold the receipt lock past both windows: the commit is still in
        // flight when the caller gives up.
        let lock_path = store
            .sessions_dir()
            .join(&session_id)
            .join("approval_receipts.lock");
        let (held, holder) = hold_receipt_lock_for(&lock_path, Duration::from_millis(700));
        held.recv()
            .expect("holder thread must hold the receipt lock");

        let error = handle
            .approve_tool_call("tool-still-committing")
            .await
            .expect_err("both ack windows expired");
        assert!(
            error
                .downcast_ref::<crate::core::engine::ApprovalAckUnknownError>()
                .is_some(),
            "settle expiry must surface the typed unknown-outcome error, got {error:#}"
        );
        assert!(
            !error.to_string().contains("not applied"),
            "an unknown outcome must not be worded as a refusal: {error}"
        );

        // The decision was not refused: the tool is still awaiting its
        // committed approval.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut task)
                .await
                .is_err(),
            "an unconfirmed decision must not have granted execution yet"
        );

        // Once persistence lands the approval applies for real — the
        // unknown report stayed honest instead of claiming a refusal.
        holder.join().expect("holder thread releases the lock");
        assert!(matches!(
            task.await.expect("approval task"),
            Ok(ApprovalResult::Approved)
        ));
        let replay = store.replay(&session_id).expect("replay approvals");
        assert_eq!(replay.completed.len(), 1);
        assert_eq!(replay.completed[0].outcome, ApprovalOutcome::ApprovedOnce);
    }
}
