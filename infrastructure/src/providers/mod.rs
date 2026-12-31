pub mod copilot_adapter;
pub mod routing;

#[cfg(feature = "bedrock")]
pub mod bedrock;

use async_trait::async_trait;
use quorum_application::ports::llm_gateway::{GatewayError, LlmSession, StreamObserver};
use quorum_domain::Model;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProviderKind {
    #[default]
    Copilot,
    Anthropic,
    OpenAi,
    Bedrock,
    Azure,
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn supports_model(&self, model: &Model) -> bool;
    async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError>;
    async fn create_session_with_system_prompt(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError>;
    async fn create_text_only_session(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError>;
    /// Create a session in which the provider's built-in tools cannot be
    /// used; that is the contract every provider keeps. That `send` has no
    /// tools and that `send_with_tools` uses only the tools passed to that
    /// call is the Copilot adapter's behavior: a normal Bedrock session
    /// carries the tools of an earlier `send_with_tools` over to later `send`
    /// calls and to `send_with_tools` calls with no tools (`bedrock/session.rs`). [`RoutingGateway`](routing::RoutingGateway) passes
    /// [`LlmGateway::create_passed_tools_only_session`](quorum_application::ports::llm_gateway::LlmGateway::create_passed_tools_only_session)
    /// here. No default implementation (#359, #388).
    async fn create_passed_tools_only_session(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError>;
    /// Create a session whose text chunks are passed to `observer` as they
    /// arrive. [`RoutingGateway`](routing::RoutingGateway) passes
    /// [`LlmGateway::create_streaming_session`](quorum_application::ports::llm_gateway::LlmGateway::create_streaming_session)
    /// here with the observer. No default implementation, so a new provider
    /// has to decide what to do with the observer (#359).
    async fn create_streaming_session(
        &self,
        model: &Model,
        system_prompt: &str,
        observer: StreamObserver,
    ) -> Result<Box<dyn LlmSession>, GatewayError>;
    async fn available_models(&self) -> Result<Vec<Model>, GatewayError>;
}
