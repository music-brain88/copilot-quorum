//! Run Review use case (#300, RFC Discussion #304 D2)
//!
//! Headless multi-model Quorum review of a diff/PR: reuses
//! `run_agent::review::query_model_for_review` for the per-model vote phase,
//! and the `RunQuorumUseCase::phase_synthesis` pattern (moderator synthesizes
//! votes + feedback into one review) for the synthesis phase. Read-only: no
//! tool use, no HiL.
//!
//! Votes (#340): each reviewer gets `ReviewPromptTemplate::review_system` and
//! must end with a `VERDICT: APPROVE` / `VERDICT: REJECT` line, read by
//! [`parse_review_verdict`]. A response without a readable verdict line is
//! recorded as a `no_verdict` vote — not a rejection, and not cast — so it
//! counts against the quorum floor like a model that could not be queried.
//! (The agent's plan/action review reads the same verdict line but counts an
//! unreadable response as a rejection, since it guards high-risk tools — #358.)
//!
//! Quorum floor (#339): the outcome only counts when enough of the
//! configured `models.review` cast a vote ([`ReviewQuorum`], config key
//! `review.quorum`). Below the floor the review is reported as
//! `quorum_met = false` — neither approved nor rejected — and the moderator
//! is not queried.

use super::run_agent::review::query_model_for_review;
use crate::ports::agent_progress::AgentProgressNotifier;
use crate::ports::event_publisher::{AppEvent, EventPublisher, NoEventPublisher};
use crate::ports::llm_gateway::{GatewayError, LlmGateway};
use quorum_domain::quorum::{
    QuorumResultPayload, QuorumTopic, ReviewQuorum, ReviewVerdict, Vote, VoteResult,
    parse_review_verdict,
};
use quorum_domain::{Model, ModelConfig, ReviewPromptTemplate, SynthesisResult};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Errors that can occur during a headless review
#[derive(Error, Debug)]
pub enum RunReviewError {
    #[error("No review models configured")]
    NoModels,
    #[error("Gateway error: {0}")]
    GatewayError(#[from] GatewayError),
    #[error("Cancelled")]
    Cancelled,
}

/// Input for the RunReview use case
#[derive(Debug, Clone)]
pub struct RunReviewInput {
    /// The review material — diff, with optional PR context / focus already
    /// embedded (see [`ReviewPromptTemplate::build_material`]).
    pub material: String,
    /// Model configuration (`review` votes, `moderator` synthesizes)
    pub models: ModelConfig,
    /// How many of `models.review` must cast a vote (`review.quorum`, #339)
    pub quorum: ReviewQuorum,
}

impl RunReviewInput {
    pub fn new(material: impl Into<String>, models: ModelConfig) -> Self {
        Self {
            material: material.into(),
            models,
            quorum: ReviewQuorum::default(),
        }
    }

    pub fn with_quorum(mut self, quorum: ReviewQuorum) -> Self {
        self.quorum = quorum;
        self
    }
}

/// Output of a completed review
///
/// `approved` is only ever `true` when `quorum_met` is `true`, and
/// `synthesis` is present exactly when `quorum_met` is `true`.
#[derive(Debug, Clone)]
pub struct RunReviewOutput {
    /// Whether the quorum approved (quorum met and majority of cast votes approve)
    pub approved: bool,
    /// Whether enough configured review models cast a vote (#339)
    pub quorum_met: bool,
    /// All individual votes (including model_error / no_verdict)
    pub votes: Vec<Vote>,
    /// The moderator's synthesized review (`None` when the quorum was not met)
    pub synthesis: Option<SynthesisResult>,
}

/// Use case for running a headless PR/diff review
#[derive(Clone)]
pub struct RunReviewUseCase {
    gateway: Arc<dyn LlmGateway>,
    event_publisher: Arc<dyn EventPublisher>,
    cancellation_token: Option<CancellationToken>,
}

impl RunReviewUseCase {
    pub fn new(gateway: Arc<dyn LlmGateway>) -> Self {
        Self {
            gateway,
            event_publisher: Arc::new(NoEventPublisher),
            cancellation_token: None,
        }
    }

