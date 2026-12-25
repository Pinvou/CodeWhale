use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::llm_client::LlmClient;
use crate::llm_client::PreparedStreamCall;
use crate::llm_client::StreamEventBox;
use crate::models::{MessageRequest, MessageResponse};

/// Object-safe model boundary for Engine dependency injection.
///
/// The existing `LlmClient` uses return-position `impl Future`, which is
/// efficient for concrete providers but cannot be placed behind `dyn`. This
/// adapter preserves that provider trait while giving deterministic Engine
/// tests and alternate adapters one injectable boundary.
#[async_trait]
#[allow(dead_code)]
pub trait ModelClient: Send + Sync {
    fn provider_name(&self) -> &str;
    fn model(&self) -> &str;
    /// Concrete route base for billing classification, when this client can
    /// prove one. Provider-neutral injected clients leave it unknown.
    fn billing_base_url(&self) -> Option<&str> {
        None
    }
    fn route_limits(&self) -> Option<codewhale_config::route::RouteLimits> {
        None
    }
    fn effective_max_output_tokens(&self, requested_model: &str) -> u32 {
        let route = self.effective_route_envelope(requested_model, chrono::Utc::now());
        crate::route_budget::effective_max_output_tokens_for_route(
            route.provider,
            &route.model,
            self.route_limits(),
        )
    }
    fn effective_route_envelope(
        &self,
        requested_model: &str,
        dispatched_at: chrono::DateTime<chrono::Utc>,
    ) -> crate::cost_status::EffectiveRouteEnvelope {
        let provider = crate::config::ApiProvider::parse(self.provider_name())
            .unwrap_or(crate::config::ApiProvider::Custom);
        crate::cost_status::EffectiveRouteEnvelope::capture(
            None,
            provider,
            self.provider_name(),
            requested_model,
            self.billing_base_url(),
            dispatched_at,
        )
    }
    async fn create_message(&self, request: MessageRequest) -> Result<MessageResponse>;
    async fn create_message_stream(&self, request: MessageRequest) -> Result<StreamEventBox>;
    async fn create_message_for_operation(
        &self,
        request: MessageRequest,
        _operation_id: uuid::Uuid,
    ) -> Result<MessageResponse> {
        self.create_message(request).await
    }
    async fn create_message_without_response_cache(
        &self,
        request: MessageRequest,
    ) -> Result<MessageResponse> {
        self.create_message(request).await
    }
    async fn create_message_uncached_shared_scheduling(
        &self,
        request: MessageRequest,
    ) -> Result<MessageResponse> {
        self.create_message_without_response_cache(request).await
    }
    async fn create_message_stream_for_operation(
        &self,
        request: MessageRequest,
        _operation_id: uuid::Uuid,
    ) -> Result<StreamEventBox> {
        self.create_message_stream(request).await
    }
    fn prepare_stream_call(&self, request: MessageRequest) -> Result<PreparedStreamCall> {
        Ok(PreparedStreamCall::plain(request))
    }
    async fn create_prepared_message_stream_for_operation(
        &self,
        prepared: PreparedStreamCall,
        operation_id: uuid::Uuid,
    ) -> Result<StreamEventBox> {
        self.create_message_stream_for_operation(prepared.request, operation_id)
            .await
    }
    /// Dispatch a prepared call that will remain available for transport retry.
    async fn dispatch_prepared_message_stream(
        &self,
        prepared: &PreparedStreamCall,
        operation_id: uuid::Uuid,
    ) -> Result<StreamEventBox> {
        self.create_prepared_message_stream_for_operation(prepared.clone(), operation_id)
            .await
    }

    /// Conservative caller-request identity, including local metadata. Clients
    /// that send idempotency headers must override it with normalized outbound
    /// facts so harmless caller-local changes do not split transport retries.
    fn stream_operation_identity(&self, request: &MessageRequest) -> Result<String> {
        crate::llm_client::caller_stream_operation_identity(
            self.provider_name(),
            self.billing_base_url(),
            request,
        )
    }
    async fn health_check(&self) -> Result<bool>;
}

pub type SharedModelClient = Arc<dyn ModelClient>;

/// Every existing provider client automatically satisfies the injectable
/// boundary. This keeps provider-specific HTTP/routing code behind
/// `LlmClient` while the Engine owns only the object-safe contract.
#[async_trait]
impl<T> ModelClient for T
where
    T: LlmClient + Send + Sync,
{
    fn provider_name(&self) -> &str {
        LlmClient::provider_name(self)
    }

    fn model(&self) -> &str {
        LlmClient::model(self)
    }

    fn billing_base_url(&self) -> Option<&str> {
        LlmClient::billing_base_url(self)
    }

    fn route_limits(&self) -> Option<codewhale_config::route::RouteLimits> {
        LlmClient::route_limits(self)
    }

    fn effective_max_output_tokens(&self, requested_model: &str) -> u32 {
        LlmClient::effective_max_output_tokens(self, requested_model)
    }

    fn effective_route_envelope(
        &self,
        requested_model: &str,
        dispatched_at: chrono::DateTime<chrono::Utc>,
    ) -> crate::cost_status::EffectiveRouteEnvelope {
        LlmClient::effective_route_envelope(self, requested_model, dispatched_at)
    }

    async fn create_message(&self, request: MessageRequest) -> Result<MessageResponse> {
        LlmClient::create_message(self, request).await
    }

    async fn create_message_stream(&self, request: MessageRequest) -> Result<StreamEventBox> {
        LlmClient::create_message_stream(self, request).await
    }

    async fn health_check(&self) -> Result<bool> {
        LlmClient::health_check(self).await
    }

    async fn create_message_for_operation(
        &self,
        request: MessageRequest,
        operation_id: uuid::Uuid,
    ) -> Result<MessageResponse> {
        LlmClient::create_message_for_operation(self, request, operation_id).await
    }

    async fn create_message_without_response_cache(
        &self,
        request: MessageRequest,
    ) -> Result<MessageResponse> {
        LlmClient::create_message_without_response_cache(self, request).await
    }

    async fn create_message_uncached_shared_scheduling(
        &self,
        request: MessageRequest,
    ) -> Result<MessageResponse> {
        LlmClient::create_message_uncached_shared_scheduling(self, request).await
    }

    async fn create_message_stream_for_operation(
        &self,
        request: MessageRequest,
        operation_id: uuid::Uuid,
    ) -> Result<StreamEventBox> {
        LlmClient::create_message_stream_for_operation(self, request, operation_id).await
    }

    fn stream_operation_identity(&self, request: &MessageRequest) -> Result<String> {
        LlmClient::stream_operation_identity(self, request)
    }
    fn prepare_stream_call(&self, request: MessageRequest) -> Result<PreparedStreamCall> {
        LlmClient::prepare_stream_call(self, request)
    }
    async fn create_prepared_message_stream_for_operation(
        &self,
        prepared: PreparedStreamCall,
        operation_id: uuid::Uuid,
    ) -> Result<StreamEventBox> {
        LlmClient::create_prepared_message_stream_for_operation(self, prepared, operation_id).await
    }
    async fn dispatch_prepared_message_stream(
        &self,
        prepared: &PreparedStreamCall,
        operation_id: uuid::Uuid,
    ) -> Result<StreamEventBox> {
        LlmClient::dispatch_prepared_message_stream(self, prepared, operation_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_client_is_object_safe() {
        fn accepts_dyn(_: Option<SharedModelClient>) {}
        accepts_dyn(None);
    }
}
