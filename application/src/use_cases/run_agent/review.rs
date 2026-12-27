//! Quorum review methods for the RunAgent use case.
//!
//! Contains plan review, final review orchestration, and the
//! [`QuorumActionReviewer`] implementation of [`ActionReviewer`].

use super::RunAgentUseCase;
use super::types::{RunAgentError, RunAgentInput};
use crate::ports::action_reviewer::{ActionReviewer, ReviewDecision};
use crate::ports::agent_progress::AgentProgressNotifier;
use crate::ports::event_publisher::{AppEvent, EventPublisher};
use crate::ports::llm_gateway::{GatewayError, LlmGateway};
use crate::ports::tool_executor::ToolExecutorPort;
use async_trait::async_trait;
use quorum_domain::agent::model_config::ModelConfig;
use quorum_domain::quorum::parsing::{parse_final_review_response, parse_review_response};
use quorum_domain::quorum::{QuorumResultPayload, QuorumTarget, QuorumTopic, Vote, VoteResult};
use quorum_domain::{AgentPromptTemplate, AgentState, Model, Task};
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

// ==================== Free Functions ====================

/// System prompt for the agent's plan, action and final reviews.
///
/// The headless `review` subcommand passes its own
/// (`ReviewPromptTemplate::review_system`, #340) instead.
pub(crate) const AGENT_REVIEW_SYSTEM_PROMPT: &str = "You are a code reviewer evaluating plans and actions. \
        Provide your assessment with a clear APPROVE or REJECT/REVISE recommendation.";

/// Query a single model for review in a text-only session with
/// `system_prompt`.
///
/// Used by `review_plan`, `review_action`, and `final_review` (with
/// [`AGENT_REVIEW_SYSTEM_PROMPT`]), and by the headless `review` subcommand
/// (with `ReviewPromptTemplate::review_system`).
pub(crate) async fn query_model_for_review(
    gateway: &dyn LlmGateway,
    model: &Model,
    system_prompt: &str,
    prompt: &str,
) -> Result<String, GatewayError> {
    let session = gateway
        .create_text_only_session(model, system_prompt)
        .await?;

    session.send(prompt).await
}

// ==================== QuorumActionReviewer ====================

/// Action reviewer that uses quorum (multi-model voting) to review high-risk tool calls.
pub(crate) struct QuorumActionReviewer {
    gateway: Arc<dyn LlmGateway>,
    tool_executor: Arc<dyn ToolExecutorPort>,
    cancellation_token: Option<CancellationToken>,
    event_publisher: Arc<dyn EventPublisher>,
}

impl QuorumActionReviewer {
    pub(crate) fn new(
        gateway: Arc<dyn LlmGateway>,
        tool_executor: Arc<dyn ToolExecutorPort>,
        cancellation_token: Option<CancellationToken>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> Self {
        Self {
            gateway,
            tool_executor,
            cancellation_token,
            event_publisher,
        }
    }
}

/// Extract the tool name from a serialized tool call for the event target.
fn tool_name_from_json(tool_call_json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(tool_call_json)
        .ok()?
        .get("name")?
        .as_str()
        .map(String::from)
}

#[async_trait]
impl ActionReviewer for QuorumActionReviewer {
    async fn review_action(
        &self,
        tool_call_json: &str,
        task: &Task,
        state: &AgentState,
        models: &ModelConfig,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<ReviewDecision, RunAgentError> {
        let models = &models.review;
        if models.is_empty() {
            return Ok(ReviewDecision::SkipReview);
        }

        info!("Starting action review for task: {}", task.description);
        progress.on_quorum_start("action_review", models.len());

        let prompt = AgentPromptTemplate::action_review(task, tool_call_json, &state.context);

        // Query all quorum models in parallel
        let mut join_set = JoinSet::new();

        for model in models {
            let gateway = Arc::clone(&self.gateway);
            let model = model.clone();
            let prompt = prompt.clone();

            join_set.spawn(async move {
                let result = query_model_for_review(
                    gateway.as_ref(),
                    &model,
                    AGENT_REVIEW_SYSTEM_PROMPT,
                    &prompt,
                )
                .await;
                (model, result)
            });
        }

        // Collect votes with cancellation support
        let mut votes = Vec::new();

        loop {
            let result = if let Some(ref token) = self.cancellation_token {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        join_set.abort_all();
                        return Err(RunAgentError::Cancelled(None));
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
                    let (approved, feedback) = parse_review_response(&response);
                    info!(
                        "Model {} voted: {}",
                        model,
                        if approved { "APPROVE" } else { "REJECT" }
                    );
                    progress.on_quorum_model_complete(&model, approved);
                    votes.push(if approved {
                        Vote::approve(model.to_string(), feedback)
                    } else {
                        Vote::reject(model.to_string(), feedback)
                    });
                }
                Ok((model, Err(e))) => {
                    warn!("Model {} failed to review: {}", model, e);
                    progress.on_quorum_model_complete(&model, false);
                    votes.push(Vote::model_error(model.to_string(), e.to_string()));
                }
                Err(e) => {
                    warn!("Task join error: {}", e);
                }
            }
        }

        if !votes.iter().any(Vote::is_cast) {
            return Err(RunAgentError::QuorumFailed);
        }

        let review = VoteResult::from_votes(votes);

        self.event_publisher
            .publish(AppEvent::QuorumResult(Box::new(QuorumResultPayload::new(
                QuorumTopic::ActionReview,
                Some(QuorumTarget::action(
                    task.id.to_string(),
                    tool_name_from_json(tool_call_json),
                )),
                &review,
            ))));

        // Notify with detailed vote information
        progress.on_quorum_complete_with_votes(
            "action_review",
            review.passed,
            &review.votes,
            review.aggregated_feedback.as_deref(),
        );

        if review.passed {
            Ok(ReviewDecision::Approved)
        } else {
            Ok(ReviewDecision::Rejected(
                review
                    .aggregated_feedback
                    .unwrap_or_else(|| "Rejected by quorum".to_string()),
            ))
        }
    }

