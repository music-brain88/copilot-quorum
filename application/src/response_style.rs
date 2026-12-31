//! Response style gateway (#353).
//!
//! [`ResponseStyleGateway`] wraps an [`LlmGateway`] and appends the user's
//! `response.style` instruction
//! ([`ResponseStylePromptTemplate`]) to the system prompt of every session
//! it creates, so the instruction reaches review, synthesis, planning and
//! every other session without each prompt template having to add it.
//!
//! The style is read from the shared [`QuorumConfig`] each time a session is
//! created, so a Lua `quorum.config.set("response.style", ...)` takes effect
//! from the next session on. When the style is empty, every call passes
//! through unchanged.

use crate::config::QuorumConfig;
use crate::ports::llm_gateway::{GatewayError, LlmGateway, LlmSession, StreamObserver};
use async_trait::async_trait;
use quorum_domain::Model;
use quorum_domain::prompt::ResponseStylePromptTemplate;
use std::sync::{Arc, Mutex, PoisonError};

/// [`LlmGateway`] decorator that appends `response.style` to system prompts.
///
/// Every [`LlmGateway`] method — including those with a default
/// implementation — is forwarded explicitly to the inner gateway, so an
/// override in the inner gateway (e.g. Copilot's text-only and streaming
/// sessions) is never replaced by the trait's default.
pub struct ResponseStyleGateway {
    inner: Arc<dyn LlmGateway>,
    config: Arc<Mutex<QuorumConfig>>,
}

impl ResponseStyleGateway {
    /// Wrap `inner`, reading `response.style` from `config` at session creation.
    pub fn new(inner: Arc<dyn LlmGateway>, config: Arc<Mutex<QuorumConfig>>) -> Self {
        Self { inner, config }
    }

    /// The current `response.style`, or `None` when it is empty.
    ///
    /// The config lock is released before returning: callers `await` the
    /// inner gateway afterwards and must not hold the lock across it.
    fn current_style(&self) -> Option<String> {
        let config = self.config.lock().unwrap_or_else(PoisonError::into_inner);
        config.response_style().map(str::to_string)
    }

    /// `system_prompt` with the style instruction appended, or `None` when
    /// there is no style (use `system_prompt` unchanged).
    fn styled(&self, system_prompt: &str) -> Option<String> {
        self.current_style()
            .map(|style| ResponseStylePromptTemplate::append_to(system_prompt, &style))
    }
}

