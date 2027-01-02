//! Last-round coverage floor for compaction replacement history.
//!
//! Compaction may summarize older turns, but the latest user round (user
//! text plus following assistant/tool results) must survive verbatim,
//! bounded, or the pass is refused. See [`SURVIVAL_CONTRACT.md`].
//!
//! Which messages count as the checkpoint is decided per history through
//! [`CheckpointEra`]: in a post-provenance history only the stamped carrier
//! is a checkpoint, so a user turn that pastes the bare summary header
//! anchors the round, survives the replacement, and is retained like any
//! other turn; pre-provenance histories keep the loose recognition.

use anyhow::Result;

use crate::history_recognition::CheckpointEra;
use crate::models::{ContentBlock, Message, SystemPrompt};
use crate::runtime_handoff::UserTurnPromptKind;

use super::{
    COMPACT_RETAINED_USER_MESSAGE_MAX_TOKENS, compaction_checkpoint_message,
    is_compaction_checkpoint_message, retained_user_messages_with_origins, truncate_retained_block,
    user_text_of,
};

const LAST_ROUND_TOOL_RESULT_MAX_CHARS: usize = 8 * 1024;
const LAST_ROUND_THINKING_MAX_CHARS: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionPath {
    #[default]
    Summary,
    PruneOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompactionCoverage {
    pub path: CompactionPath,
    pub last_round_messages: usize,
    pub last_round_tool_results: usize,
    pub last_round_assistant: bool,
    pub dropped_messages: usize,
    pub anchors_chars: usize,
}

impl CompactionCoverage {
    #[must_use]
    pub fn receipt_clause(&self) -> String {
        let path = match self.path {
            CompactionPath::Summary => "summary",
            CompactionPath::PruneOnly => "prune-only",
        };
        let assistant = if self.last_round_assistant {
            ", assistant"
        } else {
            ""
        };
        let mut clause = format!(
            "{path}; last round kept: {} messages ({} tool results{assistant})",
            self.last_round_messages, self.last_round_tool_results
        );
        if self.anchors_chars > 0 {
            clause.push_str(&format!("; anchors {} chars", self.anchors_chars));
        }
        clause
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastCompactionSnapshot {
    pub auto: bool,
    pub coverage: CompactionCoverage,
    pub messages_before: usize,
    pub messages_after: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompactionKeep {
    pub has_checkpoint: bool,
    pub last_round_messages: usize,
    pub last_round_tool_results: usize,
    pub last_round_assistant: bool,
}

#[must_use]
pub fn inspect_compaction_keep(messages: &[Message]) -> CompactionKeep {
    let checkpoints = CheckpointEra::of_history(messages);
    let last_round = last_round_slice(messages);
    CompactionKeep {
        // Existence check: a stamped carrier also matches the loose form, so
        // "any checkpoint" reads the same in both eras and needs no era here.
        has_checkpoint: messages.iter().any(is_compaction_checkpoint_message),
        last_round_messages: last_round
            .iter()
            .filter(|message| is_round_message(checkpoints, message))
            .count(),
        last_round_tool_results: last_round.iter().flat_map(tool_result_ids).count(),
        last_round_assistant: last_round
            .iter()
            .any(|message| message.role.is_assistant_like()),
    }
}

#[must_use]
pub fn pinned_anchors_text(workspace: Option<&std::path::Path>) -> Option<String> {
    let workspace = workspace?;
    let primary = workspace.join(".codewhale").join("anchors.md");
    let relative = if std::fs::symlink_metadata(&primary).is_ok() {
        ".codewhale/anchors.md"
    } else {
        ".deepseek/anchors.md"
    };
    crate::utils::read_workspace_prompt_file(workspace, relative)
        .map(|contents| contents.trim().to_string())
        .filter(|contents| !contents.is_empty())
}

fn is_plain_user_text(checkpoints: CheckpointEra, message: &Message) -> bool {
    !checkpoints.is_checkpoint(message)
        && crate::runtime_handoff::classify_user_turn_prompt_in_era(checkpoints, message)
            == UserTurnPromptKind::Editable
        && user_text_of(message).is_some()
}

fn user_prompt_text_of(checkpoints: CheckpointEra, message: &Message) -> Option<String> {
    is_plain_user_text(checkpoints, message)
        .then(|| user_text_of(message))
        .flatten()
}

fn is_round_message(checkpoints: CheckpointEra, message: &Message) -> bool {
    !crate::runtime_handoff::is_internal_runtime_handoff(message)
        && !checkpoints.is_checkpoint(message)
}

fn last_plain_user_index(
    messages: &[Message],
    end: usize,
    checkpoints: CheckpointEra,
) -> Option<usize> {
    messages[..end]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, message)| is_plain_user_text(checkpoints, message).then_some(idx))
}

fn slice_has_tool_result(messages: &[Message], start: usize) -> bool {
    messages[start..].iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    })
}