    fn is_high_risk_tool(
        &self,
        tool_name: &str,
        arguments: &std::collections::HashMap<String, serde_json::Value>,
    ) -> bool {
        // For run_command, dynamically classify based on the actual command
        if tool_name == "run_command" {
            if let Some(cmd_str) = arguments.get("command").and_then(|v| v.as_str()) {
                return quorum_domain::classify_command_risk(cmd_str).requires_quorum();
            }
            // No command argument → treat as high-risk (conservative)
            return true;
        }

        if let Some(definition) = self.tool_executor.get_tool(tool_name) {
            definition.is_high_risk()
        } else {
            // Unknown tools are considered high-risk by default
            true
        }
    }
}

// ==================== RunAgentUseCase Review Methods ====================

impl RunAgentUseCase {
    /// Review the plan using quorum (multiple models vote)
    pub(super) async fn review_plan(
        &self,
        input: &RunAgentInput,
        state: &AgentState,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<VoteResult, RunAgentError> {
        let plan = state
            .plan
            .as_ref()
            .ok_or_else(|| RunAgentError::PlanningFailed("No plan to review".to_string()))?;

        // Skip plan review if configured to do so (e.g., --no-quorum flag)
        if !input.policy.require_plan_review {
            info!("Plan review disabled, auto-approving plan");
            return Ok(VoteResult::skipped());
        }

        let models = &input.models.review;
        if models.is_empty() {
            // No quorum models configured, auto-approve
            info!("No quorum models configured, auto-approving plan");
            return Ok(VoteResult::skipped());
        }

        info!("Starting plan review with {} models", models.len());
        progress.on_quorum_start("plan_review", models.len());

        let prompt = AgentPromptTemplate::plan_review(&input.request, plan, &state.context);

        // Query all quorum models in parallel
        let mut join_set = JoinSet::new();

        for model in models {
            let gateway = Arc::clone(&self.gateway);
            let model = model.clone();
            let prompt = prompt.clone();

            join_set.spawn(async move {
                let result = query_model_for_review(
                    gateway.as_ref(),
                    &model,
                    AGENT_REVIEW_SYSTEM_PROMPT,
                    &prompt,
                )
                .await;
                (model, result)
            });
        }

        // Collect votes with cancellation support
        let mut votes = Vec::new();

        loop {
            // Check for cancellation using select! if token exists
            let result = if let Some(ref token) = self.cancellation_token {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        join_set.abort_all();
                        return Err(RunAgentError::Cancelled(None));
                    }
                    result = join_set.join_next() => result,
                }
            } else {
                join_set.join_next().await
            };

            let Some(result) = result else {
                break; // All tasks complete
            };

            match result {
                Ok((model, Ok(response))) => {
                    let (approved, feedback) = parse_review_response(&response);
                    info!(
                        "Model {} voted: {}",
                        model,
                        if approved { "APPROVE" } else { "REJECT" }
                    );
                    progress.on_quorum_model_complete(&model, approved);
                    votes.push(if approved {
                        Vote::approve(model.to_string(), feedback)
                    } else {
                        Vote::reject(model.to_string(), feedback)
                    });
                }
                Ok((model, Err(e))) => {
                    warn!("Model {} failed to review: {}", model, e);
                    progress.on_quorum_model_complete(&model, false);
                    votes.push(Vote::model_error(model.to_string(), e.to_string()));
                }
                Err(e) => {
                    warn!("Task join error: {}", e);
                }
            }
        }