    pub fn with_event_publisher(mut self, publisher: Arc<dyn EventPublisher>) -> Self {
        self.event_publisher = publisher;
        self
    }

    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = Some(token);
        self
    }

    pub async fn execute(
        &self,
        input: RunReviewInput,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<RunReviewOutput, RunReviewError> {
        // A model listed twice in `models.review` is one reviewer, not two:
        // query it once and count it once toward the quorum floor (#339),
        // so `[a, a, b]` cannot reach a decision on `a`'s votes alone.
        let mut models: Vec<Model> = Vec::with_capacity(input.models.review.len());
        for model in &input.models.review {
            if !models.contains(model) {
                models.push(model.clone());
            }
        }
        if models.is_empty() {
            return Err(RunReviewError::NoModels);
        }
        if models.len() < input.models.review.len() {
            warn!(
                "models.review lists duplicate models; each distinct model is queried and counted once ({} of {})",
                models.len(),
                input.models.review.len()
            );
        }

        progress.on_quorum_start("pr_review", models.len());

        let system_prompt = ReviewPromptTemplate::review_system();
        let prompt = ReviewPromptTemplate::review_prompt(&input.material);

        let mut join_set = JoinSet::new();
        // Task id -> model, so a task that dies (panic) still leaves a
        // `model_error` vote for its model: `votes` then always holds exactly
        // one vote per distinct configured model (#339).
        let mut task_models: HashMap<tokio::task::Id, Model> = HashMap::new();
        for model in &models {
            let gateway = Arc::clone(&self.gateway);
            let task_model = model.clone();
            let prompt = prompt.clone();

            let handle = join_set.spawn(async move {
                let result =
                    query_model_for_review(gateway.as_ref(), &task_model, system_prompt, &prompt)
                        .await;
                (task_model, result)
            });
            task_models.insert(handle.id(), model.clone());
        }

        let mut votes = Vec::new();

        loop {
            let result = if let Some(ref token) = self.cancellation_token {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        join_set.abort_all();
                        return Err(RunReviewError::Cancelled);
                    }
                    result = join_set.join_next() => result,
                }
            } else {
                join_set.join_next().await
            };

            let Some(result) = result else {
                break;
            };

            match result {
                Ok((model, Ok(response))) => {
                    // A no-verdict response reports `approved = false` to the
                    // progress notifier, like a model error: the notifier
                    // only knows approved / not approved, and the final
                    // `on_quorum_complete_with_votes` carries the verdict.
                    let (vote, approved) = match parse_review_verdict(&response) {
                        ReviewVerdict::Approve => {
                            (Vote::approve(model.to_string(), response), true)
                        }
                        ReviewVerdict::Reject => (Vote::reject(model.to_string(), response), false),
                        ReviewVerdict::NoVerdict => {
                            warn!(
                                "Model {} answered without a verdict line; its vote is not counted",
                                model
                            );
                            (Vote::no_verdict(model.to_string(), response), false)
                        }
                    };
                    progress.on_quorum_model_complete(&model, approved);
                    votes.push(vote);
                }
                Ok((model, Err(e))) => {
                    warn!("Model {} failed to review: {}", model, e);
                    progress.on_quorum_model_complete(&model, false);
                    votes.push(Vote::model_error(model.to_string(), e.to_string()));
                }
                Err(e) => {
                    warn!("Task join error: {}", e);
                    if let Some(model) = task_models.get(&e.id()) {
                        progress.on_quorum_model_complete(model, false);
                        votes.push(Vote::model_error(
                            model.to_string(),
                            format!("review task failed: {}", e),
                        ));
                    }
                }
            }
        }