#[must_use]
pub(crate) fn last_round_start(messages: &[Message]) -> usize {
    let checkpoints = CheckpointEra::of_history(messages);
    let Some(last_user) = last_plain_user_index(messages, messages.len(), checkpoints) else {
        return 0;
    };
    if slice_has_tool_result(messages, last_user) {
        return last_user;
    }
    // Trailing toolless user/assistant turns still need the previous
    // tool-bearing round; otherwise those results vanish behind the summary.
    // If no tool round exists, keep only the latest user turn so chat-only
    // sessions can still summarize older text.
    let mut candidate = last_user;
    loop {
        let Some(prev) = last_plain_user_index(messages, candidate, checkpoints) else {
            return last_user;
        };
        if slice_has_tool_result(messages, prev) {
            return prev;
        }
        candidate = prev;
    }
}

#[must_use]
pub(crate) fn last_round_range(messages: &[Message]) -> (usize, usize) {
    let start = last_round_start(messages).min(messages.len());
    // An older summary can sit in the middle once later turns are appended.
    // The whole suffix must remain in the coverage floor; the old summary is
    // removed when building the replacement, not used as a cut point.
    (start, messages.len())
}

/// How many round messages the open round kept in a history carrying a
/// checkpoint; `None` when there is no checkpoint to report on.
#[must_use]
pub fn last_round_kept_count(messages: &[Message]) -> Option<usize> {
    // Existence check: same in both eras (a stamped carrier also matches the
    // loose form), so no era is needed here.
    messages
        .iter()
        .any(is_compaction_checkpoint_message)
        .then(|| {
            let checkpoints = CheckpointEra::of_history(messages);
            last_round_slice(messages)
                .iter()
                .filter(|message| is_round_message(checkpoints, message))
                .count()
        })
}

fn last_round_slice(messages: &[Message]) -> &[Message] {
    let (start, end) = last_round_range(messages);
    &messages[start..end]
}

pub(super) fn bound_last_round(checkpoints: CheckpointEra, messages: &[Message]) -> Vec<Message> {
    let mut round: Vec<_> = messages
        .iter()
        .filter(|message| !checkpoints.is_checkpoint(message))
        .cloned()
        .collect();
    for message in &mut round {
        for block in &mut message.content {
            if let ContentBlock::ToolResult {
                content,
                content_blocks,
                ..
            } = block
            {
                if truncate_retained_block("tool result", content, LAST_ROUND_TOOL_RESULT_MAX_CHARS)
                {
                    *content_blocks = None;
                }
                continue;
            }
            if let ContentBlock::Thinking {
                thinking,
                signature,
                ..
            } = block
                && signature.is_none()
            {
                truncate_retained_block("thinking block", thinking, LAST_ROUND_THINKING_MAX_CHARS);
            }
        }
    }
    round
}

fn tool_result_ids(message: &Message) -> Vec<String> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

fn has_tool_result_id(message: &Message, id: &str) -> bool {
    message.content.iter().any(|block| {
        matches!(
            block,
            ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id
        )
    })
}

fn tool_use_ids(message: &Message) -> Vec<String> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn has_tool_use_id(message: &Message, id: &str) -> bool {
    message.content.iter().any(|block| {
        matches!(
            block,
            ContentBlock::ToolUse { id: seen, .. } if seen == id
        )
    })
}

