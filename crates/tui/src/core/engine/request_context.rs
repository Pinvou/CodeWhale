//! Host reference data for a single primary model request.

use std::fmt;
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;

use crate::models::{ContentBlock, Message, Role};
use crate::runtime_handoff::conversational_user_turn_indices;

/// A host can attach current reference text to the outbound request without
/// adding it to conversation history, compaction input, or a system prompt.
pub struct PrimaryRequestContext {
    pub(super) text: String,
    is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    revoked: Pin<Box<dyn Future<Output = ()> + Send>>,
    pub(super) request_admission: Option<crate::config::ModelRequestAdmission>,
}

impl PrimaryRequestContext {
    /// Create a request-scoped contribution with a final admission check and
    /// a revocation signal that remains live throughout transport retries.
    pub fn new(
        text: String,
        is_current: impl Fn() -> bool + Send + Sync + 'static,
        revoked: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            text,
            is_current: Arc::new(is_current),
            revoked: Box::pin(revoked),
            request_admission: None,
        }
    }

    /// Carry admission with the prepared call through every connection,
    /// transport retry, and stream reopen that reuses its body.
    #[must_use]
    pub fn with_request_admission(
        mut self,
        admission: crate::config::ModelRequestAdmission,
    ) -> Self {
        self.request_admission = Some(admission);
        self
    }

    pub(super) fn take_reference(&mut self) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: std::mem::take(&mut self.text),
                cache_control: None,
            }],
        }
    }

    pub(super) fn is_current(&self) -> bool {
        (self.is_current)()
    }
}

/// A host reference for each request with eligible input, independent of
/// the reference scoped to conversational user turns.
#[derive(Clone)]
pub struct PrimaryRequestInputContext(Arc<dyn Fn() -> Option<PrimaryRequestContext> + Send + Sync>);

impl PrimaryRequestInputContext {
    pub fn new(
        context: impl Fn() -> Option<PrimaryRequestContext> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(context))
    }

    pub(super) fn current(&self) -> Option<PrimaryRequestContext> {
        (self.0)()
    }
}

impl fmt::Debug for PrimaryRequestInputContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PrimaryRequestInputContext")
    }
}

/// Carry each protected reference's admission through transport. If the
/// payload also has an unguarded reference, keep checking its host callback.
pub(super) fn request_admission(
    conversation: Option<&PrimaryRequestContext>,
    input: Option<&PrimaryRequestContext>,
    history: Option<&crate::config::ModelRequestAdmission>,
) -> Option<crate::config::ModelRequestAdmission> {
    let contexts = [input, conversation];
    if history.is_none()
        && !contexts
            .into_iter()
            .flatten()
            .any(|context| context.request_admission.is_some())
    {
        return None;
    }
    contexts
        .into_iter()
        .flatten()
        .map(|context| {
            context.request_admission.clone().unwrap_or_else(|| {
                let check = context.is_current.clone();
                crate::config::ModelRequestAdmission::new(
                    move || check(),
                    tokio_util::sync::CancellationToken::new(),
                )
            })
        })
        .chain(history.cloned())
        .reduce(|admission, next| admission.and(next))
}

pub(super) fn admissions_are_current(
    conversation: Option<&PrimaryRequestContext>,
    input: Option<&PrimaryRequestContext>,
    history: Option<&crate::config::ModelRequestAdmission>,
) -> bool {
    [conversation, input]
        .into_iter()
        .flatten()
        .all(PrimaryRequestContext::is_current)
        && history.is_none_or(crate::config::ModelRequestAdmission::check)
}

pub(super) async fn any_revoked(
    conversation: &mut Option<PrimaryRequestContext>,
    input: &mut Option<PrimaryRequestContext>,
    history: Option<&crate::config::ModelRequestAdmission>,
) {
    async fn revoked(context: &mut Option<PrimaryRequestContext>) {
        match context {
            Some(context) => context.revoked.as_mut().await,
            None => pending().await,
        }
    }

    tokio::select! {
        () = revoked(conversation) => {},
        () = revoked(input) => {},
        () = async {
            match history {
                Some(admission) => admission.revoked().await,
                None => pending().await,
            }
        } => {},
    }
}

/// Attach reference blocks before the selected prompt, keeping the original
/// message role and the assistant tool-use/user tool-result adjacency intact.
pub(super) fn prepend_reference(messages: &mut [Message], reference: Message) -> bool {
    if let Some(index) = user_prompt_index(messages) {
        messages[index].content.splice(..0, reference.content);
        true
    } else {
        false
    }
}

pub(super) fn user_prompt_index(messages: &[Message]) -> Option<usize> {
    conversational_user_turn_indices(messages).next_back()
}

/// Find input for either an attended or a host-initiated turn. Leave tool
/// results next to their tool calls, with their original message roles.
pub(super) fn input_index(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(|message| {
        message.role == Role::User
            && !message.content.is_empty()
            && !message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { .. }
                        | ContentBlock::ToolSearchToolResult { .. }
                        | ContentBlock::CodeExecutionToolResult { .. }
                )
            })
            && !matches!(message.content.as_slice(), [ContentBlock::Text { text, .. }]
                if crate::prefix_cache::is_context_update_message(text))
    })
}

pub(super) fn prepend_input_reference(messages: &mut [Message], reference: Message) -> bool {
    let Some(index) = input_index(messages) else {
        return false;
    };
    messages[index].content.splice(..0, reference.content);
    true
}