        // Quorum floor (#339): count cast votes against the *configured*
        // (distinct) model count, not against the votes that came back — a
        // model that errored out (or whose task died), or that answered
        // without a verdict line (#340), must not shrink the denominator.
        let cast = votes.iter().filter(|v| v.is_cast()).count();
        let quorum_met = input.quorum.is_met(cast, models.len());

        let vote_result = VoteResult::from_votes(votes);
        let approved = quorum_met && vote_result.passed;

        progress.on_quorum_complete_with_votes(
            "pr_review",
            approved,
            &vote_result.votes,
            vote_result.aggregated_feedback.as_deref(),
        );

        if !quorum_met {
            warn!(
                "Review quorum not met: {} of {} review models cast a vote (required: {}, review.quorum = {})",
                cast,
                models.len(),
                input.quorum.required_votes(models.len()),
                input.quorum
            );
            self.event_publisher
                .publish(AppEvent::QuorumResult(Box::new(
                    QuorumResultPayload::new(QuorumTopic::PrReview, None, &vote_result)
                        .with_quorum_met(false),
                )));
            return Ok(RunReviewOutput {
                approved: false,
                quorum_met: false,
                votes: vote_result.votes,
                synthesis: None,
            });
        }

        // Synthesis phase: moderator combines material + votes into one review.
        let moderator = input.models.moderator.clone();
        let synthesis_prompt =
            ReviewPromptTemplate::synthesis_prompt(&input.material, &vote_result.votes);
        let session = self
            .gateway
            .create_text_only_session(&moderator, ReviewPromptTemplate::synthesis_system())
            .await?;
        let synthesis_content = session.send(&synthesis_prompt).await?;
        let synthesis = SynthesisResult::new(moderator.to_string(), synthesis_content);

        self.event_publisher
            .publish(AppEvent::QuorumResult(Box::new(
                QuorumResultPayload::new(QuorumTopic::PrReview, None, &vote_result)
                    .with_synthesis(synthesis.clone())
                    .with_quorum_met(true),
            )));

