use super::{ProviderAdapter, ProviderKind};
use crate::CopilotLlmGateway;
use async_trait::async_trait;
use quorum_application::ports::llm_gateway::{
    GatewayError, LlmGateway, LlmSession, StreamObserver,
};
use quorum_domain::Model;

pub struct CopilotProviderAdapter {
    inner: CopilotLlmGateway,
}

impl CopilotProviderAdapter {
    pub fn new(inner: CopilotLlmGateway) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl ProviderAdapter for CopilotProviderAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Copilot
    }

    /// TODO: Copilot-Cli起動時にモデルをチェックして、
    /// Copilot CLI がサポートしているモデルを出力するようにする。
    /// 現状は、CopilotLlmGatewayがサポートしているモデルを全てサポートしていると仮定する。
    fn supports_model(&self, _model: &Model) -> bool {
        true
    }

    async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
        self.inner.create_session(model).await
    }

    async fn create_session_with_system_prompt(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        self.inner
            .create_session_with_system_prompt(model, system_prompt)
            .await
    }

    async fn create_text_only_session(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        // Copilot adapter overrides this to send `availableTools: []`,
        // disabling CLI built-in tools.
        self.inner
            .create_text_only_session(model, system_prompt)
            .await
    }

    async fn create_passed_tools_only_session(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        // The gateway limits the tool session that `send_with_tools`
        // creates to the passed tools (`availableTools` with `custom:<name>`
        // for each of them — #395).
        self.inner
            .create_passed_tools_only_session(model, system_prompt)
            .await
    }

    async fn create_streaming_session(
        &self,
        model: &Model,
        system_prompt: &str,
        observer: StreamObserver,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        // `CopilotLlmGateway` creates the session with
        // `CopilotSession::new_with_observer`, which forwards each chunk to
        // the observer (#359).
        self.inner
            .create_streaming_session(model, system_prompt, observer)
            .await
    }

    async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
        self.inner.available_models().await
    }
}