        if !votes.iter().any(Vote::is_cast) {
            return Err(RunAgentError::QuorumFailed);
        }

        let result = VoteResult::from_votes(votes);

        self.event_publisher()
            .publish(AppEvent::QuorumResult(Box::new(QuorumResultPayload::new(
                QuorumTopic::PlanReview,
                None,
                &result,
            ))));

        // Note: UI notification is handled by the caller (execute_with_progress)
        // to maintain separation between business logic and presentation

        Ok(result)
    }

    /// Final review of agent results using quorum (optional)
    pub(super) async fn final_review(
        &self,
        input: &RunAgentInput,
        state: &AgentState,
        results_summary: &str,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<VoteResult, RunAgentError> {
        let plan = state.plan.as_ref().ok_or_else(|| {
            RunAgentError::TaskExecutionFailed("No plan for final review".to_string())
        })?;

        let models = &input.models.review;
        if models.is_empty() {
            return Ok(VoteResult::skipped());
        }

        info!("Starting final review with {} models", models.len());
        progress.on_quorum_start("final_review", models.len());

        let prompt = AgentPromptTemplate::final_review(&input.request, plan, results_summary);

        // Query all quorum models in parallel
        let mut join_set = JoinSet::new();

        for model in models {
            let gateway = Arc::clone(&self.gateway);
            let model = model.clone();
            let prompt = prompt.clone();

            join_set.spawn(async move {
                let result = query_model_for_review(
                    gateway.as_ref(),
                    &model,
                    AGENT_REVIEW_SYSTEM_PROMPT,
                    &prompt,
                )
                .await;
                (model, result)
            });
        }

        // Collect results with cancellation support
        let mut votes = Vec::new();

        loop {
            // Check for cancellation using select! if token exists
            let result = if let Some(ref token) = self.cancellation_token {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        join_set.abort_all();
                        return Err(RunAgentError::Cancelled(None));
                    }
                    result = join_set.join_next() => result,
                }
            } else {
                join_set.join_next().await
            };

            let Some(result) = result else {
                break; // All tasks complete
            };

            match result {
                Ok((model, Ok(response))) => {
                    // For final review, we look for SUCCESS/PARTIAL/FAILURE
                    let (approved, feedback) = parse_final_review_response(&response);
                    info!(
                        "Model {} assessment: {}",
                        model,
                        if approved { "SUCCESS" } else { "ISSUES" }
                    );
                    progress.on_quorum_model_complete(&model, approved);
                    votes.push(if approved {
                        Vote::approve(model.to_string(), feedback)
                    } else {
                        Vote::reject(model.to_string(), feedback)
                    });
                }
                Ok((model, Err(e))) => {
                    warn!("Model {} failed to review: {}", model, e);
                    progress.on_quorum_model_complete(&model, false);
                    votes.push(Vote::model_error(model.to_string(), e.to_string()));
                }
                Err(e) => {
                    warn!("Task join error: {}", e);
                }
            }
        }

        if !votes.iter().any(Vote::is_cast) {
            return Err(RunAgentError::QuorumFailed);
        }

        let result = VoteResult::from_votes(votes);

        self.event_publisher()
            .publish(AppEvent::QuorumResult(Box::new(QuorumResultPayload::new(
                QuorumTopic::FinalReview,
                None,
                &result,
            ))));

        // Note: UI notification is handled by the caller (execute_with_progress)
        // to maintain separation between business logic and presentation

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::AGENT_REVIEW_SYSTEM_PROMPT;

    // #340 changed only the headless `review` system prompt; the agent's
    // plan/action/final review prompt must stay exactly as it was.
    #[test]
    fn test_agent_review_system_prompt_unchanged() {
        assert_eq!(
            AGENT_REVIEW_SYSTEM_PROMPT,
            "You are a code reviewer evaluating plans and actions. \
             Provide your assessment with a clear APPROVE or REJECT/REVISE recommendation."
        );
    }
}