        Ok(RunReviewOutput {
            approved,
            quorum_met: true,
            votes: vote_result.votes,
            synthesis: Some(synthesis),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::event_publisher::AppEvent;
    use crate::ports::llm_gateway::{LlmSession, StreamObserver};
    use async_trait::async_trait;
    use quorum_domain::Model;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct ScriptedSession {
        model: Model,
        response: String,
    }

    #[async_trait]
    impl LlmSession for ScriptedSession {
        fn model(&self) -> &Model {
            &self.model
        }

        async fn send(&self, _content: &str) -> Result<String, GatewayError> {
            Ok(self.response.clone())
        }
    }

    struct ScriptedGateway {
        // Sessions returned in order, keyed by call index across the whole test.
        sessions: Mutex<VecDeque<Box<dyn LlmSession>>>,
        // Models whose session creation always fails (without consuming a
        // queued session), to simulate an unreachable / unknown model.
        failing: Vec<Model>,
        // Models whose session creation panics, so the review task dies and
        // `join_next` yields a `JoinError` instead of a result.
        panicking: Vec<Model>,
        // (model, system prompt) of every session created with one, in order.
        system_prompts: Mutex<Vec<(Model, String)>>,
    }

    impl ScriptedGateway {
        fn new(sessions: Vec<Box<dyn LlmSession>>) -> Self {
            Self {
                sessions: Mutex::new(VecDeque::from(sessions)),
                failing: Vec::new(),
                panicking: Vec::new(),
                system_prompts: Mutex::new(Vec::new()),
            }
        }

        fn with_panicking(mut self, panicking: Vec<Model>) -> Self {
            self.panicking = panicking;
            self
        }

        fn with_failing(mut self, failing: Vec<Model>) -> Self {
            self.failing = failing;
            self
        }

        fn remaining_sessions(&self) -> usize {
            self.sessions.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl LlmGateway for ScriptedGateway {
        async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
            if self.panicking.contains(model) {
                panic!("scripted panic for {}", model);
            }
            if self.failing.contains(model) {
                return Err(GatewayError::Other(format!("model unavailable: {}", model)));
            }
            self.sessions
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| GatewayError::Other("no more sessions".to_string()))
        }

        async fn create_session_with_system_prompt(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.system_prompts
                .lock()
                .unwrap()
                .push((model.clone(), system_prompt.to_string()));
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
            Ok(vec![Model::default()])
        }
    }

    fn model_config(review: Vec<Model>, moderator: Model) -> ModelConfig {
        ModelConfig::default()
            .with_review(review)
            .with_moderator(moderator)
    }

    #[tokio::test]
    async fn test_execute_approves_on_majority() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            Box::new(ScriptedSession {
                model: Model::ClaudeSonnet45,
                response: "Looks safe.\n\nVERDICT: APPROVE".into(),
            }),
            Box::new(ScriptedSession {
                model: Model::Gpt53Codex,
                response: "LGTM.\n\nVERDICT: APPROVE".into(),
            }),
            // Moderator synthesis session
            Box::new(ScriptedSession {
                model: Model::ClaudeSonnet45,
                response: "Both reviewers approved. Merge it.".into(),
            }),
        ]));
        let use_case = RunReviewUseCase::new(gateway);
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(output.approved);
        assert!(output.quorum_met);
        assert_eq!(output.votes.len(), 2);
        assert_eq!(
            output.synthesis.as_ref().unwrap().conclusion,
            "Both reviewers approved. Merge it."
        );
    }

    #[tokio::test]
    async fn test_execute_rejects_on_majority_reject() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            Box::new(ScriptedSession {
                model: Model::ClaudeSonnet45,
                response: "Missing tests.\n\nVERDICT: REJECT".into(),
            }),
            Box::new(ScriptedSession {
                model: Model::Gpt53Codex,
                response: "Security issue.\n\nVERDICT: REJECT".into(),
            }),
            Box::new(ScriptedSession {
                model: Model::ClaudeSonnet45,
                response: "Both reviewers rejected. Needs work.".into(),
            }),
        ]));
        let use_case = RunReviewUseCase::new(gateway);
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.approved);
        assert!(output.quorum_met);
        assert_eq!(output.votes.iter().filter(|v| v.is_reject()).count(), 2);
    }

    #[tokio::test]
    async fn test_execute_no_models_configured() {
        let gateway = Arc::new(ScriptedGateway::new(vec![]));
        let use_case = RunReviewUseCase::new(gateway);
        let input = RunReviewInput::new("diff --git a b", model_config(vec![], Model::default()));

        let err = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap_err();
        assert!(matches!(err, RunReviewError::NoModels));
    }

    #[tokio::test]
    async fn test_execute_all_models_fail_is_quorum_not_met() {
        // No sessions queued at all → every review query fails with a gateway
        // error. Zero cast votes never meet the quorum (#339): the review
        // still returns its votes instead of failing outright.
        let gateway = Arc::new(ScriptedGateway::new(vec![]));
        let use_case = RunReviewUseCase::new(gateway);
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::ClaudeSonnet45], Model::ClaudeSonnet45),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();
        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert!(output.synthesis.is_none());
        assert_eq!(output.votes.len(), 1);
        assert!(!output.votes[0].is_cast());
    }

    fn unavailable_model() -> Model {
        Model::Custom("unavailable-model".to_string())
    }

    fn scripted(model: Model, response: &str) -> Box<dyn LlmSession> {
        Box::new(ScriptedSession {
            model,
            response: response.into(),
        })
    }

    // #339 (1): with the default `majority` floor, 2 cast votes out of 3
    // configured models meet the quorum and the vote decides the outcome.
    #[tokio::test]
    async fn test_quorum_met_with_two_of_three_votes() {
        let gateway = Arc::new(
            ScriptedGateway::new(vec![
                scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
                scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
                // Moderator synthesis session
                scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
            ])
            .with_failing(vec![unavailable_model()]),
        );
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![
                    Model::ClaudeSonnet45,
                    Model::Gpt53Codex,
                    unavailable_model(),
                ],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(output.quorum_met);
        assert!(output.approved);
        assert_eq!(output.votes.len(), 3);
        assert_eq!(output.votes.iter().filter(|v| !v.is_cast()).count(), 1);
        assert_eq!(
            output.synthesis.as_ref().unwrap().conclusion,
            "Two reviewers approved."
        );
        assert_eq!(gateway.remaining_sessions(), 0);
    }

    // #339 (2): 1 cast vote out of 3 configured models is below the
    // `majority` floor (2). Even though that single vote approves, the
    // review is neither approved nor rejected, and the moderator is not asked.
    #[tokio::test]
    async fn test_quorum_not_met_with_one_of_three_votes() {
        let other_unavailable = Model::Custom("another-unavailable-model".to_string());
        let gateway = Arc::new(
            ScriptedGateway::new(vec![
                scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
                // Would be the moderator session — must stay unused.
                scripted(Model::ClaudeSonnet45, "should not be synthesized"),
            ])
            .with_failing(vec![unavailable_model(), other_unavailable.clone()]),
        );
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![
                    Model::ClaudeSonnet45,
                    unavailable_model(),
                    other_unavailable,
                ],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert!(output.synthesis.is_none());
        assert_eq!(output.votes.len(), 3);
        assert_eq!(output.votes.iter().filter(|v| v.is_approve()).count(), 1);
        assert_eq!(
            gateway.remaining_sessions(),
            1,
            "moderator must not be queried"
        );
    }

    // #339 (3): with 2 configured models the `majority` floor is 2, so a
    // single cast vote (here a reject) does not decide the review.
    #[tokio::test]
    async fn test_quorum_not_met_with_one_of_two_votes() {
        let gateway = Arc::new(
            ScriptedGateway::new(vec![
                scripted(Model::ClaudeSonnet45, "Missing tests.\n\nVERDICT: REJECT"),
                scripted(Model::ClaudeSonnet45, "should not be synthesized"),
            ])
            .with_failing(vec![unavailable_model()]),
        );
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![Model::ClaudeSonnet45, unavailable_model()],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert!(output.synthesis.is_none());
        assert_eq!(output.votes.len(), 2);
        assert_eq!(output.votes.iter().filter(|v| v.is_reject()).count(), 1);
        assert_eq!(
            gateway.remaining_sessions(),
            1,
            "moderator must not be queried"
        );
    }

    // #339 (4): `review.quorum = "all"` requires every configured model to
    // cast a vote, so 2 of 3 is not enough.
    #[tokio::test]
    async fn test_quorum_all_not_met_with_two_of_three_votes() {
        let gateway = Arc::new(
            ScriptedGateway::new(vec![
                scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
                scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
                scripted(Model::ClaudeSonnet45, "should not be synthesized"),
            ])
            .with_failing(vec![unavailable_model()]),
        );
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![
                    Model::ClaudeSonnet45,
                    Model::Gpt53Codex,
                    unavailable_model(),
                ],
                Model::ClaudeSonnet45,
            ),
        )
        .with_quorum(ReviewQuorum::All);

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert!(output.synthesis.is_none());
        assert_eq!(output.votes.iter().filter(|v| v.is_approve()).count(), 2);
        assert_eq!(
            gateway.remaining_sessions(),
            1,
            "moderator must not be queried"
        );
    }

    // A review task that dies (panic → JoinError) must still leave a
    // `model_error` vote for its model, so `votes` keeps one entry per
    // configured model and the "X of Y" denominator stays the configured
    // model count.
    #[tokio::test]
    async fn test_join_failure_leaves_model_error_vote() {
        let crashing = Model::Custom("crashing-model".to_string());
        let gateway = Arc::new(
            ScriptedGateway::new(vec![
                scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
                scripted(Model::ClaudeSonnet45, "should not be synthesized"),
            ])
            .with_panicking(vec![crashing.clone()]),
        );
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![Model::ClaudeSonnet45, crashing.clone()],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert_eq!(output.votes.len(), 2);
        let crashed = output
            .votes
            .iter()
            .find(|v| v.model == crashing.to_string())
            .expect("the crashed model must still have a vote");
        assert!(!crashed.is_cast());
        assert_eq!(
            crashed.verdict,
            quorum_domain::quorum::VoteVerdict::ModelError
        );
        assert_eq!(
            gateway.remaining_sessions(),
            1,
            "moderator must not be queried"
        );
    }

    // A model listed twice in `models.review` counts once: with `[a, a, b]`
    // and `b` unavailable, `a` alone (1 of 2 distinct models) must not meet
    // the `majority` floor, and `a` is queried only once.
    #[tokio::test]
    async fn test_duplicate_review_models_count_once() {
        let gateway = Arc::new(
            ScriptedGateway::new(vec![
                scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
                // A second review of the duplicate, or the moderator — must stay unused.
                scripted(Model::ClaudeSonnet45, "Also safe.\n\nVERDICT: APPROVE"),
            ])
            .with_failing(vec![unavailable_model()]),
        );
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![
                    Model::ClaudeSonnet45,
                    Model::ClaudeSonnet45,
                    unavailable_model(),
                ],
                Model::ClaudeSonnet45,
            ),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert_eq!(output.votes.len(), 2, "one vote per distinct model");
        assert_eq!(output.votes.iter().filter(|v| v.is_approve()).count(), 1);
        assert_eq!(
            gateway.remaining_sessions(),
            1,
            "duplicate must be queried once"
        );
    }

    #[tokio::test]
    async fn test_quorum_not_met_publishes_quorum_result_without_synthesis() {
        struct RecordingPublisher {
            events: Mutex<Vec<AppEvent>>,
        }
        impl EventPublisher for RecordingPublisher {
            fn publish(&self, event: AppEvent) {
                self.events.lock().unwrap().push(event);
            }
        }

        let gateway = Arc::new(
            ScriptedGateway::new(vec![scripted(Model::ClaudeSonnet45, "VERDICT: APPROVE")])
                .with_failing(vec![unavailable_model()]),
        );
        let publisher = Arc::new(RecordingPublisher {
            events: Mutex::new(Vec::new()),
        });
        let use_case = RunReviewUseCase::new(gateway).with_event_publisher(publisher.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![Model::ClaudeSonnet45, unavailable_model()],
                Model::ClaudeSonnet45,
            ),
        );

        use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(payload) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(payload.topic, QuorumTopic::PrReview);
        assert_eq!(payload.quorum_met, Some(false));
        assert!(!payload.approved);
        assert_eq!(payload.votes.len(), 2);
        assert!(payload.synthesis.is_none());
    }

    #[tokio::test]
    async fn test_execute_publishes_quorum_result_with_synthesis() {
        struct RecordingPublisher {
            events: Mutex<Vec<AppEvent>>,
        }
        impl EventPublisher for RecordingPublisher {
            fn publish(&self, event: AppEvent) {
                self.events.lock().unwrap().push(event);
            }
        }

        let gateway = Arc::new(ScriptedGateway::new(vec![
            Box::new(ScriptedSession {
                model: Model::ClaudeSonnet45,
                response: "VERDICT: APPROVE".into(),
            }),
            Box::new(ScriptedSession {
                model: Model::ClaudeSonnet45,
                response: "Approved unanimously.".into(),
            }),
        ]));
        let publisher = Arc::new(RecordingPublisher {
            events: Mutex::new(Vec::new()),
        });
        let use_case = RunReviewUseCase::new(gateway).with_event_publisher(publisher.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::ClaudeSonnet45], Model::ClaudeSonnet45),
        );

        use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(payload) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(payload.topic, QuorumTopic::PrReview);
        assert!(payload.synthesis.is_some());
        assert_eq!(payload.quorum_met, Some(true));
    }

    // ==================== No-verdict votes (#340) ====================

    // Issue #340, case 1: a reviewer's response was a preamble followed by
    // tool calls written out as text — no review, no verdict line.
    const PREAMBLE_ONLY: &str = "Let me quickly check that the docs match the repo state.\n\n\
        <function_calls>\n<invoke name=\"view\">\n<parameter name=\"path\">docs/how-to/review-a-pr.md</parameter>\n</invoke>\n</function_calls>";

    fn three_model_input() -> RunReviewInput {
        RunReviewInput::new(
            "diff --git a b",
            model_config(
                vec![
                    Model::ClaudeSonnet45,
                    Model::Gpt53Codex,
                    Model::ClaudeOpus45,
                ],
                Model::ClaudeSonnet45,
            ),
        )
    }

    // A response without a verdict line is recorded as `no_verdict`: it is
    // neither an approval nor a rejection, is not cast, and keeps the full
    // response as its reasoning.
    #[tokio::test]
    async fn test_no_verdict_response_is_recorded_but_not_cast() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeOpus45, PREAMBLE_ONLY),
            // Moderator synthesis session
            scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
        ]));
        let use_case = RunReviewUseCase::new(gateway.clone());

        let output = use_case
            .execute(
                three_model_input(),
                &crate::ports::agent_progress::NoAgentProgress,
            )
            .await
            .unwrap();

        assert_eq!(output.votes.len(), 3);
        let no_verdict: Vec<&Vote> = output
            .votes
            .iter()
            .filter(|v| v.verdict == quorum_domain::quorum::VoteVerdict::NoVerdict)
            .collect();
        assert_eq!(no_verdict.len(), 1);
        assert!(!no_verdict[0].is_cast());
        assert!(!no_verdict[0].is_approve());
        assert!(!no_verdict[0].is_reject());
        assert_eq!(no_verdict[0].reasoning, PREAMBLE_ONLY);
        assert_eq!(output.votes.iter().filter(|v| v.is_cast()).count(), 2);
        assert_eq!(output.votes.iter().filter(|v| v.is_reject()).count(), 0);
        assert_eq!(gateway.remaining_sessions(), 0);
    }

    // With `review.quorum = all`, one no-verdict response out of three
    // models leaves the quorum unmet, even though the other two approve.
    #[tokio::test]
    async fn test_no_verdict_quorum_all_not_met() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeOpus45, PREAMBLE_ONLY),
            scripted(Model::ClaudeSonnet45, "should not be synthesized"),
        ]));
        let use_case = RunReviewUseCase::new(gateway.clone());

        let output = use_case
            .execute(
                three_model_input().with_quorum(ReviewQuorum::All),
                &crate::ports::agent_progress::NoAgentProgress,
            )
            .await
            .unwrap();

        assert!(!output.quorum_met);
        assert!(!output.approved);
        assert!(output.synthesis.is_none());
        assert_eq!(output.votes.iter().filter(|v| v.is_cast()).count(), 2);
        assert_eq!(
            gateway.remaining_sessions(),
            1,
            "moderator must not be queried"
        );
    }

    // With the default `majority` floor, one no-verdict response out of
    // three models still meets the quorum (2 of 3 cast), and the remaining
    // two votes decide: two approvals approve the review.
    #[tokio::test]
    async fn test_no_verdict_quorum_majority_decided_by_two_approvals() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeOpus45, PREAMBLE_ONLY),
            scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
        ]));
        let use_case = RunReviewUseCase::new(gateway.clone());

        let output = use_case
            .execute(
                three_model_input(),
                &crate::ports::agent_progress::NoAgentProgress,
            )
            .await
            .unwrap();

        assert!(output.quorum_met);
        assert!(output.approved);
        assert_eq!(
            output.synthesis.as_ref().unwrap().conclusion,
            "Two reviewers approved."
        );
    }

    // Same shape, but the remaining two votes reject: before #340 the
    // no-verdict response would have been a third rejection; now it is not
    // counted, and the two real rejections decide.
    #[tokio::test]
    async fn test_no_verdict_quorum_majority_decided_by_two_rejections() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::ClaudeSonnet45, "Missing tests.\n\nVERDICT: REJECT"),
            scripted(Model::Gpt53Codex, "Security issue.\n\nVERDICT: REJECT"),
            scripted(Model::ClaudeOpus45, PREAMBLE_ONLY),
            scripted(Model::ClaudeSonnet45, "Two reviewers rejected."),
        ]));
        let use_case = RunReviewUseCase::new(gateway.clone());

        let output = use_case
            .execute(
                three_model_input(),
                &crate::ports::agent_progress::NoAgentProgress,
            )
            .await
            .unwrap();

        assert!(output.quorum_met);
        assert!(!output.approved);
        assert_eq!(output.votes.iter().filter(|v| v.is_reject()).count(), 2);
        assert!(output.synthesis.is_some());
    }

    // Body keywords no longer decide a `review` vote: a review that talks
    // about `unsafe` but declares `VERDICT: APPROVE` is an approval.
    #[tokio::test]
    async fn test_verdict_line_overrides_body_keywords() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(
                Model::ClaudeSonnet45,
                "The new unsafe block is sound; nothing to reject.\n\nVERDICT: APPROVE",
            ),
            scripted(Model::ClaudeSonnet45, "Approved."),
        ]));
        let use_case = RunReviewUseCase::new(gateway);
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::ClaudeSonnet45], Model::ClaudeSonnet45),
        );

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(output.approved);
        assert!(output.votes[0].is_approve());
    }

    // #340: reviewers get the `review` system prompt (which asks for the
    // verdict line), not the agent's plan/action review prompt; the
    // moderator keeps the synthesis system prompt.
    #[tokio::test]
    async fn test_reviewers_get_review_system_prompt() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::Gpt53Codex, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeSonnet45, "Approved."),
        ]));
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        );

        use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        let system_prompts = gateway.system_prompts.lock().unwrap().clone();
        assert_eq!(
            system_prompts,
            vec![
                (
                    Model::Gpt53Codex,
                    ReviewPromptTemplate::review_system().to_string()
                ),
                (
                    Model::ClaudeSonnet45,
                    ReviewPromptTemplate::synthesis_system().to_string()
                ),
            ]
        );
        assert!(
            !system_prompts
                .iter()
                .any(|(_, p)| p == crate::use_cases::run_agent::review::AGENT_REVIEW_SYSTEM_PROMPT)
        );
    }

    // The no-verdict vote reaches the `QuorumResult` event (Lua / JSONL)
    // as `no_verdict`, outside approve/reject.
    #[tokio::test]
    async fn test_no_verdict_vote_published_in_quorum_result() {
        struct RecordingPublisher {
            events: Mutex<Vec<AppEvent>>,
        }
        impl EventPublisher for RecordingPublisher {
            fn publish(&self, event: AppEvent) {
                self.events.lock().unwrap().push(event);
            }
        }

        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeOpus45, PREAMBLE_ONLY),
            scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
        ]));
        let publisher = Arc::new(RecordingPublisher {
            events: Mutex::new(Vec::new()),
        });
        let use_case = RunReviewUseCase::new(gateway).with_event_publisher(publisher.clone());

        use_case
            .execute(
                three_model_input(),
                &crate::ports::agent_progress::NoAgentProgress,
            )
            .await
            .unwrap();

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(payload) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert!(payload.approved);
        assert_eq!(payload.quorum_met, Some(true));
        let record = payload.to_record("2026-12-28T00:00:00.000Z");
        let verdicts: Vec<&str> = record["votes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["verdict"].as_str().unwrap())
            .collect();
        assert_eq!(
            verdicts.iter().filter(|v| **v == "no_verdict").count(),
            1,
            "votes: {verdicts:?}"
        );
        assert_eq!(verdicts.iter().filter(|v| **v == "approve").count(), 2);
    }
}