fn assistant_text_of(message: &Message) -> Option<String> {
    if !message.role.is_assistant_like() {
        return None;
    }
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// A retained copy may be truncated (`bound_last_round` caps oversized blocks),
/// so a prefix either way counts as survival -- but nothing weaker does.
fn survives(text: &str, replacement: &[Message], of: impl Fn(&Message) -> Option<String>) -> bool {
    replacement.iter().any(|message| {
        of(message)
            .is_some_and(|kept| kept == text || text.starts_with(&kept) || kept.starts_with(text))
    })
}

pub(crate) fn validate_last_round_coverage(
    original: &[Message],
    replacement: &[Message],
) -> Result<()> {
    let checkpoints = CheckpointEra::of_history(original);
    let last_round = last_round_slice(original);
    if last_round.is_empty() {
        return Ok(());
    }
    // Every user turn in the round, not the first one `find_map` happens to
    // reach. `last_round_start` walks back past a toolless tail to the previous
    // tool-bearing turn, so the round routinely spans two user messages -- and
    // checking only the earliest let a rewrite drop the *latest* one, which is
    // the turn this whole contract exists to keep.
    for text in last_round
        .iter()
        .filter_map(|message| user_prompt_text_of(checkpoints, message))
    {
        if !survives(&text, replacement, |message| {
            user_prompt_text_of(checkpoints, message)
        }) {
            anyhow::bail!(
                "Compaction coverage floor: a last-round user message was dropped; history was not replaced."
            );
        }
    }
    for id in last_round.iter().flat_map(tool_result_ids) {
        if !replacement
            .iter()
            .any(|message| has_tool_result_id(message, &id))
        {
            anyhow::bail!(
                "Compaction coverage floor: last-round tool result {id} was dropped; history was not replaced."
            );
        }
    }
    // The call, not just its result. Keeping a tool_result whose tool_use was
    // summarized away leaves an orphaned result that providers reject outright.
    for id in last_round.iter().flat_map(tool_use_ids) {
        if !replacement
            .iter()
            .any(|message| has_tool_use_id(message, &id))
        {
            anyhow::bail!(
                "Compaction coverage floor: last-round tool call {id} was dropped; history was not replaced."
            );
        }
    }
    // Match the assistant's actual output. An existential "some assistant
    // message survived" check passed on a replacement whose only assistant
    // message was the summary the rewrite had just written.
    for text in last_round.iter().filter_map(assistant_text_of) {
        if !survives(&text, replacement, assistant_text_of) {
            anyhow::bail!(
                "Compaction coverage floor: last-round assistant output was dropped; history was not replaced."
            );
        }
    }
    if last_round
        .iter()
        .any(|message| message.role.is_assistant_like())
        && !replacement
            .iter()
            .any(|message| message.role.is_assistant_like())
    {
        anyhow::bail!(
            "Compaction coverage floor: last-round assistant output was dropped; history was not replaced."
        );
    }
    Ok(())
}

pub(crate) fn require_text_survives(
    replacement: &[Message],
    needle: &str,
    label: &str,
) -> Result<()> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Ok(());
    }
    let kept = replacement.iter().any(|message| {
        message.content.iter().any(|block| match block {
            ContentBlock::Text { text, .. } => text.contains(needle),
            ContentBlock::ToolResult { content, .. } => content.contains(needle),
            _ => false,
        })
    });
    if !kept {
        anyhow::bail!("Compaction coverage floor: {label} was dropped; history was not replaced.");
    }
    Ok(())
}

pub(crate) fn validate_survival_contract(
    original: &[Message],
    replacement: &[Message],
    anchors: Option<&str>,
) -> Result<()> {
    validate_last_round_coverage(original, replacement)?;
    // The receipt count reads the replacement in its own era: a replacement
    // carrying the engine-stamped receipt is modern, so retained turns that
    // paste the bare header do not count as duplicated summaries, while a
    // legacy-shaped replacement keeps the loose count that the fixture
    // matrix pins. A post-provenance *original* raises the bar instead: the
    // engine stamps every replacement it builds, and the stamped carrier is
    // the only form request rewriting relocates, so a replacement of a
    // modern history without a stamp is a dropped receipt even where a
    // retained pasted turn would loosely count as one.
    let receipts = if CheckpointEra::of_history(original).is_post_provenance() {
        CheckpointEra::POST_PROVENANCE
    } else {
        CheckpointEra::of_history(replacement)
    };
    let checkpoints = replacement
        .iter()
        .filter(|message| receipts.is_checkpoint(message))
        .count();
    if checkpoints == 0 {
        anyhow::bail!(
            "Compaction coverage floor: checkpoint receipt was dropped; history was not replaced."
        );
    }
    if checkpoints > 1 {
        anyhow::bail!(
            "Compaction coverage floor: prior summaries were duplicated; history was not replaced."
        );
    }
    if let Some(anchors) = anchors {
        require_text_survives(replacement, anchors, "pinned /anchor text")?;
    }
    Ok(())
}

pub(super) fn measure_coverage(
    original: &[Message],
    replacement: &[Message],
    path: CompactionPath,
    anchors_chars: usize,
) -> CompactionCoverage {
    let checkpoints = CheckpointEra::of_history(replacement);
    let last_round = last_round_slice(replacement);
    CompactionCoverage {
        path,
        last_round_messages: last_round
            .iter()
            .filter(|message| is_round_message(checkpoints, message))
            .count(),
        last_round_tool_results: last_round.iter().flat_map(tool_result_ids).count(),
        last_round_assistant: last_round
            .iter()
            .any(|message| message.role.is_assistant_like()),
        dropped_messages: original.len().saturating_sub(replacement.len()),
        anchors_chars,
    }
}