#[async_trait]
impl LlmGateway for ResponseStyleGateway {
    /// Without a style, creates a session with no system prompt, as before.
    /// With a style, the instruction alone becomes the system prompt via
    /// [`LlmGateway::create_session_with_system_prompt`] — the providers give
    /// both methods the same tools and system-message mode.
    async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
        match self.current_style() {
            Some(style) => {
                let instruction = ResponseStylePromptTemplate::instruction(&style);
                self.inner
                    .create_session_with_system_prompt(model, &instruction)
                    .await
            }
            None => self.inner.create_session(model).await,
        }
    }

    async fn create_session_with_system_prompt(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        let styled = self.styled(system_prompt);
        self.inner
            .create_session_with_system_prompt(model, styled.as_deref().unwrap_or(system_prompt))
            .await
    }

    async fn create_text_only_session(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        let styled = self.styled(system_prompt);
        self.inner
            .create_text_only_session(model, styled.as_deref().unwrap_or(system_prompt))
            .await
    }

    async fn create_passed_tools_only_session(
        &self,
        model: &Model,
        system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        let styled = self.styled(system_prompt);
        self.inner
            .create_passed_tools_only_session(model, styled.as_deref().unwrap_or(system_prompt))
            .await
    }

    async fn create_streaming_session(
        &self,
        model: &Model,
        system_prompt: &str,
        observer: StreamObserver,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        let styled = self.styled(system_prompt);
        self.inner
            .create_streaming_session(model, styled.as_deref().unwrap_or(system_prompt), observer)
            .await
    }

    async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
        self.inner.available_models().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::config_accessor::{ConfigAccessorPort, ConfigValue};

    const STYLE: &str = "日本語で、くだけた口調で答える";
    const SYSTEM: &str = "You are a reviewer.\nVERDICT: APPROVE\nor\nVERDICT: REJECT";

    /// Which inner-gateway method received the call.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Call {
        Plain,
        WithSystemPrompt,
        TextOnly,
        PassedToolsOnly,
        Streaming,
    }

    struct DummySession(Model);

    #[async_trait]
    impl LlmSession for DummySession {
        fn model(&self) -> &Model {
            &self.0
        }

        async fn send(&self, _content: &str) -> Result<String, GatewayError> {
            Ok(String::new())
        }
    }

    /// Records every call with the system prompt it received. Overrides all
    /// trait methods, so a call that fell back to a default implementation
    /// would show up under the wrong [`Call`].
    #[derive(Default)]
    struct RecordingGateway {
        calls: Mutex<Vec<(Call, Option<String>)>>,
    }

    impl RecordingGateway {
        fn record(&self, call: Call, prompt: Option<&str>) -> Box<dyn LlmSession> {
            self.calls
                .lock()
                .unwrap()
                .push((call, prompt.map(str::to_string)));
            Box::new(DummySession(Model::default()))
        }

        fn calls(&self) -> Vec<(Call, Option<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmGateway for RecordingGateway {
        async fn create_session(
            &self,
            _model: &Model,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::Plain, None))
        }

        async fn create_session_with_system_prompt(
            &self,
            _model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::WithSystemPrompt, Some(system_prompt)))
        }

        async fn create_text_only_session(
            &self,
            _model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::TextOnly, Some(system_prompt)))
        }

        async fn create_passed_tools_only_session(
            &self,
            _model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::PassedToolsOnly, Some(system_prompt)))
        }

        async fn create_streaming_session(
            &self,
            _model: &Model,
            system_prompt: &str,
            observer: StreamObserver,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            observer("chunk");
            Ok(self.record(Call::Streaming, Some(system_prompt)))
        }

        async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
            Ok(vec![Model::ClaudeSonnet45])
        }
    }

    fn setup(
        style: Option<&str>,
    ) -> (
        ResponseStyleGateway,
        Arc<RecordingGateway>,
        Arc<Mutex<QuorumConfig>>,
    ) {
        let inner = Arc::new(RecordingGateway::default());
        let config = Arc::new(Mutex::new(QuorumConfig::default()));
        if let Some(style) = style {
            set_style(&config, style);
        }
        let gateway = ResponseStyleGateway::new(inner.clone(), Arc::clone(&config));
        (gateway, inner, config)
    }

    fn set_style(config: &Arc<Mutex<QuorumConfig>>, style: &str) {
        config
            .lock()
            .unwrap()
            .config_set("response.style", ConfigValue::String(style.to_string()))
            .unwrap();
    }

    fn noop_observer() -> StreamObserver {
        Arc::new(|_: &str| {})
    }

    /// Create one session through each of the five session methods.
    async fn create_all(gateway: &ResponseStyleGateway) {
        let model = Model::default();
        gateway.create_session(&model).await.unwrap();
        gateway
            .create_session_with_system_prompt(&model, SYSTEM)
            .await
            .unwrap();
        gateway
            .create_text_only_session(&model, SYSTEM)
            .await
            .unwrap();
        gateway
            .create_passed_tools_only_session(&model, SYSTEM)
            .await
            .unwrap();
        gateway
            .create_streaming_session(&model, SYSTEM, noop_observer())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn empty_style_leaves_every_system_prompt_unchanged() {
        let (gateway, inner, _config) = setup(None);
        create_all(&gateway).await;
        assert_eq!(
            inner.calls(),
            vec![
                (Call::Plain, None),
                (Call::WithSystemPrompt, Some(SYSTEM.to_string())),
                (Call::TextOnly, Some(SYSTEM.to_string())),
                (Call::PassedToolsOnly, Some(SYSTEM.to_string())),
                (Call::Streaming, Some(SYSTEM.to_string())),
            ]
        );
    }

    #[tokio::test]
    async fn blank_style_leaves_every_system_prompt_unchanged() {
        let (gateway, inner, _config) = setup(Some("   \n "));
        create_all(&gateway).await;
        assert_eq!(
            inner.calls(),
            vec![
                (Call::Plain, None),
                (Call::WithSystemPrompt, Some(SYSTEM.to_string())),
                (Call::TextOnly, Some(SYSTEM.to_string())),
                (Call::PassedToolsOnly, Some(SYSTEM.to_string())),
                (Call::Streaming, Some(SYSTEM.to_string())),
            ]
        );
    }

    #[tokio::test]
    async fn style_is_appended_to_the_end_of_every_system_prompt() {
        let (gateway, inner, _config) = setup(Some(STYLE));
        create_all(&gateway).await;

        let instruction = ResponseStylePromptTemplate::instruction(STYLE);
        let styled = ResponseStylePromptTemplate::append_to(SYSTEM, STYLE);
        assert!(styled.starts_with(SYSTEM));
        assert!(styled.ends_with(&instruction));
        assert_eq!(
            inner.calls(),
            vec![
                // No system prompt of its own: the instruction alone
                (Call::WithSystemPrompt, Some(instruction.clone())),
                (Call::WithSystemPrompt, Some(styled.clone())),
                (Call::TextOnly, Some(styled.clone())),
                (Call::PassedToolsOnly, Some(styled.clone())),
                (Call::Streaming, Some(styled)),
            ]
        );
    }

    #[tokio::test]
    async fn changing_the_style_affects_the_next_session() {
        let (gateway, inner, config) = setup(Some(STYLE));
        let model = Model::default();

        gateway
            .create_text_only_session(&model, SYSTEM)
            .await
            .unwrap();
        set_style(&config, "English, formal");
        gateway
            .create_text_only_session(&model, SYSTEM)
            .await
            .unwrap();
        set_style(&config, "");
        gateway
            .create_text_only_session(&model, SYSTEM)
            .await
            .unwrap();

        assert_eq!(
            inner.calls(),
            vec![
                (
                    Call::TextOnly,
                    Some(ResponseStylePromptTemplate::append_to(SYSTEM, STYLE))
                ),
                (
                    Call::TextOnly,
                    Some(ResponseStylePromptTemplate::append_to(
                        SYSTEM,
                        "English, formal"
                    ))
                ),
                (Call::TextOnly, Some(SYSTEM.to_string())),
            ]
        );
    }

    #[tokio::test]
    async fn config_lock_is_free_while_the_session_is_created() {
        // A gateway that locks the config while creating a session: it would
        // deadlock if the decorator still held the lock.
        struct LockingGateway(Arc<Mutex<QuorumConfig>>);

        #[async_trait]
        impl LlmGateway for LockingGateway {
            async fn create_session(
                &self,
                model: &Model,
            ) -> Result<Box<dyn LlmSession>, GatewayError> {
                let _guard = self.0.try_lock().expect("config lock must be free");
                Ok(Box::new(DummySession(model.clone())))
            }

            async fn create_session_with_system_prompt(
                &self,
                model: &Model,
                _system_prompt: &str,
            ) -> Result<Box<dyn LlmSession>, GatewayError> {
                self.create_session(model).await
            }

            async fn create_text_only_session(
                &self,
                model: &Model,
                system_prompt: &str,
            ) -> Result<Box<dyn LlmSession>, GatewayError> {
                self.create_session_with_system_prompt(model, system_prompt)
                    .await
            }

            async fn create_passed_tools_only_session(
                &self,
                model: &Model,
                system_prompt: &str,
            ) -> Result<Box<dyn LlmSession>, GatewayError> {
                self.create_session_with_system_prompt(model, system_prompt)
                    .await
            }

            async fn create_streaming_session(
                &self,
                model: &Model,
                system_prompt: &str,
                _observer: StreamObserver,
            ) -> Result<Box<dyn LlmSession>, GatewayError> {
                self.create_session_with_system_prompt(model, system_prompt)
                    .await
            }

            async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
                Ok(vec![])
            }
        }

        let config = Arc::new(Mutex::new(QuorumConfig::default()));
        set_style(&config, STYLE);
        let gateway = ResponseStyleGateway::new(
            Arc::new(LockingGateway(Arc::clone(&config))),
            Arc::clone(&config),
        );
        gateway
            .create_session_with_system_prompt(&Model::default(), SYSTEM)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn streaming_observer_reaches_the_inner_gateway() {
        let (gateway, _inner, _config) = setup(Some(STYLE));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&seen);
        let observer: StreamObserver = Arc::new(move |chunk: &str| {
            sink.lock().unwrap().push(chunk.to_string());
        });
        gateway
            .create_streaming_session(&Model::default(), SYSTEM, observer)
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["chunk".to_string()]);
    }

    #[tokio::test]
    async fn available_models_is_forwarded() {
        let (gateway, _inner, _config) = setup(Some(STYLE));
        assert_eq!(
            gateway.available_models().await.unwrap(),
            vec![Model::ClaudeSonnet45]
        );
    }
}