/// The local summary builder's replacement history plus where every slot
/// came from: `origins[i]` is the index in the source history that
/// `messages[i]` was carried from, or `None` for a message the builder
/// authored itself (the appended checkpoint). The map is order-preserving
/// and injective, so positional bookkeeping recorded against the source
/// history — the standing-posture baseline entries — can follow a retained
/// turn to its new slot instead of being vacated with the rest of the
/// provider-unmappable layout.
pub(super) struct ReplacementHistory {
    pub(super) messages: Vec<Message>,
    pub(super) origins: Vec<Option<usize>>,
}

pub(super) fn build_replacement_history(
    messages: &[Message],
    checkpoint_text: &str,
    anchors: Option<&str>,
) -> Result<ReplacementHistory> {
    let checkpoints = CheckpointEra::of_history(messages);
    let (start, end) = last_round_range(messages);
    let (mut retained, mut origins) = retained_user_messages_with_origins(
        checkpoints,
        &messages[..start],
        COMPACT_RETAINED_USER_MESSAGE_MAX_TOKENS,
    );
    let round = &messages[start..end];
    // `bound_last_round` keeps every non-checkpoint slot of the round
    // (rewriting oversized blocks in place), so each kept message's origin is
    // its source index; the dropped checkpoints have no counterpart below.
    for (offset, message) in round.iter().enumerate() {
        if !checkpoints.is_checkpoint(message) {
            origins.push(Some(start + offset));
        }
    }
    retained.extend(bound_last_round(checkpoints, round));
    retained.push(compaction_checkpoint_message(&SystemPrompt::Text(
        checkpoint_text.to_string(),
    )));
    origins.push(None);
    debug_assert_eq!(retained.len(), origins.len());
    validate_survival_contract(messages, &retained, anchors)?;
    Ok(ReplacementHistory {
        messages: retained,
        origins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{
        COMPACTION_SUMMARY_MARKER, compaction_checkpoint_message, retained_user_messages,
    };
    use crate::models::{ContentBlock, Role};
    use serde_json::json;

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: Role::from(role),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    fn tool_use(id: &str, name: &str, input: serde_json::Value) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
                caller: None,
                thought_signature: None,
            }],
        }
    }

    fn tool_result(id: &str, content: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: content.to_string(),
                is_error: None,
                content_blocks: None,
            }],
        }
    }

    fn checkpoint(summary: &str) -> Message {
        compaction_checkpoint_message(&SystemPrompt::Text(format!(
            "{COMPACTION_SUMMARY_MARKER}: {summary}"
        )))
    }

    #[test]
    fn coverage_floor_rejects_a_replacement_that_drops_last_round_tools() {
        let original = vec![
            msg("user", "Run the failing test."),
            msg("assistant", "Running."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "test session_store::roundtrip ... FAILED"),
        ];
        let gutting = vec![
            msg("user", "Run the failing test."),
            checkpoint("and kept going"),
        ];
        let error = validate_last_round_coverage(&original, &gutting)
            .expect_err("dropping the last tool result must fail the coverage floor");
        assert!(error.to_string().contains("tool result live"), "{error}");
        assert!(validate_last_round_coverage(&original, &original).is_ok());
    }

    #[test]
    fn coverage_floor_rejects_a_replacement_that_drops_last_round_assistant() {
        let original = vec![
            msg("user", "What failed?"),
            msg("assistant", "session_store::roundtrip panics on reload."),
        ];
        let error = validate_last_round_coverage(&original, &[msg("user", "What failed?")])
            .expect_err("dropping last-round assistant text must fail closed");
        assert!(error.to_string().contains("assistant"), "{error}");
    }

    /// The round spans the tool-bearing turn *and* the toolless tail after it,
    /// because `last_round_start` walks back for the tools. Checking only the
    /// first user text it found meant a rewrite could keep the older question
    /// and drop the one the person actually just asked.
    #[test]
    fn coverage_floor_rejects_a_replacement_that_drops_the_latest_user_turn() {
        let original = vec![
            msg("user", "Run the suite."),
            msg("assistant", "Running."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            msg("user", "Now ship it."),
            msg("assistant", "Shipping."),
        ];
        assert_eq!(last_round_start(&original), 0, "round must span both turns");

        let drops_latest = vec![
            msg("user", "Run the suite."),
            msg("assistant", "Running."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            checkpoint("then shipped"),
        ];
        let error = validate_last_round_coverage(&original, &drops_latest)
            .expect_err("dropping the latest user turn must fail the coverage floor");
        assert!(error.to_string().contains("user message"), "{error}");
        assert!(validate_last_round_coverage(&original, &original).is_ok());
    }

    /// A surviving `tool_result` whose `tool_use` was summarized away is an
    /// orphan the provider rejects, so the floor must cover the call too.
    #[test]
    fn coverage_floor_rejects_a_replacement_that_drops_the_tool_call() {
        let original = vec![
            msg("user", "Run the failing test."),
            msg("assistant", "Running."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "FAILED"),
        ];
        let orphaned = vec![
            msg("user", "Run the failing test."),
            msg("assistant", "Running."),
            tool_result("live", "FAILED"),
            checkpoint("and it failed"),
        ];
        let error = validate_last_round_coverage(&original, &orphaned)
            .expect_err("dropping the tool call must fail the coverage floor");
        assert!(error.to_string().contains("tool call live"), "{error}");
    }

    /// "Some assistant message survived" was satisfied by the summary the
    /// rewrite had just written, so the round's real output could vanish.
    #[test]
    fn coverage_floor_rejects_assistant_output_replaced_by_a_summary() {
        let original = vec![
            msg("user", "What failed?"),
            msg("assistant", "session_store::roundtrip panics on reload."),
        ];
        let summarized = vec![
            msg("user", "What failed?"),
            msg("assistant", "Earlier we discussed several test failures."),
        ];
        let error = validate_last_round_coverage(&original, &summarized)
            .expect_err("substituting a summary for the round's output must fail closed");
        assert!(error.to_string().contains("assistant"), "{error}");
    }

    #[test]
    fn survival_contract_rejects_dropped_anchors_and_receipts() {
        let original = vec![msg("user", "Keep the pin."), msg("assistant", "Anchored.")];
        let without_receipt = vec![msg("user", "Keep the pin."), msg("assistant", "Anchored.")];
        let error = validate_survival_contract(&original, &without_receipt, Some("ship 0.9.12"))
            .expect_err("missing checkpoint receipt must fail closed");
        assert!(error.to_string().contains("receipt"), "{error}");

        let without_anchor = vec![
            msg("user", "Keep the pin."),
            msg("assistant", "Anchored."),
            checkpoint("progress without the pin"),
        ];
        let error = validate_survival_contract(&original, &without_anchor, Some("ship 0.9.12"))
            .expect_err("dropped /anchor text must fail closed");
        assert!(error.to_string().contains("anchor"), "{error}");
    }

    /// Issue pinvou-agent#594 residual 1+2: in a history that carries the
    /// stamped carrier, a user turn pasting the full summary header is
    /// content — it is retained and carried verbatim into the replacement,
    /// and the receipt count stays 1 instead of rejecting the rewrite as a
    /// duplicated summary.
    #[test]
    fn forkguard_pasted_header_turn_survives_recompaction_post_provenance() {
        let pasted_text =
            crate::compaction::build_compaction_summary_block_text("pasted handoff note", "");
        let messages = vec![
            msg("user", "Run the suite now."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            checkpoint("suite finished"),
            msg("assistant", "done"),
            msg("user", &pasted_text),
        ];
        assert!(
            !crate::history_recognition::is_generated_compaction_checkpoint(&messages[5]),
            "the pasted turn carries no provenance block"
        );

        let next = crate::compaction::build_compaction_summary_block_text("second summary", "");
        let replacement = build_replacement_history(&messages, &next, None)
            .expect("a pasted-header turn must not break or lose the round")
            .messages;

        assert!(
            replacement
                .iter()
                .any(|message| user_text_of(message).as_deref() == Some(pasted_text.as_str())),
            "the pasted turn is user intent, not the checkpoint: {replacement:?}"
        );
        assert_eq!(
            replacement
                .iter()
                .filter(|message| {
                    crate::history_recognition::is_generated_compaction_checkpoint(message)
                })
                .count(),
            1,
            "the pasted turn must not count as a duplicated summary: {replacement:?}"
        );
    }

    /// Pre-provenance boundary (issue pinvou-agent#594): with no stamped
    /// carrier anywhere, a turn pasting the bare header is indistinguishable
    /// from the saved summary carrier, so the loose recognition keeps
    /// applying and the replacement swaps it out instead of retaining it.
    #[test]
    fn legacy_history_still_replaces_a_bare_header_turn() {
        let bare_text =
            crate::compaction::build_compaction_summary_block_text("an old pasted note", "");
        let messages = vec![
            msg("user", "Run the suite now."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            msg("user", &bare_text),
            msg("assistant", "done"),
            msg("user", "next question"),
        ];

        let next = crate::compaction::build_compaction_summary_block_text("second summary", "");
        let replacement = build_replacement_history(&messages, &next, None)
            .expect("legacy loose recognition still replaces the bare carrier")
            .messages;

        assert!(
            replacement
                .iter()
                .all(|message| user_text_of(message).as_deref() != Some(bare_text.as_str())),
            "a bare header turn in a legacy history reads as the old summary: {replacement:?}"
        );
        assert_eq!(
            replacement
                .iter()
                .filter(|message| is_compaction_checkpoint_message(message))
                .count(),
            1
        );
    }

    /// Issue pinvou-agent#594 residual 4: retention carries a pasted-header
    /// turn verbatim only in a post-provenance history; a legacy history
    /// keeps skipping it because the bare form is the saved carrier's shape.
    #[test]
    fn forkguard_retention_carries_a_pasted_header_turn_only_post_provenance() {
        let pasted_text =
            crate::compaction::build_compaction_summary_block_text("pasted handoff note", "");
        let pasted = msg("user", &pasted_text);
        let modern = vec![msg("user", "earlier"), pasted.clone(), checkpoint("done")];
        let kept = retained_user_messages(CheckpointEra::of_history(&modern), &modern, 10_000);
        let texts: Vec<_> = kept.iter().filter_map(user_text_of).collect();
        assert_eq!(texts, ["earlier", pasted_text.as_str()], "{kept:?}");

        let legacy = vec![msg("user", "earlier"), pasted];
        let kept = retained_user_messages(CheckpointEra::of_history(&legacy), &legacy, 10_000);
        let texts: Vec<_> = kept.iter().filter_map(user_text_of).collect();
        assert_eq!(texts, ["earlier"], "{kept:?}");
    }

    /// A post-provenance original demands its stamped receipt even from a
    /// hand-built stampless replacement: the engine stamps every replacement
    /// it builds, and a retained pasted turn (or a legacy bare carrier) must
    /// not satisfy the floor loosely.
    #[test]
    fn survival_contract_demands_a_stamped_receipt_for_a_post_provenance_original() {
        let pasted_text =
            crate::compaction::build_compaction_summary_block_text("pasted handoff note", "");
        let original = vec![
            msg("user", "Run the suite now."),
            checkpoint("suite finished"),
            msg("user", &pasted_text),
        ];
        let replacement = vec![
            msg("user", "Run the suite now."),
            msg("user", &pasted_text),
            msg(
                "user",
                &crate::compaction::build_compaction_summary_block_text("second summary", ""),
            ),
        ];
        let error = validate_survival_contract(&original, &replacement, None)
            .expect_err("a modern original's receipt must be the stamped carrier");
        assert!(error.to_string().contains("receipt"), "{error}");
    }

    /// In a post-provenance history the pasted-header turn anchors the round
    /// and counts as a round message; the same shapes under the legacy era
    /// keep reading the bare carrier as the checkpoint.
    #[test]
    fn forkguard_round_slicing_counts_a_pasted_turn_post_provenance() {
        let pasted_text =
            crate::compaction::build_compaction_summary_block_text("pasted handoff note", "");
        let modern = vec![
            checkpoint("suite finished"),
            msg("user", &pasted_text),
            msg("assistant", "done"),
        ];
        assert_eq!(
            last_round_start(&modern),
            1,
            "the pasted turn anchors the round"
        );
        assert_eq!(
            last_round_kept_count(&modern),
            Some(2),
            "the pasted turn and the assistant reply are round messages"
        );

        let legacy = vec![
            msg("user", "Run the suite now."),
            msg("user", &pasted_text),
            msg("assistant", "done"),
        ];
        assert_eq!(
            last_round_start(&legacy),
            0,
            "the bare header turn reads as the old carrier"
        );
        assert_eq!(
            last_round_kept_count(&legacy),
            Some(2),
            "the loose carrier is excluded; the earlier turn and the reply are the round"
        );
    }

    #[test]
    fn forkguard_marker_quoted_by_a_user_turn_survives_recompaction() {
        let quoting = "why does my log say 'Another language model started to solve this problem'?";
        let mut messages = vec![
            msg("user", "Run the suite now."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            checkpoint("suite finished"),
        ];
        crate::runtime_handoff::replace_agent_topology_checkpoint(&mut messages, &[]);
        messages.push(msg("assistant", "It is the compaction header."));
        messages.push(msg("user", quoting));

        let next = crate::compaction::build_compaction_summary_block_text("second summary", "");
        let replacement = build_replacement_history(&messages, &next, None)
            .expect("a quoting user turn must not break the round")
            .messages;

        assert!(
            replacement
                .iter()
                .any(|message| user_text_of(message).as_deref() == Some(quoting)),
            "the quoting turn is user intent, not the checkpoint: {replacement:?}"
        );
        assert_eq!(
            replacement
                .iter()
                .filter(|message| is_compaction_checkpoint_message(message))
                .count(),
            1
        );
    }

    #[test]
    fn last_round_starts_at_the_latest_plain_user_message() {
        let messages = vec![
            msg("user", "older"),
            msg("assistant", "working"),
            tool_result("old", "stale"),
            msg("user", "Run the suite now."),
            msg("assistant", "Rerunning."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
        ];
        assert_eq!(last_round_start(&messages), 3); // last user with tools
        let (start, end) = last_round_range(&messages);
        let kept = bound_last_round(CheckpointEra::of_history(&messages), &messages[start..end]);
        assert!(kept.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { tool_use_id, content, .. }
                        if tool_use_id == "live" && content == "ok"
                )
            })
        }));
    }

    #[test]
    fn forkguard_mid_round_topology_is_not_a_user_turn_on_recompaction() {
        let mut messages = vec![
            msg("user", "Run the suite now."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            compaction_checkpoint_message(&SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("suite finished", ""),
            )),
        ];
        crate::runtime_handoff::replace_agent_topology_checkpoint(&mut messages, &[]);
        assert!(crate::runtime_handoff::is_internal_runtime_handoff(
            &messages[1]
        ));
        assert_eq!(last_round_start(&messages), 0);
        assert_eq!(inspect_compaction_keep(&messages).last_round_messages, 3);
        assert_eq!(
            measure_coverage(&messages, &messages, CompactionPath::Summary, 0).last_round_messages,
            3
        );

        let without_prompt = messages[1..].to_vec();
        assert!(validate_last_round_coverage(&messages, &without_prompt).is_err());

        messages.push(msg("user", "One more question."));
        let retained =
            retained_user_messages(CheckpointEra::of_history(&messages), &messages, 10_000);
        let texts: Vec<_> = retained.iter().filter_map(user_text_of).collect();
        assert_eq!(texts, ["Run the suite now.", "One more question."]);
    }

    #[test]
    fn forkguard_recompaction_keeps_turns_after_the_previous_summary() {
        let mut messages = vec![
            msg("user", "Run the suite now."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            compaction_checkpoint_message(&SystemPrompt::Text(
                crate::compaction::build_compaction_summary_block_text("suite finished", ""),
            )),
        ];
        crate::runtime_handoff::replace_agent_topology_checkpoint(&mut messages, &[]);
        messages.push(msg("assistant", "The suite passed."));
        messages.push(msg("user", "Explain the next step."));
        messages.push(msg("assistant", "Check the release notes."));

        let (start, end) = last_round_range(&messages);
        assert_eq!((start, end), (0, messages.len()));
        let next = crate::compaction::build_compaction_summary_block_text("new summary", "");
        let replacement = build_replacement_history(&messages, &next, None)
            .unwrap()
            .messages;
        let texts: Vec<_> = replacement.iter().filter_map(user_text_of).collect();
        assert!(texts.iter().any(|text| text == "Run the suite now."));
        assert!(texts.iter().any(|text| text == "Explain the next step."));
        assert!(replacement.iter().any(|message| {
            assistant_text_of(message).as_deref() == Some("Check the release notes.")
        }));
        assert_eq!(
            replacement
                .iter()
                .filter(|message| is_compaction_checkpoint_message(message))
                .count(),
            1
        );
        let dropped_new_turn: Vec<_> = replacement
            .into_iter()
            .filter(|message| user_text_of(message).as_deref() != Some("Explain the next step."))
            .collect();
        assert!(validate_last_round_coverage(&messages, &dropped_new_turn).is_err());
    }

    #[test]
    fn last_round_walks_back_through_toolless_tails_to_the_tool_round() {
        let original = vec![
            msg("user", "Run the failing test."),
            msg("assistant", "Running."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "test session_store::roundtrip ... FAILED"),
            msg("user", "ok thanks"),
            msg("assistant", "you're welcome"),
            msg("user", "one more thing"),
            msg("assistant", "sure"),
        ];
        assert_eq!(last_round_start(&original), 0);
        let next = format!("{COMPACTION_SUMMARY_MARKER}: keep the failing test result");
        let replaced = build_replacement_history(&original, &next, None)
            .expect("toolless tails must not drop the last tool result")
            .messages;
        assert!(replaced.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { tool_use_id, content, .. }
                        if tool_use_id == "live" && content.contains("FAILED")
                )
            })
        }));
    }

    #[test]
    fn chat_only_history_keeps_the_latest_user_round() {
        let messages = vec![
            msg("user", "hello"),
            msg("assistant", "hi"),
            msg("user", "how are you"),
            msg("assistant", "fine"),
        ];
        assert_eq!(last_round_start(&messages), 2);
    }

    #[test]
    fn replacement_history_reports_where_every_retained_slot_came_from() {
        // Ordinary no-tool rounds: the builder retains the early user turn
        // (rebuilt), keeps the latest round verbatim, and appends a
        // checkpoint it authored. The origin map is what lets positional
        // records — the standing-baseline entries — follow a retained turn
        // to its new slot instead of being vacated with the layout.
        let messages = vec![
            msg("user", "earlier question"),
            msg("assistant", "earlier answer"),
            msg("user", "latest question"),
            msg("assistant", "latest answer"),
        ];
        let next = crate::compaction::build_compaction_summary_block_text("handoff", "");
        let replacement = build_replacement_history(&messages, &next, None)
            .expect("chat-only history must compact");
        assert_eq!(replacement.messages.len(), replacement.origins.len());
        assert_eq!(
            replacement.origins,
            vec![Some(0), Some(2), Some(3), None],
            "retained prefix user, last-round slots, then the authored checkpoint"
        );
    }

    #[test]
    fn replacement_history_origins_skip_dropped_mid_history_checkpoints() {
        // A second compaction: the history carries an old checkpoint inside
        // the round range, which the builder drops. The origin map must have
        // no slot for it, so records relocated through the map never land on
        // a removed message.
        let messages = vec![
            msg("user", "Run the suite now."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            checkpoint("first handoff: suite still running"),
            msg("user", "next question"),
            msg("assistant", "done"),
        ];
        let next = crate::compaction::build_compaction_summary_block_text("second handoff", "");
        let replacement = build_replacement_history(&messages, &next, None)
            .expect("a mid-history checkpoint must not break the round");
        assert_eq!(replacement.messages.len(), replacement.origins.len());
        assert_eq!(
            replacement.origins,
            vec![Some(0), Some(1), Some(2), Some(4), Some(5), None],
            "the dropped checkpoint (source index 3) has no slot in the map"
        );
        assert_eq!(
            replacement
                .messages
                .iter()
                .filter(|message| is_compaction_checkpoint_message(message))
                .count(),
            1,
            "only the fresh checkpoint survives"
        );
    }

    #[derive(serde::Deserialize)]
    struct FixtureMatrix {
        schema_version: u32,
        cases: Vec<FixtureCase>,
    }

    #[derive(serde::Deserialize)]
    struct FixtureCase {
        id: String,
        expect: String,
        #[serde(default)]
        anchors: Option<String>,
        original: Vec<Message>,
        replacement: Vec<Message>,
        #[serde(default)]
        last_round_start: Option<usize>,
    }

    #[test]
    fn fixture_matrix_enforces_survival_contract() {
        let matrix: FixtureMatrix =
            serde_json::from_str(include_str!("fixtures/matrix.json")).expect("matrix.json");
        assert_eq!(matrix.schema_version, 1);
        assert!(
            matrix.cases.len() >= 8,
            "fixture matrix must cover last-round, toolless-tail, chat-only, anchor, and receipt cases"
        );
        for case in &matrix.cases {
            if let Some(start) = case.last_round_start {
                assert_eq!(
                    last_round_start(&case.original),
                    start,
                    "{} last_round_start",
                    case.id
                );
            }
            let result = validate_survival_contract(
                &case.original,
                &case.replacement,
                case.anchors.as_deref(),
            );
            match case.expect.as_str() {
                "pass" => {
                    result.unwrap_or_else(|error| panic!("{} should pass: {error}", case.id));
                }
                "fail" => {
                    result.expect_err(&format!("{} should fail closed", case.id));
                }
                other => panic!("{}: unknown expect {other}", case.id),
            }
        }
    }

    #[test]
    fn second_compact_does_not_duplicate_prior_summaries() {
        let first = vec![
            msg("user", "older"),
            msg("user", "Run the suite now."),
            msg("assistant", "Rerunning."),
            tool_use("live", "Bash", json!({"command": "cargo test"})),
            tool_result("live", "ok"),
            checkpoint("first handoff: suite still running"),
        ];
        let next = format!(
            "{COMPACTION_SUMMARY_MARKER}: second handoff with User-pinned anchors (verbatim):\nship 0.9.12"
        );
        let replaced = build_replacement_history(&first, &next, Some("ship 0.9.12"))
            .expect("second compact must keep last round and one receipt")
            .messages;
        let checkpoints = replaced
            .iter()
            .filter(|message| is_compaction_checkpoint_message(message))
            .count();
        assert_eq!(checkpoints, 1, "{replaced:?}");
        assert!(replaced.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "live"
                )
            })
        }));
        require_text_survives(&replaced, "ship 0.9.12", "pinned /anchor text").unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn pinned_anchors_symlink_into_protected_state_is_ignored() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let state = workspace.path().join(".codewhale/state");
        std::fs::create_dir_all(&state).expect("mkdir");
        std::fs::write(state.join("subagents.v1.json"), "ANCHOR_LEDGER_SECRET").expect("write");
        std::os::unix::fs::symlink(
            "state/subagents.v1.json",
            workspace.path().join(".codewhale/anchors.md"),
        )
        .expect("symlink");
        assert!(pinned_anchors_text(Some(workspace.path())).is_none());
    }
}
