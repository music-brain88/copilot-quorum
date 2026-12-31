//! Run Agent use case
//!
//! Orchestrates the agent execution flow with quorum integration.
//! Phases are controlled by [`PhaseScope`](quorum_domain::PhaseScope):
//!
//! | Phase                    | Full | Fast  | PlanOnly    |
//! |--------------------------|------|-------|-------------|
//! | 1. Context Gathering     | yes  | yes   | yes         |
//! | 2. Planning              | yes  | yes   | yes         |
//! | 3. Plan Review (Quorum)  | yes  | skip  | skip        |
//! | 3b. Execution Confirm    | yes  | skip  | skip        |
//! | 4. Executing             | yes  | yes   | skip+return |
//! |    - Action Review       | yes  | skip  | N/A         |
//! | 5. Final Review          | opt  | skip  | N/A         |

mod hil;
mod planning;
pub(crate) mod review;
mod types;

pub use types::{RunAgentError, RunAgentInput, RunAgentOutput};

use types::{EnsemblePlanningOutcome, PlanningResult};

use crate::ports::agent_progress::{AgentProgressNotifier, NoAgentProgress};
use crate::ports::context_loader::ContextLoaderPort;
use crate::ports::conversation_logger::{
    ConversationEvent, ConversationLogger, NoConversationLogger,
};
use crate::ports::event_publisher::{ConversationLogEventPublisher, EventPublisher};
use crate::ports::human_intervention::HumanInterventionPort;
use crate::ports::llm_gateway::{GatewayError, LlmGateway, LlmSession};
use crate::ports::reference_resolver::ReferenceResolverPort;
use crate::ports::scripting_engine::ScriptingEnginePort;
use crate::ports::tool_executor::ToolExecutorPort;
use crate::ports::tool_schema::ToolSchemaPort;
use crate::status_tracker::StatusTracker;
use crate::use_cases::execute_task::ExecuteTaskUseCase;
use crate::use_cases::gather_context::GatherContextUseCase;
use crate::use_cases::shared::check_cancelled;
use quorum_domain::core::string::truncate;
use quorum_domain::{
    AgentPhase, AgentPromptTemplate, AgentState, HumanDecision, ReviewRound, StreamEvent, Thought,
};
use review::QuorumActionReviewer;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Use case for running an autonomous agent
pub struct RunAgentUseCase {
    pub(super) gateway: Arc<dyn LlmGateway>,
    pub(super) tool_executor: Arc<dyn ToolExecutorPort>,
    pub(super) tool_schema: Arc<dyn ToolSchemaPort>,
    pub(super) context_loader: Option<Arc<dyn ContextLoaderPort>>,
    pub(super) cancellation_token: Option<CancellationToken>,
    pub(super) human_intervention: Option<Arc<dyn HumanInterventionPort>>,
    pub(super) reference_resolver: Option<Arc<dyn ReferenceResolverPort>>,
    pub(super) conversation_logger: Arc<dyn ConversationLogger>,
    pub(super) scripting_engine: Option<Arc<dyn ScriptingEnginePort>>,
    pub(super) event_publisher: Option<Arc<dyn EventPublisher>>,
    pub(super) status_tracker: Option<Arc<StatusTracker>>,
}

impl Clone for RunAgentUseCase {
    fn clone(&self) -> Self {
        Self {
            gateway: self.gateway.clone(),
            tool_executor: self.tool_executor.clone(),
            tool_schema: self.tool_schema.clone(),
            context_loader: self.context_loader.clone(),
            cancellation_token: self.cancellation_token.clone(),
            human_intervention: self.human_intervention.clone(),
            reference_resolver: self.reference_resolver.clone(),
            conversation_logger: self.conversation_logger.clone(),
            scripting_engine: self.scripting_engine.clone(),
            event_publisher: self.event_publisher.clone(),
            status_tracker: self.status_tracker.clone(),
        }
    }
}

/// No-op context loader for backwards compatibility
pub struct NoContextLoader;

impl ContextLoaderPort for NoContextLoader {
    fn load_known_files(&self, _project_root: &Path) -> Vec<quorum_domain::LoadedContextFile> {
        Vec::new()
    }

    fn context_file_exists(&self, _project_root: &Path) -> bool {
        false
    }

    fn write_context_file(&self, _project_root: &Path, _content: &str) -> std::io::Result<()> {
        Ok(())
    }
}

impl RunAgentUseCase {
    pub fn new(
        gateway: Arc<dyn LlmGateway>,
        tool_executor: Arc<dyn ToolExecutorPort>,
        tool_schema: Arc<dyn ToolSchemaPort>,
    ) -> Self {
        Self {
            gateway,
            tool_executor,
            tool_schema,
            context_loader: None,
            cancellation_token: None,
            human_intervention: None,
            reference_resolver: None,
            conversation_logger: Arc::new(NoConversationLogger),
            scripting_engine: None,
            event_publisher: None,
            status_tracker: None,
        }
    }

    pub fn with_context_loader(
        gateway: Arc<dyn LlmGateway>,
        tool_executor: Arc<dyn ToolExecutorPort>,
        tool_schema: Arc<dyn ToolSchemaPort>,
        context_loader: Arc<dyn ContextLoaderPort>,
    ) -> Self {
        Self {
            gateway,
            tool_executor,
            tool_schema,
            context_loader: Some(context_loader),
            cancellation_token: None,
            human_intervention: None,
            reference_resolver: None,
            conversation_logger: Arc::new(NoConversationLogger),
            scripting_engine: None,
            event_publisher: None,
            status_tracker: None,
        }
    }

    /// Set a human intervention handler for when plan revision limit is exceeded
    pub fn with_human_intervention(mut self, intervention: Arc<dyn HumanInterventionPort>) -> Self {
        self.human_intervention = Some(intervention);
        self
    }

    /// Set a cancellation token for graceful interruption
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = Some(token);
        self
    }

    /// Set a reference resolver for automatic reference resolution during context gathering.
    pub fn with_reference_resolver(mut self, resolver: Arc<dyn ReferenceResolverPort>) -> Self {
        self.reference_resolver = Some(resolver);
        self
    }

    /// Set a conversation logger for structured event logging.
    pub fn with_conversation_logger(mut self, logger: Arc<dyn ConversationLogger>) -> Self {
        self.conversation_logger = logger;
        self
    }

    /// Set a scripting engine for ToolCallBefore events in task execution.
    pub fn with_scripting_engine(mut self, engine: Arc<dyn ScriptingEnginePort>) -> Self {
        self.scripting_engine = Some(engine);
        self
    }

    /// Set the typed event publisher (the seam for `quorum_result` etc.).
    pub fn with_event_publisher(mut self, publisher: Arc<dyn EventPublisher>) -> Self {
        self.event_publisher = Some(publisher);
        self
    }

    /// The effective event publisher.
    ///
    /// Falls back to logging through the conversation logger so that
    /// JSONL events are never silently lost when DI doesn't inject one.
    pub(super) fn event_publisher(&self) -> Arc<dyn EventPublisher> {
        self.event_publisher.clone().unwrap_or_else(|| {
            Arc::new(ConversationLogEventPublisher::new(
                self.conversation_logger.clone(),
            ))
        })
    }

    /// Set the shared status tracker (the seam for supervisor reporting's
    /// Blocked transition — see `run_agent/hil.rs`).
    pub fn with_status_tracker(mut self, tracker: Arc<StatusTracker>) -> Self {
        self.status_tracker = Some(tracker);
        self
    }

    /// The effective status tracker.
    ///
    /// Falls back to a fresh, unshared tracker so Blocked transitions still
    /// aggregate correctly in isolation when DI doesn't inject one (e.g.
    /// unit tests) — it just won't observe Working transitions raised
    /// elsewhere (e.g. `SpawnContext::execute`).
    pub(super) fn status_tracker(&self) -> Arc<StatusTracker> {
        self.status_tracker
            .clone()
            .unwrap_or_else(StatusTracker::new)
    }

    /// Log `agent_complete` event to the conversation logger.
    ///
    /// Called from the normal completion path and all early-return paths
    /// so that every agent run produces a JSONL record with the final summary.
    fn log_agent_complete(&self, state: &AgentState, summary: &str, success: bool) {
        let (completed, total) = state
            .plan
            .as_ref()
            .map(|p: &quorum_domain::Plan| p.progress())
            .unwrap_or((0, 0));
        self.conversation_logger.log(ConversationEvent::new(
            "agent_complete",
            serde_json::json!({
                "total_tasks": total,
                "completed": completed,
                "failed": total - completed,
                "success": success,
                "summary": summary,
            }),
        ));
    }

    /// Synthesize a structured summary from task execution results using an LLM.
    ///
    /// Uses the exploration model (lightweight) to generate a ホウレンソウ-structured
    /// report from the raw per-task summaries. Falls back to the mechanical
    /// summary if the LLM call fails.
    async fn synthesize_summary(
        &self,
        input: &RunAgentInput,
        state: &AgentState,
        mechanical_summary: &str,
    ) -> Option<String> {
        let plan = state.plan.as_ref()?;

        let system_prompt = "You are a concise technical reporter. \
            Summarize agent execution results into a structured report for the user. \
            Respond in the same language as the original request.";

        let prompt =
            AgentPromptTemplate::execution_summary(&input.request, plan, mechanical_summary);

        let session = match self
            .gateway
            .create_text_only_session(&input.models.exploration, system_prompt)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to create synthesis session: {}", e);
                return None;
            }
        };

        match session.send(&prompt).await {
            Ok(response) if !response.trim().is_empty() => {
                info!("Summary synthesis succeeded ({} bytes)", response.len());
                self.conversation_logger.log(ConversationEvent::new(
                    "summary_synthesis",
                    serde_json::json!({
                        "model": input.models.exploration.to_string(),
                        "bytes": response.len(),
                    }),
                ));
                Some(response)
            }
            Ok(_) => {
                warn!("Summary synthesis returned empty response");
                None
            }
            Err(e) => {
                warn!("Summary synthesis failed: {}", e);
                None
            }
        }
    }

    /// Send a prompt to LLM with cancellation support and streaming.
    ///
    /// Uses `send_streaming()` to receive incremental chunks, forwarding each
    /// to `progress.on_llm_chunk()` for real-time display.
    ///
    /// Note: Currently unused after migrating `create_plan()` to Native Tool Use.
    /// Kept for future text-only LLM interactions (e.g., plan review, summaries).
    #[allow(dead_code)]
    async fn send_with_cancellation(
        &self,
        session: &dyn LlmSession,
        prompt: &str,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<String, RunAgentError> {
        let stream_handle = session
            .send_streaming(prompt)
            .await
            .map_err(RunAgentError::GatewayError)?;
        let mut receiver = stream_handle.receiver;
        let mut full_text = String::new();

        progress.on_llm_stream_start("");

        loop {
            let event = if let Some(ref token) = self.cancellation_token {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        progress.on_llm_stream_end();
                        return Err(RunAgentError::Cancelled(None));
                    }
                    event = receiver.recv() => event,
                }
            } else {
                receiver.recv().await
            };

            match event {
                Some(StreamEvent::Delta(chunk)) => {
                    progress.on_llm_chunk(&chunk);
                    full_text.push_str(&chunk);
                }
                Some(StreamEvent::Completed(text)) => {
                    if full_text.is_empty() {
                        full_text = text;
                    }
                    break;
                }
                Some(StreamEvent::Error(e)) => {
                    progress.on_llm_stream_end();
                    return Err(RunAgentError::GatewayError(GatewayError::RequestFailed(e)));
                }
                Some(StreamEvent::CompletedResponse(response)) => {
                    let text = response.text_content();
                    if full_text.is_empty() {
                        full_text = text;
                    }
                    break;
                }
                Some(StreamEvent::ToolCallDelta { .. }) => {
                    // Tool call deltas handled in Native path — skip in text collection
                }
                None => break, // channel closed
            }
        }

        progress.on_llm_stream_end();
        Ok(full_text)
    }

    /// Execute the agent without progress reporting
    pub async fn execute(&self, input: RunAgentInput) -> Result<RunAgentOutput, RunAgentError> {
        self.execute_with_progress(input, &NoAgentProgress).await
    }

    /// Execute the agent with progress callbacks.
    ///
    /// Thin wrapper around [`Self::run_phases`]: owns the `AgentState` for the
    /// lifetime of the run and, if cancellation is detected mid-flight, attaches
    /// a snapshot of the state to the returned [`RunAgentError::Cancelled`] so
    /// callers can inspect/persist partial progress.
    pub async fn execute_with_progress(
        &self,
        input: RunAgentInput,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<RunAgentOutput, RunAgentError> {
        let agent_id = format!("agent-{}", chrono_lite_timestamp());
        let mut state = input.to_agent_state(agent_id);

        match self.run_phases(&input, &mut state, progress).await {
            Ok((summary, success)) => Ok(RunAgentOutput {
                summary,
                success,
                state,
            }),
            Err(RunAgentError::Cancelled(None)) => {
                Err(RunAgentError::Cancelled(Some(Box::new(state))))
            }
            Err(e) => Err(e),
        }
    }

    /// Run the agent's phases (Context Gathering → Planning → Review → Execution → Final Review).
    ///
    /// Mutates `state` in place as the run progresses and returns `(summary, success)`
    /// on completion. On cancellation, returns `Err(RunAgentError::Cancelled(None))`;
    /// the caller ([`Self::execute_with_progress`]) attaches a snapshot of the
    /// (in-place mutated) `state` to the error.
    async fn run_phases(
        &self,
        input: &RunAgentInput,
        state: &mut AgentState,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<(String, bool), RunAgentError> {
        // Check for cancellation before starting
        check_cancelled(&self.cancellation_token)?;

        info!("Starting agent for request: {}", input.request);

        self.conversation_logger.log(ConversationEvent::new(
            "agent_start",
            serde_json::json!({
                "request": input.request,
                "consensus_level": format!("{}", input.mode.consensus_level),
                "phase_scope": format!("{}", input.mode.phase_scope),
            }),
        ));

        // Create system prompt (shared across phases)
        let system_prompt = AgentPromptTemplate::agent_system();

        // ==================== Phase 1: Context Gathering ====================
        // Delegated to GatherContextUseCase
        progress.on_phase_change(&AgentPhase::ContextGathering);
        state.set_phase(AgentPhase::ContextGathering);

        let context_session = self
            .gateway
            .create_session_with_system_prompt(&input.models.exploration, &system_prompt)
            .await?;

        let mut gather_uc = GatherContextUseCase::new(
            self.tool_executor.clone(),
            self.tool_schema.clone(),
            self.context_loader.clone(),
            self.cancellation_token.clone(),
        );
        if let Some(ref resolver) = self.reference_resolver {
            gather_uc = gather_uc.with_reference_resolver(resolver.clone());
        }

        match gather_uc
            .execute(
                context_session.as_ref(),
                &input.request,
                &input.execution,
                progress,
            )
            .await
        {
            Ok(context) => {
                state.context = context;
                state.add_thought(Thought::observation("Context gathered successfully"));
            }
            Err(e) => {
                warn!("Context gathering failed: {}", e);
                state.add_thought(Thought::observation(format!(
                    "Context gathering failed: {}",
                    e
                )));
                // Continue with empty context
            }
        }

        // ==================== Phase 2-3: Planning + Review Loop ====================
        // Mode determines planning approach:
        // - Single (Solo): decision_model creates plan, review_models vote
        // - Ensemble: review_models each create plans in parallel, then vote on each other's plans

        let mut plan_feedback: Option<String> = None;

        loop {
            // Check for cancellation at the start of each loop iteration
            check_cancelled(&self.cancellation_token)?;

            // Phase 2: Planning
            progress.on_phase_change(&AgentPhase::Planning);
            state.set_phase(AgentPhase::Planning);

            // Branch based on planning mode
            if input.mode.planning_approach().is_ensemble() {
                // ==================== Ensemble Planning ====================
                // Multiple models create plans independently, then vote
                info!(
                    "Ensemble planning: {} models will generate plans",
                    input.models.review.len()
                );

                match self
                    .create_ensemble_plans(
                        input,
                        &state.context,
                        &system_prompt,
                        plan_feedback.as_deref(),
                        progress,
                    )
                    .await
                {
                    Ok(EnsemblePlanningOutcome::Plans(result)) => {
                        // Get the selected plan
                        let selected = result.selected().ok_or_else(|| {
                            RunAgentError::EnsemblePlanningFailed(
                                "No plan was selected".to_string(),
                            )
                        })?;

                        state.add_thought(Thought::planning(format!(
                            "Ensemble selected plan from {} with score {:.1}/10: {}",
                            selected.model,
                            selected.average_score(),
                            selected.plan.objective
                        )));

                        // Log the summary
                        info!("Ensemble planning result:\n{}", result.summary());

                        state.set_plan(selected.plan.clone());
                        if let Some(plan) = &state.plan {
                            progress.on_plan_created(plan);
                        }

                        // Ensemble mode: voting is already done during plan generation
                        // Skip the separate review phase and mark as approved
                        state.approve_plan();
                        state.add_thought(Thought::observation(format!(
                            "Plan selected by ensemble voting (avg score: {:.1}/10)",
                            selected.average_score()
                        )));
                        break; // Exit loop and proceed to Phase 4
                    }
                    Ok(EnsemblePlanningOutcome::TextResponse(text)) => {
                        // All ensemble models returned text (no plans needed).
                        // The moderator has already synthesized the responses.
                        // This is the correct path for greetings, questions, etc.
                        state.add_thought(Thought::observation(
                            "No plan needed — ensemble text responses synthesized",
                        ));
                        state.complete();
                        self.log_agent_complete(state, &text, true);
                        return Ok((text, true));
                    }
                    Err(e) if e.is_cancelled() => return Err(e),
                    Err(e) => {
                        // Fallback to Solo planning
                        warn!("Ensemble planning failed, falling back to solo: {}", e);
                        progress.on_ensemble_fallback(&e.to_string());
                        state.add_thought(Thought::observation(format!(
                            "Ensemble planning failed ({}), falling back to solo",
                            e
                        )));
                        // fall through to Solo Planning below
                    }
                }
            }

            // ==================== Single (Solo) Planning ====================
            // Also used as fallback when ensemble planning fails
            // Uses decision_model (default: Sonnet - needs strong reasoning for planning)
            let planning_session = self
                .gateway
                .create_session_with_system_prompt(&input.models.decision, &system_prompt)
                .await?;

            let plan = match self
                .create_plan(
                    planning_session.as_ref(),
                    &input.request,
                    &state.context,
                    plan_feedback.as_deref(),
                    progress,
                )
                .await
            {
                Ok(PlanningResult::Plan(plan)) => {
                    state.add_thought(Thought::planning(format!(
                        "Created plan with {} tasks: {}",
                        plan.tasks.len(),
                        plan.objective
                    )));
                    plan
                }
                Ok(PlanningResult::TextResponse(text)) => {
                    // LLM determined no plan is needed — return text response directly
                    state.add_thought(Thought::observation("No plan needed for this request"));
                    state.complete();
                    self.log_agent_complete(state, &text, true);
                    return Ok((text, true));
                }
                Err(e) => {
                    let summary = format!("Agent failed during planning: {}", e);
                    state.fail(format!("Planning failed: {}", e));
                    self.log_agent_complete(state, &summary, false);
                    return Ok((summary, false));
                }
            };

            state.set_plan(plan);
            if let Some(plan) = &state.plan {
                progress.on_plan_created(plan);
            }

            // Phase 3: Plan Review (Quorum) - controlled by PhaseScope
            if !input.mode.includes_plan_review() {
                // Skip plan review (Fast/PlanOnly) — auto-approve
                state.approve_plan();
                state.add_thought(Thought::observation(format!(
                    "Plan review skipped (scope: {})",
                    input.mode.phase_scope
                )));
                break;
            }

            progress.on_phase_change(&AgentPhase::PlanReview);
            state.set_phase(AgentPhase::PlanReview);

            let plan_review = self.review_plan(input, state, progress).await?;

            // Create review round for history
            let review_round = {
                let round_num = state
                    .plan
                    .as_ref()
                    .map(|p| p.review_history.len() + 1)
                    .unwrap_or(1);
                ReviewRound::new(round_num, plan_review.passed, plan_review.votes.clone())
            };

            // Add review round to plan history
            if let Some(plan) = &mut state.plan {
                plan.add_review_round(review_round.clone());
            }

            // Notify with detailed vote information
            progress.on_quorum_complete_with_votes(
                "plan_review",
                plan_review.passed,
                &plan_review.votes,
                plan_review.aggregated_feedback.as_deref(),
            );

            if plan_review.passed {
                state.approve_plan();
                state.add_thought(Thought::observation("Plan approved by quorum"));
                break; // Exit loop and proceed to Phase 4
            }

            // Plan was rejected - check if we can retry
            let feedback = plan_review
                .aggregated_feedback
                .unwrap_or_else(|| "No specific feedback".to_string());
            state.reject_plan(&feedback);

            // Check plan revision limit for human intervention
            // Note: We use state.plan_revision_count instead of plan.revision_count()
            // because the Plan is recreated on each revision attempt, losing history.
            let revision_count = state.plan_revision_count;

            if revision_count >= input.policy.max_plan_revisions {
                // Human intervention required
                let decision = self
                    .handle_human_intervention(input, state, progress)
                    .await?;

                match decision {
                    HumanDecision::Approve => {
                        info!("Human approved plan despite quorum rejection");
                        state.approve_plan();
                        state.add_thought(Thought::observation(
                            "Plan approved by human intervention",
                        ));
                        break; // Exit loop and proceed to Phase 4
                    }
                    HumanDecision::Reject => {
                        state.fail("Plan rejected by human");
                        return Err(RunAgentError::HumanRejected);
                    }
                    HumanDecision::Edit(new_plan) => {
                        info!("Human provided edited plan");
                        state.plan = Some(new_plan);
                        state.add_thought(Thought::observation("Plan edited by human"));
                        // Continue to re-review the edited plan
                        continue;
                    }
                }
            }

            // Check iteration limit before retrying
            if !state.increment_iteration() {
                let summary = format!(
                    "Plan rejected after {} attempts. Last feedback: {}",
                    state.iteration_count, feedback
                );
                state.fail("Max plan retries exceeded");
                self.log_agent_complete(state, &summary, false);
                return Ok((summary, false));
            }

            // Notify about plan revision
            progress.on_plan_revision(state.iteration_count, &feedback);

            // Store feedback for next iteration and retry
            plan_feedback = Some(feedback.clone());
            state.add_thought(Thought::reflection(format!(
                "Plan rejected, retrying with feedback: {}",
                truncate(&feedback, 100)
            )));
            info!(
                "Plan rejected (attempt {}), retrying...",
                state.iteration_count
            );
        }

        // ==================== PlanOnly Early Return ====================
        if !input.mode.includes_execution() {
            let plan_summary = state
                .plan
                .as_ref()
                .map(|p| p.objective.clone())
                .unwrap_or_default();
            state.complete();
            let summary = format!("Plan created (plan-only mode): {}", plan_summary);
            info!("PlanOnly scope: skipping execution, returning plan");
            self.log_agent_complete(state, &summary, true);
            return Ok((summary, true));
        }

        // ==================== Execution Confirmation Gate ====================
        if input.mode.requires_execution_confirmation() {
            let decision = self
                .handle_execution_confirmation(input, state, progress)
                .await?;
            match decision {
                HumanDecision::Approve => {
                    info!("Execution confirmation: approved");
                }
                _ => {
                    // Reject or Edit — stop execution gracefully
                    info!("Execution confirmation: rejected, stopping");
                    state.complete();
                    let summary = "Plan approved but not executed (user declined execution)";
                    self.log_agent_complete(state, summary, true);
                    return Ok((summary.to_string(), true));
                }
            }
        }

        // ==================== Phase 4: Task Execution ====================
        // Delegated to ExecuteTaskUseCase
        progress.on_phase_change(&AgentPhase::Executing);
        state.set_phase(AgentPhase::Executing);

        let reviewer = QuorumActionReviewer::new(
            self.gateway.clone(),
            self.tool_executor.clone(),
            self.cancellation_token.clone(),
            self.event_publisher(),
        );
        let mut execute_uc = ExecuteTaskUseCase::new(
            self.gateway.clone(),
            self.tool_executor.clone(),
            self.tool_schema.clone(),
            self.cancellation_token.clone(),
            Arc::new(reviewer),
            self.conversation_logger.clone(),
        );
        if let Some(engine) = &self.scripting_engine {
            execute_uc = execute_uc.with_scripting_engine(engine.clone());
        }

        let execution_result = execute_uc
            .execute(input, state, &system_prompt, progress)
            .await;

        let summary = match execution_result {
            Ok(mechanical_summary) => {
                // Attempt LLM-based structured summary synthesis
                self.synthesize_summary(input, state, &mechanical_summary)
                    .await
                    .unwrap_or(mechanical_summary)
            }
            Err(e) if e.is_cancelled() => return Err(e),
            Err(e) => {
                let summary = format!("Agent failed during execution: {}", e);
                state.fail(e.to_string());
                self.log_agent_complete(state, &summary, false);
                return Ok((summary, false));
            }
        };

        // Phase 5: Final Review (optional, requires action review scope)
        if input.policy.require_final_review && input.mode.includes_action_review() {
            progress.on_phase_change(&AgentPhase::FinalReview);
            state.set_phase(AgentPhase::FinalReview);

            let final_review = self.final_review(input, state, &summary, progress).await?;

            // UI notification for final review result
            progress.on_quorum_complete_with_votes(
                "final_review",
                final_review.passed,
                &final_review.votes,
                final_review.aggregated_feedback.as_deref(),
            );

            if !final_review.passed {
                state.add_thought(Thought::observation(format!(
                    "Final review raised concerns: {}",
                    final_review
                        .aggregated_feedback
                        .as_deref()
                        .unwrap_or("No details")
                )));
            } else {
                state.add_thought(Thought::conclusion("Final review passed"));
            }
        }

        state.complete();

        self.log_agent_complete(state, &summary, true);

        Ok((summary, true))
    }
}

/// Generate a simple timestamp-based ID
fn chrono_lite_timestamp() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use quorum_domain::{HilMode, Plan, StreamContext};

    #[test]
    fn test_run_agent_error_cancelled() {
        let error = RunAgentError::Cancelled(None);
        assert_eq!(error.to_string(), "Operation cancelled");
        assert!(error.is_cancelled());
    }

    #[test]
    fn test_run_agent_error_is_cancelled_false_for_other_errors() {
        let errors = vec![
            RunAgentError::InvalidConfig("test".to_string()),
            RunAgentError::PlanningFailed("test".to_string()),
            RunAgentError::MaxIterationsExceeded,
            RunAgentError::QuorumFailed,
        ];

        for error in errors {
            assert!(!error.is_cancelled(), "{:?} should not be cancelled", error);
        }
    }

    #[test]
    fn test_ensemble_planning_error() {
        let error = RunAgentError::EnsemblePlanningFailed("test error".to_string());
        assert_eq!(error.to_string(), "Ensemble planning failed: test error");
        assert!(!error.is_cancelled());
    }

    // ==================== Flow Test Infrastructure ====================

    use crate::config::ExecutionParams;
    use crate::ports::human_intervention::{HumanInterventionError, HumanInterventionPort};
    use crate::ports::llm_gateway::{
        GatewayError, LlmGateway, LlmSession, StreamObserver, ToolResultMessage,
    };
    use crate::ports::tool_executor::ToolExecutorPort;
    use crate::ports::tool_schema::ToolSchemaPort;
    use async_trait::async_trait;
    use quorum_domain::session::response::{ContentBlock, LlmResponse, StopReason};
    use quorum_domain::tool::entities::{ToolCall, ToolDefinition, ToolSpec};
    use quorum_domain::tool::value_objects::ToolResult;
    use quorum_domain::{AgentPolicy, ConsensusLevel, Model, ModelConfig, PhaseScope, SessionMode};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    /// Minimal ToolSchemaPort for tests — produces stub JSON Schema.
    struct MockToolSchema;

    impl ToolSchemaPort for MockToolSchema {
        fn tool_to_schema(&self, tool: &ToolDefinition) -> serde_json::Value {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": { "type": "object", "properties": {}, "required": [] }
            })
        }

        fn all_tools_schema(&self, spec: &ToolSpec) -> Vec<serde_json::Value> {
            let mut tools: Vec<_> = spec.all().collect();
            tools.sort_by_key(|t| &t.name);
            tools.into_iter().map(|t| self.tool_to_schema(t)).collect()
        }

        fn low_risk_tools_schema(&self, spec: &ToolSpec) -> Vec<serde_json::Value> {
            let mut tools: Vec<_> = spec.low_risk_tools().collect();
            tools.sort_by_key(|t| &t.name);
            tools.into_iter().map(|t| self.tool_to_schema(t)).collect()
        }
    }

    fn mock_tool_schema() -> Arc<dyn ToolSchemaPort> {
        Arc::new(MockToolSchema)
    }

    /// A scripted response for the mock session
    #[derive(Debug, Clone)]
    enum ScriptedResponse {
        /// Plain text response (for send() / send_streaming())
        Text(String),
        /// Structured LlmResponse (for send_with_tools() / send_tool_results())
        Response(LlmResponse),
        /// Return an error
        Error(String),
        /// Pass the text to the observer (if any), then return an error, like
        /// a streaming session that fails after it streamed some text
        StreamThenError { text: String, error: String },
    }

    /// Mock session that returns scripted responses in order
    struct ScriptedSession {
        model: Model,
        responses: Mutex<VecDeque<ScriptedResponse>>,
        /// Prompts sent through `send` / `send_with_tools`, shared with the
        /// gateway that created this session
        sent_prompts: Arc<Mutex<Vec<String>>>,
        /// When set, the text of every response is passed to it before the
        /// response is returned, as the Copilot session does with the
        /// observer of a streaming session
        observer: Option<StreamObserver>,
    }

    impl ScriptedSession {
        fn new(
            model: Model,
            responses: Vec<ScriptedResponse>,
            sent_prompts: Arc<Mutex<Vec<String>>>,
        ) -> Self {
            Self {
                model,
                responses: Mutex::new(responses.into()),
                sent_prompts,
                observer: None,
            }
        }

        fn next_response(&self) -> ScriptedResponse {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ScriptedResponse::Text("(no more responses)".to_string()))
        }

        /// Pass the text of a response to the observer, if there is one.
        fn stream(&self, text: &str) {
            if let Some(observer) = &self.observer
                && !text.is_empty()
            {
                observer(text);
            }
        }

        /// Turn the next scripted response into an [`LlmResponse`], streaming
        /// its text first.
        fn next_llm_response(&self) -> Result<LlmResponse, GatewayError> {
            let response = match self.next_response() {
                ScriptedResponse::Text(t) => LlmResponse::from_text(t),
                ScriptedResponse::Response(r) => r,
                ScriptedResponse::Error(e) => return Err(GatewayError::RequestFailed(e)),
                ScriptedResponse::StreamThenError { text, error } => {
                    self.stream(&text);
                    return Err(GatewayError::RequestFailed(error));
                }
            };
            self.stream(&response.text_content());
            Ok(response)
        }
    }

    #[async_trait]
    impl LlmSession for ScriptedSession {
        fn model(&self) -> &Model {
            &self.model
        }

        async fn send(&self, content: &str) -> Result<String, GatewayError> {
            self.sent_prompts.lock().unwrap().push(content.to_string());
            let text = match self.next_response() {
                ScriptedResponse::Text(t) => t,
                ScriptedResponse::Response(r) => r.text_content(),
                ScriptedResponse::Error(e) => return Err(GatewayError::RequestFailed(e)),
                ScriptedResponse::StreamThenError { text, error } => {
                    self.stream(&text);
                    return Err(GatewayError::RequestFailed(error));
                }
            };
            self.stream(&text);
            Ok(text)
        }

        async fn send_with_tools(
            &self,
            content: &str,
            _tools: &[serde_json::Value],
        ) -> Result<LlmResponse, GatewayError> {
            self.sent_prompts.lock().unwrap().push(content.to_string());
            self.next_llm_response()
        }

        async fn send_tool_results(
            &self,
            _results: &[ToolResultMessage],
        ) -> Result<LlmResponse, GatewayError> {
            self.next_llm_response()
        }
    }

    /// Mock gateway that creates ScriptedSessions based on model matching
    struct ScriptedGateway {
        /// Sessions keyed by model name — each key maps to a queue of response sets
        session_queues: Mutex<HashMap<String, VecDeque<Vec<ScriptedResponse>>>>,
        /// Fallback responses for any model not explicitly configured
        fallback_responses: Mutex<VecDeque<Vec<ScriptedResponse>>>,
        /// Track which sessions were created (for test assertions)
        created_sessions: Mutex<Vec<String>>,
        /// Every prompt sent through `send` / `send_with_tools`, in order
        /// (clone the `Arc` before the gateway is moved into a use case)
        sent_prompts: Arc<Mutex<Vec<String>>>,
        /// `(model, system_prompt)` of every session created with a system
        /// prompt, in order
        system_prompts: Arc<Mutex<Vec<(String, String)>>>,
        /// When true, a streaming session passes the text of its responses
        /// to the observer, like a Copilot streaming session. When false
        /// (the default), the observer is ignored, like a Bedrock session.
        stream_to_observer: bool,
    }

    impl ScriptedGateway {
        fn new() -> Self {
            Self {
                session_queues: Mutex::new(HashMap::new()),
                fallback_responses: Mutex::new(VecDeque::new()),
                created_sessions: Mutex::new(Vec::new()),
                sent_prompts: Arc::new(Mutex::new(Vec::new())),
                system_prompts: Arc::new(Mutex::new(Vec::new())),
                stream_to_observer: false,
            }
        }

        /// Add a session script for a specific model
        fn add_session(&mut self, model: &str, responses: Vec<ScriptedResponse>) {
            self.session_queues
                .lock()
                .unwrap()
                .entry(model.to_string())
                .or_default()
                .push_back(responses);
        }

        fn get_session_responses(&self, model: &str) -> Vec<ScriptedResponse> {
            // Try model-specific queue first
            if let Some(queue) = self.session_queues.lock().unwrap().get_mut(model)
                && let Some(responses) = queue.pop_front()
            {
                return responses;
            }
            // Try fallback
            if let Some(responses) = self.fallback_responses.lock().unwrap().pop_front() {
                return responses;
            }
            // Default: return a simple text response
            vec![ScriptedResponse::Text("(default response)".to_string())]
        }
    }

    #[async_trait]
    impl LlmGateway for ScriptedGateway {
        async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
            let model_str = model.to_string();
            self.created_sessions
                .lock()
                .unwrap()
                .push(model_str.clone());
            let responses = self.get_session_responses(&model_str);
            Ok(Box::new(ScriptedSession::new(
                model.clone(),
                responses,
                Arc::clone(&self.sent_prompts),
            )))
        }

        async fn create_session_with_system_prompt(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.system_prompts
                .lock()
                .unwrap()
                .push((model.to_string(), system_prompt.to_string()));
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
            observer: StreamObserver,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            if !self.stream_to_observer {
                return self
                    .create_session_with_system_prompt(model, system_prompt)
                    .await;
            }
            self.system_prompts
                .lock()
                .unwrap()
                .push((model.to_string(), system_prompt.to_string()));
            let model_str = model.to_string();
            self.created_sessions
                .lock()
                .unwrap()
                .push(model_str.clone());
            let mut session = ScriptedSession::new(
                model.clone(),
                self.get_session_responses(&model_str),
                Arc::clone(&self.sent_prompts),
            );
            session.observer = Some(observer);
            Ok(Box::new(session))
        }

        async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
            Ok(vec![Model::ClaudeSonnet45])
        }
    }

    /// Mock tool executor that records calls and returns success
    struct MockToolExecutor {
        spec: ToolSpec,
        calls: Mutex<Vec<String>>,
    }

    impl MockToolExecutor {
        fn new() -> Self {
            let spec = ToolSpec::new()
                .register(ToolDefinition::new(
                    "read_file",
                    "Read a file",
                    quorum_domain::RiskLevel::Low,
                ))
                .register(ToolDefinition::new(
                    "write_file",
                    "Write a file",
                    quorum_domain::RiskLevel::High,
                ));
            Self {
                spec,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ToolExecutorPort for MockToolExecutor {
        fn tool_spec(&self) -> &ToolSpec {
            &self.spec
        }

        async fn execute(&self, call: &ToolCall) -> ToolResult {
            self.calls.lock().unwrap().push(call.tool_name.clone());
            ToolResult::success(&call.tool_name, "ok")
        }

        fn execute_sync(&self, call: &ToolCall) -> ToolResult {
            self.calls.lock().unwrap().push(call.tool_name.clone());
            ToolResult::success(&call.tool_name, "ok")
        }
    }

    /// Mock HumanIntervention that returns a pre-configured decision
    struct MockHumanIntervention {
        intervention_decision: Mutex<HumanDecision>,
        execution_confirmation_decision: Mutex<HumanDecision>,
        /// Track how many times each method was called
        intervention_calls: Mutex<usize>,
        execution_confirmation_calls: Mutex<usize>,
    }

    impl MockHumanIntervention {
        fn with_execution_confirmation(decision: HumanDecision) -> Self {
            Self {
                intervention_decision: Mutex::new(HumanDecision::Approve),
                execution_confirmation_decision: Mutex::new(decision),
                intervention_calls: Mutex::new(0),
                execution_confirmation_calls: Mutex::new(0),
            }
        }
    }

    #[async_trait]
    impl HumanInterventionPort for MockHumanIntervention {
        async fn request_intervention(
            &self,
            _request: &str,
            _plan: &Plan,
            _review_history: &[ReviewRound],
        ) -> Result<HumanDecision, HumanInterventionError> {
            *self.intervention_calls.lock().unwrap() += 1;
            Ok(self.intervention_decision.lock().unwrap().clone())
        }

        async fn request_execution_confirmation(
            &self,
            _request: &str,
            _plan: &Plan,
        ) -> Result<HumanDecision, HumanInterventionError> {
            *self.execution_confirmation_calls.lock().unwrap() += 1;
            Ok(self.execution_confirmation_decision.lock().unwrap().clone())
        }
    }

    /// Tracking progress notifier that records phase transitions
    struct TrackingProgress {
        phases: Mutex<Vec<AgentPhase>>,
        execution_confirmation_count: Mutex<usize>,
        /// Every model stream callback with its model, in order
        stream_log: Mutex<Vec<(String, StreamCall)>>,
    }

    /// A model stream callback that [`TrackingProgress`] received.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum StreamCall {
        Start,
        Chunk(String),
        End,
    }

    impl TrackingProgress {
        fn new() -> Self {
            Self {
                phases: Mutex::new(Vec::new()),
                execution_confirmation_count: Mutex::new(0),
                stream_log: Mutex::new(Vec::new()),
            }
        }

        fn has_phase(&self, phase: &AgentPhase) -> bool {
            self.phases.lock().unwrap().contains(phase)
        }

        /// The model's stream callbacks, in order.
        fn stream_calls(&self, model: &Model) -> Vec<StreamCall> {
            let model = model.to_string();
            self.stream_log
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| *m == model)
                .map(|(_, call)| call.clone())
                .collect()
        }

        /// Every chunk sent to the model's stream pane, joined in order.
        fn streamed_text(&self, model: &Model) -> String {
            self.stream_calls(model)
                .into_iter()
                .filter_map(|call| match call {
                    StreamCall::Chunk(chunk) => Some(chunk),
                    _ => None,
                })
                .collect()
        }
    }

    impl AgentProgressNotifier for TrackingProgress {
        fn on_phase_change(&self, phase: &AgentPhase) {
            self.phases.lock().unwrap().push(phase.clone());
        }

        fn on_execution_confirmation_required(&self, _request: &str, _plan: &Plan) {
            *self.execution_confirmation_count.lock().unwrap() += 1;
        }

        fn on_model_stream_start(&self, model: &str, _context: &StreamContext) {
            self.stream_log
                .lock()
                .unwrap()
                .push((model.to_string(), StreamCall::Start));
        }

        fn on_model_stream_chunk(&self, model: &str, chunk: &str) {
            self.stream_log
                .lock()
                .unwrap()
                .push((model.to_string(), StreamCall::Chunk(chunk.to_string())));
        }

        fn on_model_stream_end(&self, model: &str) {
            self.stream_log
                .lock()
                .unwrap()
                .push((model.to_string(), StreamCall::End));
        }
    }

    /// Wraps [`TrackingProgress`] and cancels a [`CancellationToken`] as soon
    /// as the run reaches `trigger_phase`, so tests can deterministically
    /// simulate mid-flight cancellation without relying on timing/sleeps.
    struct CancelOnPhase {
        inner: TrackingProgress,
        token: CancellationToken,
        trigger_phase: AgentPhase,
    }

    impl AgentProgressNotifier for CancelOnPhase {
        fn on_phase_change(&self, phase: &AgentPhase) {
            self.inner.on_phase_change(phase);
            if *phase == self.trigger_phase {
                self.token.cancel();
            }
        }

        fn on_execution_confirmation_required(&self, request: &str, plan: &Plan) {
            self.inner.on_execution_confirmation_required(request, plan);
        }
    }

    /// Helper to create a plan as a ToolUse LlmResponse (Native Tool Use path)
    fn make_plan_response(objective: &str) -> ScriptedResponse {
        let mut input = HashMap::new();
        input.insert("objective".to_string(), serde_json::json!(objective));
        input.insert("reasoning".to_string(), serde_json::json!("test reasoning"));
        input.insert(
            "tasks".to_string(),
            serde_json::json!([
                {
                    "id": "1",
                    "description": "Read file",
                    "tool": "read_file",
                    "args": {"path": "test.txt"},
                    "depends_on": []
                }
            ]),
        );

        ScriptedResponse::Response(LlmResponse {
            content: vec![ContentBlock::ToolUse {
                id: "toolu_plan_001".to_string(),
                name: "create_plan".to_string(),
                input,
            }],
            stop_reason: Some(StopReason::ToolUse),
            model: None,
        })
    }

    /// Helper to create an approving review response. The plan and action
    /// reviews read only the verdict line (#358), so it ends with one.
    fn approve_response() -> String {
        "I APPROVE this plan. It looks good.\n\nVERDICT: APPROVE".to_string()
    }

    /// Builder for configuring and executing flow tests
    struct FlowTestBuilder {
        mode: SessionMode,
        models: ModelConfig,
        policy: AgentPolicy,
        execution: ExecutionParams,
        gateway: ScriptedGateway,
        tool_executor: MockToolExecutor,
        human_intervention: Option<Arc<dyn HumanInterventionPort>>,
        event_publisher: Option<Arc<dyn EventPublisher>>,
    }

    impl FlowTestBuilder {
        /// Solo + Full minimal configuration
        fn solo_full() -> Self {
            let mode = SessionMode {
                consensus_level: ConsensusLevel::Solo,
                phase_scope: PhaseScope::Full,
                strategy: Default::default(),
            };
            let models = ModelConfig {
                exploration: Model::ClaudeHaiku45,
                decision: Model::ClaudeSonnet45,
                review: vec![Model::ClaudeSonnet45],
                ..Default::default()
            };
            let policy = AgentPolicy {
                hil_mode: HilMode::Interactive,
                require_plan_review: true,
                require_final_review: false,
                max_plan_revisions: 3,
                ..Default::default()
            };
            let execution = ExecutionParams {
                max_iterations: 50,
                max_tool_turns: 3,
                max_tool_retries: 2,
                working_dir: None,
                ensemble_session_timeout: None,
                context_budget: quorum_domain::ContextBudget::default(),
                include_home_claude_md: false,
            };
            let mut gateway = ScriptedGateway::new();

            // Context gathering session (exploration model) - ends immediately
            gateway.add_session(
                &Model::ClaudeHaiku45.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Context gathered",
                ))],
            );

            // Planning session (decision model) - returns a plan
            gateway.add_session(
                &Model::ClaudeSonnet45.to_string(),
                vec![make_plan_response("Test plan")],
            );

            // Plan review session (review model) - APPROVE
            gateway.add_session(
                &Model::ClaudeSonnet45.to_string(),
                vec![ScriptedResponse::Text(approve_response())],
            );

            // Execution session (decision model) - simple completion
            gateway.add_session(
                &Model::ClaudeSonnet45.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Task completed successfully",
                ))],
            );

            Self {
                mode,
                models,
                policy,
                execution,
                gateway,
                tool_executor: MockToolExecutor::new(),
                human_intervention: None,
                event_publisher: None,
            }
        }

        /// Solo + PlanOnly minimal configuration
        fn solo_plan_only() -> Self {
            let mut builder = Self::solo_full();
            builder.mode.phase_scope = PhaseScope::PlanOnly;
            builder
        }

        /// Solo + Fast minimal configuration
        fn solo_fast() -> Self {
            let mut builder = Self::solo_full();
            builder.mode.phase_scope = PhaseScope::Fast;
            // Fast skips plan review, so remove the review session
            // and ensure execution session is available
            builder
        }

        /// Ensemble + Fast minimal configuration
        ///
        /// 2 review models (ClaudeHaiku45, ClaudeSonnet45), each gets a planning session.
        /// By default, both return plans — override with `with_ensemble_plan_responses()`.
        fn ensemble_fast() -> Self {
            let mode = SessionMode {
                consensus_level: ConsensusLevel::Ensemble,
                phase_scope: PhaseScope::Fast,
                strategy: Default::default(),
            };
            let models = ModelConfig {
                exploration: Model::ClaudeHaiku45,
                decision: Model::ClaudeSonnet45,
                review: vec![Model::ClaudeHaiku45, Model::ClaudeSonnet45],
                ..Default::default()
            };
            let policy = AgentPolicy {
                hil_mode: HilMode::Interactive,
                require_plan_review: false,
                require_final_review: false,
                max_plan_revisions: 3,
                ..Default::default()
            };
            let execution = ExecutionParams {
                max_iterations: 50,
                max_tool_turns: 3,
                max_tool_retries: 2,
                working_dir: None,
                ensemble_session_timeout: None,
                context_budget: quorum_domain::ContextBudget::default(),
                include_home_claude_md: false,
            };
            let mut gateway = ScriptedGateway::new();

            // Context gathering session (exploration model)
            gateway.add_session(
                &Model::ClaudeHaiku45.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Context gathered",
                ))],
            );

            // Planning sessions for each review model (default: both return plans)
            gateway.add_session(
                &Model::ClaudeHaiku45.to_string(),
                vec![make_plan_response("Plan from Haiku")],
            );
            gateway.add_session(
                &Model::ClaudeSonnet45.to_string(),
                vec![make_plan_response("Plan from Sonnet")],
            );

            // Voting sessions (each model votes on the other's plan)
            gateway.add_session(
                &Model::ClaudeHaiku45.to_string(),
                vec![ScriptedResponse::Text("Score: 7/10".to_string())],
            );
            gateway.add_session(
                &Model::ClaudeSonnet45.to_string(),
                vec![ScriptedResponse::Text("Score: 8/10".to_string())],
            );

            // Execution session (decision model)
            gateway.add_session(
                &Model::ClaudeSonnet45.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Task completed successfully",
                ))],
            );

            Self {
                mode,
                models,
                policy,
                execution,
                gateway,
                tool_executor: MockToolExecutor::new(),
                human_intervention: None,
                event_publisher: None,
            }
        }

        /// Replace ensemble planning responses for all review models
        fn with_ensemble_plan_responses(
            mut self,
            responses: Vec<(Model, ScriptedResponse)>,
        ) -> Self {
            let mut gateway = ScriptedGateway::new();

            // Context gathering session
            gateway.add_session(
                &self.models.exploration.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Context gathered",
                ))],
            );

            // Custom planning sessions for each model
            // For error responses, add two sessions: one for the initial attempt in the
            // JoinSet, and one for the sequential retry (retryable_models backoff).
            for (model, response) in responses {
                match &response {
                    ScriptedResponse::Error(_) => {
                        // Initial attempt session
                        gateway.add_session(&model.to_string(), vec![response.clone()]);
                        // Retry attempt session (same error)
                        gateway.add_session(&model.to_string(), vec![response]);
                    }
                    _ => {
                        gateway.add_session(&model.to_string(), vec![response]);
                    }
                }
            }

            self.gateway = gateway;
            self
        }

        fn with_human_intervention(mut self, intervention: Arc<dyn HumanInterventionPort>) -> Self {
            self.human_intervention = Some(intervention);
            self
        }

        fn with_event_publisher(mut self, publisher: Arc<dyn EventPublisher>) -> Self {
            self.event_publisher = Some(publisher);
            self
        }

        fn with_hil_mode(mut self, hil_mode: HilMode) -> Self {
            self.policy.hil_mode = hil_mode;
            self
        }

        /// Replace planning response with a custom one (for testing parse failures)
        fn with_plan_response(mut self, response: ScriptedResponse) -> Self {
            // Rebuild gateway: context session + custom plan response (Fast skips review)
            let mut gateway = ScriptedGateway::new();

            // Context gathering session
            gateway.add_session(
                &self.models.exploration.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Context gathered",
                ))],
            );

            // Custom planning session
            gateway.add_session(&self.models.decision.to_string(), vec![response]);

            self.gateway = gateway;
            self
        }

        async fn execute(self) -> (Result<RunAgentOutput, RunAgentError>, TrackingProgress) {
            let progress = TrackingProgress::new();
            let gateway = Arc::new(self.gateway);
            let executor = Arc::new(self.tool_executor);

            let mut use_case = RunAgentUseCase::new(gateway, executor, mock_tool_schema());

            if let Some(intervention) = self.human_intervention {
                use_case = use_case.with_human_intervention(intervention);
            }
            if let Some(publisher) = self.event_publisher {
                use_case = use_case.with_event_publisher(publisher);
            }

            let input = RunAgentInput::new(
                "Test request",
                self.mode,
                self.models,
                self.policy,
                self.execution,
            );
            let result = use_case.execute_with_progress(input, &progress).await;

            (result, progress)
        }

        /// Like [`Self::execute`], but wires a [`CancellationToken`] that gets
        /// cancelled as soon as the run reaches `trigger_phase`, simulating a
        /// user-initiated cancellation mid-flight.
        async fn execute_with_cancellation(
            self,
            trigger_phase: AgentPhase,
        ) -> (Result<RunAgentOutput, RunAgentError>, CancelOnPhase) {
            let token = CancellationToken::new();
            let progress = CancelOnPhase {
                inner: TrackingProgress::new(),
                token: token.clone(),
                trigger_phase,
            };
            let gateway = Arc::new(self.gateway);
            let executor = Arc::new(self.tool_executor);

            let mut use_case = RunAgentUseCase::new(gateway, executor, mock_tool_schema())
                .with_cancellation(token);

            if let Some(intervention) = self.human_intervention {
                use_case = use_case.with_human_intervention(intervention);
            }
            if let Some(publisher) = self.event_publisher {
                use_case = use_case.with_event_publisher(publisher);
            }

            let input = RunAgentInput::new(
                "Test request",
                self.mode,
                self.models,
                self.policy,
                self.execution,
            );
            let result = use_case.execute_with_progress(input, &progress).await;

            (result, progress)
        }
    }

    // ==================== Flow Tests ====================

    #[tokio::test]
    async fn test_solo_full_flow_happy_path() {
        let (result, progress) = FlowTestBuilder::solo_full().execute().await;

        let output = result.expect("should succeed");
        assert!(output.success);
        assert_eq!(output.state.phase, AgentPhase::Completed);

        // Verify expected phase transitions
        assert!(progress.has_phase(&AgentPhase::ContextGathering));
        assert!(progress.has_phase(&AgentPhase::Planning));
        assert!(progress.has_phase(&AgentPhase::PlanReview));
        assert!(progress.has_phase(&AgentPhase::Executing));
    }

    #[tokio::test]
    async fn test_cancellation_mid_flight_returns_cancelled_with_partial_state() {
        // Cancel as soon as Context Gathering is reached — this fires before
        // Planning's `check_cancelled` at the top of the phase loop, so the
        // run stops mid-flight instead of completing.
        let (result, progress) = FlowTestBuilder::solo_full()
            .execute_with_cancellation(AgentPhase::ContextGathering)
            .await;

        let error = result.expect_err("run should be cancelled");
        assert!(error.is_cancelled());

        let state = match error {
            RunAgentError::Cancelled(Some(state)) => state,
            RunAgentError::Cancelled(None) => {
                panic!("expected a state snapshot to be attached to the Cancelled error")
            }
            other => panic!("expected RunAgentError::Cancelled, got {:?}", other),
        };

        // The snapshot reflects the mid-flight phase, not a terminal one.
        assert_eq!(state.phase, AgentPhase::ContextGathering);
        assert_ne!(state.phase, AgentPhase::Completed);

        // Planning (and everything after it) never ran.
        assert!(progress.inner.has_phase(&AgentPhase::ContextGathering));
        assert!(!progress.inner.has_phase(&AgentPhase::Planning));
        assert!(!progress.inner.has_phase(&AgentPhase::Executing));
    }

    #[tokio::test]
    async fn test_plan_only_skips_execution() {
        let (result, progress) = FlowTestBuilder::solo_plan_only().execute().await;

        let output = result.expect("should succeed");
        assert!(output.success);
        assert!(output.summary.contains("plan-only"));
        assert!(output.state.plan.is_some());
        assert_eq!(output.state.phase, AgentPhase::Completed);

        // Plan is created but execution never happens
        assert!(progress.has_phase(&AgentPhase::ContextGathering));
        assert!(progress.has_phase(&AgentPhase::Planning));
        // PlanOnly skips both plan review and execution
        assert!(!progress.has_phase(&AgentPhase::PlanReview));
        assert!(!progress.has_phase(&AgentPhase::Executing));
    }

    #[tokio::test]
    async fn test_fast_skips_plan_review() {
        let (result, progress) = FlowTestBuilder::solo_fast().execute().await;

        let output = result.expect("should succeed");
        assert!(output.success);
        assert_eq!(output.state.phase, AgentPhase::Completed);

        // Fast mode: planning happens, review is skipped, execution proceeds
        assert!(progress.has_phase(&AgentPhase::ContextGathering));
        assert!(progress.has_phase(&AgentPhase::Planning));
        assert!(!progress.has_phase(&AgentPhase::PlanReview));
        assert!(progress.has_phase(&AgentPhase::Executing));
    }

    #[tokio::test]
    async fn test_full_includes_plan_review() {
        let (result, progress) = FlowTestBuilder::solo_full().execute().await;

        let output = result.expect("should succeed");
        assert!(output.success);

        // Full mode includes plan review
        assert!(progress.has_phase(&AgentPhase::PlanReview));
    }

    #[tokio::test]
    async fn test_plan_review_publishes_quorum_result_event() {
        use crate::ports::event_publisher::{AppEvent, RecordingEventPublisher};
        use quorum_domain::quorum::QuorumTopic;

        let publisher = Arc::new(RecordingEventPublisher::new());
        let (result, _progress) = FlowTestBuilder::solo_full()
            .with_event_publisher(publisher.clone())
            .execute()
            .await;
        result.expect("should succeed");

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(envelope) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(envelope.api_version, 1);
        assert_eq!(envelope.topic, QuorumTopic::PlanReview);
        assert!(envelope.approved);
        assert_eq!(envelope.votes.len(), 1);
        assert!(envelope.votes[0].is_approve());
    }

    #[tokio::test]
    async fn test_action_review_publishes_quorum_result_event() {
        use crate::ports::event_publisher::{AppEvent, RecordingEventPublisher};
        use quorum_domain::Task;
        use quorum_domain::quorum::{QuorumTopic, VoteVerdict};

        // Two review models: one approves, one fails at the gateway.
        // The failure must surface as a model_error vote without flipping the outcome.
        let mut gateway = ScriptedGateway::new();
        gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Text(approve_response())],
        );
        gateway.add_session(
            &Model::ClaudeHaiku45.to_string(),
            vec![ScriptedResponse::Error("gateway down".to_string())],
        );

        let publisher = Arc::new(RecordingEventPublisher::new());
        let reviewer = super::review::QuorumActionReviewer::new(
            Arc::new(gateway),
            Arc::new(MockToolExecutor::new()),
            None,
            publisher.clone(),
        );

        let task = Task::new("task-1", "Run a risky command");
        let mode = SessionMode {
            consensus_level: ConsensusLevel::Solo,
            phase_scope: PhaseScope::Full,
            strategy: Default::default(),
        };
        let models = ModelConfig {
            review: vec![Model::ClaudeSonnet45, Model::ClaudeHaiku45],
            ..Default::default()
        };
        let state = quorum_domain::AgentState::new(
            "agent-1",
            "Test request",
            mode,
            models.clone(),
            AgentPolicy::default(),
            50,
        );

        use crate::ports::action_reviewer::{ActionReviewer, ReviewDecision};
        let decision = reviewer
            .review_action(
                r#"{"name": "run_command", "arguments": {"command": "rm -rf target"}}"#,
                &task,
                &state,
                &models,
                &NoAgentProgress,
            )
            .await
            .expect("review should succeed");
        assert!(matches!(decision, ReviewDecision::Approved));

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(envelope) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(envelope.topic, QuorumTopic::ActionReview);
        assert!(envelope.approved);
        let target = envelope.target.as_ref().expect("target present");
        assert_eq!(target.task_id.as_deref(), Some("task-1"));
        assert_eq!(target.tool.as_deref(), Some("run_command"));
        // 1 approve + 1 model_error; the error is visible but not in the denominator
        assert_eq!(envelope.votes.len(), 2);
        assert!(
            envelope
                .votes
                .iter()
                .any(|v| v.verdict == VoteVerdict::ModelError)
        );
    }

    // ==================== Plan / Action Review Verdict Tests (#358) ====================

    /// One reviewer response and whether the agent's plan and action reviews
    /// must approve it. Only a `VERDICT: APPROVE` line approves (#358).
    struct VerdictCase {
        name: &'static str,
        response: &'static str,
        approved: bool,
    }

    fn verdict_cases() -> Vec<VerdictCase> {
        vec![
            // The three responses Issue #358 lists: the keyword parser
            // counted each of them as an approval.
            VerdictCase {
                name: "issue example: REVISE next to APPROVE",
                response: "Overall recommendation: REVISE. I would APPROVE once the tests are added.",
                approved: false,
            },
            VerdictCase {
                name: "issue example: APPROVE negated in Japanese",
                response: "この計画は APPROVE できません。\nOverall recommendation: REVISE",
                approved: false,
            },
            VerdictCase {
                name: "issue example: REVISE next to acceptable",
                response: "Overall recommendation: REVISE. The approach is acceptable in \
                           principle, but step 3 deletes files without a backup.",
                approved: false,
            },
            VerdictCase {
                name: "APPROVE verdict line",
                response: "The plan reads only the file the request names.\n\nVERDICT: APPROVE",
                approved: true,
            },
            VerdictCase {
                name: "REJECT verdict line",
                response: "Step 3 deletes files without a backup. Add a backup step \
                           before it.\n\nVERDICT: REJECT",
                approved: false,
            },
            VerdictCase {
                name: "no verdict line",
                response: "Looks good to me. I APPROVE this plan; LGTM.",
                approved: false,
            },
            VerdictCase {
                name: "conflicting verdict lines (APPROVE first)",
                response: "VERDICT: APPROVE\n\nOn second thought, step 2 overwrites the \
                           config.\n\nVERDICT: REJECT",
                approved: false,
            },
            VerdictCase {
                name: "conflicting verdict lines (REJECT first)",
                response: "VERDICT: REJECT\n\nActually the backup exists.\n\nVERDICT: APPROVE",
                approved: false,
            },
            VerdictCase {
                name: "APPROVE in the body, REJECT verdict line",
                response: "I would APPROVE the overall approach and it looks safe, but \
                           it skips the tests.\n\nVERDICT: REJECT",
                approved: false,
            },
            VerdictCase {
                name: "Japanese body, APPROVE verdict line",
                response: "この計画は依頼されたファイルだけを読むので、安全です。\n\nVERDICT: APPROVE",
                approved: true,
            },
            VerdictCase {
                name: "Japanese body, REJECT verdict line",
                response: "手順 3 がバックアップなしでファイルを消すので、承認できません。\n\nVERDICT: REJECT",
                approved: false,
            },
            // #361 review: a verdict line quoted inside a fenced code block
            // is an example, not a vote.
            VerdictCase {
                name: "fenced APPROVE example, closing sentence asks for a change",
                response: "The prompt says to end with a line like:\n\n```\nVERDICT: APPROVE\n```\n\n\
                           This action writes outside the project directory, so it is not \
                           safe. Please change the path before running it.",
                approved: false,
            },
            VerdictCase {
                name: "fenced APPROVE example, REJECT verdict line outside",
                response: "Format example:\n\n```text\nVERDICT: APPROVE\n```\n\n\
                           The path is wrong.\n\nVERDICT: REJECT",
                approved: false,
            },
            VerdictCase {
                name: "fenced REJECT example, APPROVE verdict line outside",
                response: "Had it been unsafe I would write:\n\n```\nVERDICT: REJECT\n```\n\n\
                           It is safe.\n\nVERDICT: APPROVE",
                approved: true,
            },
            // #361 second review: fences the simple tracker misjudges. Only
            // the last non-empty line can decide, so neither is an approval.
            VerdictCase {
                name: "fence after a list marker hides the outside REJECT",
                response: "Format:\n\n- ```\n  VERDICT: APPROVE\n  ```\n\nVERDICT: REJECT",
                approved: false,
            },
            VerdictCase {
                name: "indented marker read as a fence closer",
                response: "```\n    ```\nVERDICT: APPROVE\n```\n\nVERDICT: REJECT",
                approved: false,
            },
            VerdictCase {
                name: "APPROVE verdict line followed by more text",
                response: "Looks fine.\n\nVERDICT: APPROVE\n\nLet me know if you need more.",
                approved: false,
            },
        ]
    }

    /// A plan for the direct `review_plan` calls below.
    fn plan_to_review() -> Plan {
        Plan::new("Read a file", "test reasoning")
            .with_task(quorum_domain::Task::new("1", "Read file").with_tool("read_file"))
    }

    /// Run `review_plan` once, with one reviewer that answers `response`.
    async fn plan_review_with(response: &str) -> quorum_domain::quorum::VoteResult {
        let builder = FlowTestBuilder::solo_full();
        let mut gateway = ScriptedGateway::new();
        gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Text(response.to_string())],
        );
        let use_case = RunAgentUseCase::new(
            Arc::new(gateway),
            Arc::new(MockToolExecutor::new()),
            mock_tool_schema(),
        );
        let input = RunAgentInput::new(
            "Test request",
            builder.mode.clone(),
            builder.models.clone(),
            builder.policy.clone(),
            builder.execution.clone(),
        );
        let mut state = quorum_domain::AgentState::new(
            "agent-1",
            "Test request",
            builder.mode,
            builder.models,
            builder.policy,
            50,
        );
        state.set_plan(plan_to_review());
        use_case
            .review_plan(&input, &state, &NoAgentProgress)
            .await
            .expect("plan review should return a vote result")
    }

    /// Run `review_action` once, with one reviewer that answers `response`.
    async fn action_review_with(response: &str) -> crate::ports::action_reviewer::ReviewDecision {
        use crate::ports::action_reviewer::ActionReviewer;
        use crate::ports::event_publisher::RecordingEventPublisher;

        let builder = FlowTestBuilder::solo_full();
        let mut gateway = ScriptedGateway::new();
        gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Text(response.to_string())],
        );
        let reviewer = super::review::QuorumActionReviewer::new(
            Arc::new(gateway),
            Arc::new(MockToolExecutor::new()),
            None,
            Arc::new(RecordingEventPublisher::new()),
        );
        let state = quorum_domain::AgentState::new(
            "agent-1",
            "Test request",
            builder.mode,
            builder.models.clone(),
            builder.policy,
            50,
        );
        reviewer
            .review_action(
                r#"{"tool": "write_file", "args": {"path": "notes.txt", "content": "hi"}}"#,
                &quorum_domain::Task::new("task-1", "Write notes"),
                &state,
                &builder.models,
                &NoAgentProgress,
            )
            .await
            .expect("action review should return a decision")
    }

    #[tokio::test]
    async fn test_plan_review_reads_only_the_verdict_line() {
        for case in verdict_cases() {
            let result = plan_review_with(case.response).await;
            assert_eq!(
                result.passed, case.approved,
                "plan review, case '{}'",
                case.name
            );
            assert_eq!(result.votes.len(), 1, "case '{}'", case.name);
            let vote = &result.votes[0];
            // An unreadable response is a cast rejection, never a vote left
            // out of the count.
            assert!(vote.is_cast(), "case '{}': vote must be cast", case.name);
            assert_eq!(vote.is_approve(), case.approved, "case '{}'", case.name);
            assert_eq!(vote.reasoning, case.response, "case '{}'", case.name);
            if !case.approved {
                let feedback = result
                    .aggregated_feedback
                    .as_deref()
                    .unwrap_or_else(|| panic!("case '{}': rejection has feedback", case.name));
                assert!(
                    feedback.contains(case.response),
                    "case '{}': feedback must carry the full response, got {:?}",
                    case.name,
                    feedback
                );
            }
        }
    }

    #[tokio::test]
    async fn test_action_review_reads_only_the_verdict_line() {
        use crate::ports::action_reviewer::ReviewDecision;

        for case in verdict_cases() {
            match action_review_with(case.response).await {
                ReviewDecision::Approved => {
                    assert!(case.approved, "action review, case '{}'", case.name)
                }
                ReviewDecision::Rejected(feedback) => {
                    assert!(!case.approved, "action review, case '{}'", case.name);
                    assert!(
                        feedback.contains(case.response),
                        "case '{}': feedback must carry the full response, got {:?}",
                        case.name,
                        feedback
                    );
                }
                ReviewDecision::SkipReview => {
                    panic!("case '{}': review must not be skipped", case.name)
                }
            }
        }
    }

    // #358: plan and action reviews send the verdict-line system prompt; the
    // final review keeps the prompt it had before.
    #[tokio::test]
    async fn test_review_system_prompt_per_review_kind() {
        use super::review::{AGENT_FINAL_REVIEW_SYSTEM_PROMPT, AGENT_REVIEW_SYSTEM_PROMPT};
        use crate::ports::action_reviewer::ActionReviewer;
        use crate::ports::event_publisher::RecordingEventPublisher;

        let builder = FlowTestBuilder::solo_full();
        let sonnet = Model::ClaudeSonnet45.to_string();
        let mut gateway = ScriptedGateway::new();
        gateway.add_session(&sonnet, vec![ScriptedResponse::Text(approve_response())]);
        gateway.add_session(&sonnet, vec![ScriptedResponse::Text(approve_response())]);
        gateway.add_session(&sonnet, vec![ScriptedResponse::Text("SUCCESS".into())]);
        let system_prompts = Arc::clone(&gateway.system_prompts);
        let gateway: Arc<dyn LlmGateway> = Arc::new(gateway);

        let use_case = RunAgentUseCase::new(
            Arc::clone(&gateway),
            Arc::new(MockToolExecutor::new()),
            mock_tool_schema(),
        );
        let reviewer = super::review::QuorumActionReviewer::new(
            Arc::clone(&gateway),
            Arc::new(MockToolExecutor::new()),
            None,
            Arc::new(RecordingEventPublisher::new()),
        );
        let input = RunAgentInput::new(
            "Test request",
            builder.mode.clone(),
            builder.models.clone(),
            builder.policy.clone(),
            builder.execution.clone(),
        );
        let mut state = quorum_domain::AgentState::new(
            "agent-1",
            "Test request",
            builder.mode,
            builder.models.clone(),
            builder.policy,
            50,
        );
        state.set_plan(plan_to_review());

        use_case
            .review_plan(&input, &state, &NoAgentProgress)
            .await
            .expect("plan review");
        reviewer
            .review_action(
                r#"{"tool": "write_file", "args": {"path": "notes.txt"}}"#,
                &quorum_domain::Task::new("task-1", "Write notes"),
                &state,
                &builder.models,
                &NoAgentProgress,
            )
            .await
            .expect("action review");
        use_case
            .final_review(&input, &state, "All tasks done", &NoAgentProgress)
            .await
            .expect("final review");

        let system_prompts = system_prompts.lock().unwrap();
        let sent: Vec<&str> = system_prompts.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(
            sent,
            vec![
                AGENT_REVIEW_SYSTEM_PROMPT,
                AGENT_REVIEW_SYSTEM_PROMPT,
                AGENT_FINAL_REVIEW_SYSTEM_PROMPT,
            ]
        );
    }

    // #358: a rejected plan review response reaches the next planning prompt
    // in full, so the planner sees what the reviewer asked to change.
    #[tokio::test]
    async fn test_rejected_review_response_reaches_plan_revision_prompt() {
        let rejection = "Step 1 reads the wrong file: the request is about config.toml.\n\
                         Read config.toml instead.\n\nVERDICT: REJECT";
        let sonnet = Model::ClaudeSonnet45.to_string();
        let mut builder = FlowTestBuilder::solo_full();
        let mut gateway = ScriptedGateway::new();
        gateway.add_session(
            &Model::ClaudeHaiku45.to_string(),
            vec![ScriptedResponse::Response(LlmResponse::from_text(
                "Context gathered",
            ))],
        );
        gateway.add_session(&sonnet, vec![make_plan_response("First plan")]);
        gateway.add_session(&sonnet, vec![ScriptedResponse::Text(rejection.to_string())]);
        gateway.add_session(&sonnet, vec![make_plan_response("Revised plan")]);
        gateway.add_session(&sonnet, vec![ScriptedResponse::Text(approve_response())]);
        gateway.add_session(
            &sonnet,
            vec![ScriptedResponse::Response(LlmResponse::from_text(
                "Task completed successfully",
            ))],
        );
        let sent_prompts = Arc::clone(&gateway.sent_prompts);
        builder.gateway = gateway;

        let (result, _progress) = builder.execute().await;

        let output = result.expect("should succeed");
        assert!(output.success);
        assert_eq!(
            output.state.plan.as_ref().map(|p| p.objective.as_str()),
            Some("Revised plan")
        );

        let sent_prompts = sent_prompts.lock().unwrap();
        let revision_prompts: Vec<&String> = sent_prompts
            .iter()
            .filter(|p| p.contains("## Previous Plan Feedback"))
            .collect();
        assert_eq!(
            revision_prompts.len(),
            1,
            "exactly one planning prompt carries review feedback"
        );
        assert!(
            revision_prompts[0].contains(rejection),
            "the rejected response must reach the revision prompt in full"
        );
    }

    // #358: a reviewer that keeps answering without a verdict line keeps
    // rejecting the plan; revision stops at `max_plan_revisions` and the plan
    // is not approved, in the default (Interactive, no handler) and in the
    // AutoReject HiL mode.
    #[tokio::test]
    async fn test_plan_reviews_without_verdict_lines_stop_at_revision_limit() {
        use crate::ports::event_publisher::{AppEvent, RecordingEventPublisher};

        // Words the keyword parser counted as an approval, but no verdict line
        let no_verdict = "Looks good to me. I APPROVE this plan; LGTM.";
        let max_plan_revisions = 2;

        for hil_mode in [HilMode::Interactive, HilMode::AutoReject] {
            let sonnet = Model::ClaudeSonnet45.to_string();
            let mut builder = FlowTestBuilder::solo_full().with_hil_mode(hil_mode);
            builder.policy.max_plan_revisions = max_plan_revisions;
            let mut gateway = ScriptedGateway::new();
            gateway.add_session(
                &Model::ClaudeHaiku45.to_string(),
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Context gathered",
                ))],
            );
            for round in 1..=max_plan_revisions {
                gateway.add_session(&sonnet, vec![make_plan_response(&format!("Plan {round}"))]);
                gateway.add_session(&sonnet, vec![ScriptedResponse::Text(no_verdict.into())]);
            }
            // Scripted past the limit: a third round would be approved here.
            gateway.add_session(&sonnet, vec![make_plan_response("Plan past the limit")]);
            gateway.add_session(&sonnet, vec![ScriptedResponse::Text(approve_response())]);
            gateway.add_session(
                &sonnet,
                vec![ScriptedResponse::Response(LlmResponse::from_text(
                    "Task completed successfully",
                ))],
            );
            builder.gateway = gateway;
            let publisher = Arc::new(RecordingEventPublisher::new());

            let (result, progress) = builder
                .with_event_publisher(publisher.clone())
                .execute()
                .await;

            match result {
                Err(RunAgentError::HumanRejected) => {}
                Err(other) => panic!("{hil_mode:?}: expected HumanRejected, got {other:?}"),
                Ok(output) => panic!(
                    "{hil_mode:?}: plan must not be approved, got success={} summary={}",
                    output.success, output.summary
                ),
            }
            assert!(!progress.has_phase(&AgentPhase::Executing), "{hil_mode:?}");

            let events = publisher.events.lock().unwrap();
            assert_eq!(
                events.len(),
                max_plan_revisions,
                "{hil_mode:?}: one plan review per allowed revision, then stop"
            );
            for event in events.iter() {
                let AppEvent::QuorumResult(envelope) = event else {
                    panic!("expected QuorumResult, got {event:?}");
                };
                assert!(!envelope.approved, "{hil_mode:?}");
                assert!(envelope.votes.iter().all(|v| v.is_reject()), "{hil_mode:?}");
            }
        }
    }

    #[tokio::test]
    async fn test_full_execution_confirmation_reject_stops() {
        let mock_hil = Arc::new(MockHumanIntervention::with_execution_confirmation(
            HumanDecision::Reject,
        ));

        let (result, progress) = FlowTestBuilder::solo_full()
            .with_human_intervention(mock_hil.clone())
            .execute()
            .await;

        let output = result.expect("should succeed (graceful stop, not error)");
        assert!(output.success);
        assert!(output.summary.contains("not executed"));

        // Plan review happened but execution did not
        assert!(progress.has_phase(&AgentPhase::PlanReview));
        assert!(!progress.has_phase(&AgentPhase::Executing));
        assert_eq!(output.state.phase, AgentPhase::Completed);

        // Execution confirmation was called
        assert_eq!(*mock_hil.execution_confirmation_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn test_full_execution_confirmation_approve_continues() {
        let mock_hil = Arc::new(MockHumanIntervention::with_execution_confirmation(
            HumanDecision::Approve,
        ));

        let (result, progress) = FlowTestBuilder::solo_full()
            .with_human_intervention(mock_hil.clone())
            .execute()
            .await;

        let output = result.expect("should succeed");
        assert!(output.success);

        // Both plan review and execution happened
        assert!(progress.has_phase(&AgentPhase::PlanReview));
        assert!(progress.has_phase(&AgentPhase::Executing));

        // Execution confirmation was called
        assert_eq!(*mock_hil.execution_confirmation_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn test_fast_skips_execution_confirmation() {
        let mock_hil = Arc::new(MockHumanIntervention::with_execution_confirmation(
            HumanDecision::Reject, // Would reject if called
        ));

        let (result, _progress) = FlowTestBuilder::solo_fast()
            .with_human_intervention(mock_hil.clone())
            .execute()
            .await;

        let output = result.expect("should succeed");
        assert!(output.success);

        // Fast mode never calls execution confirmation
        assert_eq!(*mock_hil.execution_confirmation_calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn test_plan_only_skips_execution_confirmation() {
        let mock_hil = Arc::new(MockHumanIntervention::with_execution_confirmation(
            HumanDecision::Reject,
        ));

        let (result, _progress) = FlowTestBuilder::solo_plan_only()
            .with_human_intervention(mock_hil.clone())
            .execute()
            .await;

        let output = result.expect("should succeed");
        assert!(output.success);

        // PlanOnly never calls execution confirmation
        assert_eq!(*mock_hil.execution_confirmation_calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn test_hil_auto_approve_skips_execution_confirmation_prompt() {
        // With auto_approve hil_mode, execution confirmation should auto-approve
        let (result, _progress) = FlowTestBuilder::solo_full()
            .with_hil_mode(HilMode::AutoApprove)
            .execute()
            .await;

        let output = result.expect("should succeed");
        assert!(output.success);
        assert!(output.state.phase == AgentPhase::Completed);
    }

    // ==================== Plan Parse Failure Flow Tests ====================

    #[tokio::test]
    async fn test_text_response_without_plan_succeeds() {
        // LLM がプラン不要と判断してテキストだけ返した場合、正常終了するべき
        let (result, progress) = FlowTestBuilder::solo_fast()
            .with_plan_response(ScriptedResponse::Text(
                "Hello! How can I help you today?".into(),
            ))
            .execute()
            .await;

        let output = result.expect("should return output (not panic)");
        assert!(
            output.success,
            "Agent should succeed with text-only response, got: {}",
            output.summary
        );
        assert_eq!(output.summary, "Hello! How can I help you today?");
        // Planning should have been attempted
        assert!(progress.has_phase(&AgentPhase::Planning));
        // Execution should NOT have been reached (no plan = no execution)
        assert!(
            !progress.has_phase(&AgentPhase::Executing),
            "Should not reach execution with text-only response"
        );
        // State should be completed
        assert_eq!(output.state.phase, AgentPhase::Completed);
    }

    #[tokio::test]
    async fn test_empty_tasks_native_tool_use_falls_back_to_text() {
        // Native Tool Use で create_plan を呼んだがタスク 0 個の場合、
        // extract_plan_from_response が None → テキストフォールバック
        let mut input = HashMap::new();
        input.insert("objective".to_string(), serde_json::json!("Do something"));
        input.insert("reasoning".to_string(), serde_json::json!("because"));
        input.insert("tasks".to_string(), serde_json::json!([]));

        // ToolUse with empty tasks + text content
        let response = LlmResponse {
            content: vec![
                ContentBlock::Text("I'll help with that.".to_string()),
                ContentBlock::ToolUse {
                    id: "toolu_001".to_string(),
                    name: "create_plan".to_string(),
                    input,
                },
            ],
            stop_reason: Some(StopReason::ToolUse),
            model: None,
        };

        // After extract fails, generate_plan_from_session retries by sending
        // a tool_result error. Provide a second response for that retry —
        // the LLM gives up on tools and responds with text only.
        let mut builder = FlowTestBuilder::solo_fast();
        let mut gateway = ScriptedGateway::new();
        gateway.add_session(
            &builder.models.exploration.to_string(),
            vec![ScriptedResponse::Response(LlmResponse::from_text(
                "Context gathered",
            ))],
        );
        gateway.add_session(
            &builder.models.decision.to_string(),
            vec![
                ScriptedResponse::Response(response),
                // Retry response: LLM gives up on tool use, returns text
                ScriptedResponse::Text("I'll help with that.".to_string()),
            ],
        );
        builder.gateway = gateway;

        let (result, progress) = builder.execute().await;

        let output = result.expect("should return output (not panic)");
        // Empty tasks → extract fails → retry → text fallback → success
        assert!(
            output.success,
            "Agent should succeed with text fallback, got: {}",
            output.summary
        );
        assert_eq!(output.summary, "I'll help with that.");
        assert!(progress.has_phase(&AgentPhase::Planning));
        assert!(!progress.has_phase(&AgentPhase::Executing));
    }

    #[tokio::test]
    async fn test_hil_auto_reject_stops_at_execution_confirmation() {
        let (result, progress) = FlowTestBuilder::solo_full()
            .with_hil_mode(HilMode::AutoReject)
            .execute()
            .await;

        let output = result.expect("should succeed (graceful stop)");
        assert!(output.success);
        assert!(output.summary.contains("not executed"));

        // Execution phase was never entered
        assert!(!progress.has_phase(&AgentPhase::Executing));
    }

    // ==================== Ensemble Planning Flow Tests ====================

    #[tokio::test]
    async fn test_ensemble_all_text_response_synthesized() {
        // 全モデルがテキストのみ返した場合、モデレーター合成で成功するべき
        let mut builder = FlowTestBuilder::ensemble_fast().with_ensemble_plan_responses(vec![
            (
                Model::ClaudeHaiku45,
                ScriptedResponse::Text("Hello! I can help you with that.".into()),
            ),
            (
                Model::ClaudeSonnet45,
                ScriptedResponse::Text("Hi there! What do you need?".into()),
            ),
        ]);

        // Moderator synthesis session (decision_model = ClaudeSonnet45)
        builder.gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Text(
                "Synthesized: Both models offered to help.".into(),
            )],
        );

        let (result, progress) = builder.execute().await;

        let output = result.expect("should succeed via text synthesis");
        assert!(
            output.success,
            "Should succeed with synthesized text response, got: {}",
            output.summary
        );
        assert!(progress.has_phase(&AgentPhase::Planning));
        // No plan should be set — text responses don't generate plans
        assert!(
            output.state.plan.is_none(),
            "No plan should be set for text-only responses"
        );
        assert!(
            output.summary.contains("Synthesized"),
            "Summary should contain synthesized text, got: {}",
            output.summary
        );
    }

    /// Builder where both ensemble models answer with text instead of a plan,
    /// and the moderator synthesizes the two texts.
    fn ensemble_text_responses_builder() -> FlowTestBuilder {
        let mut builder = FlowTestBuilder::ensemble_fast().with_ensemble_plan_responses(vec![
            (
                Model::ClaudeHaiku45,
                ScriptedResponse::Text("Hello! I can help you with that.".into()),
            ),
            (
                Model::ClaudeSonnet45,
                ScriptedResponse::Text("Hi there! What do you need?".into()),
            ),
        ]);
        builder.gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Text(
                "Synthesized: Both models offered to help.".into(),
            )],
        );
        builder
    }

    #[tokio::test]
    async fn test_ensemble_text_response_is_shown_once_when_the_observer_streamed_it() {
        // #359: with a Copilot streaming session the observer already put the
        // text in the model's pane, so the text must not be sent again.
        let mut builder = ensemble_text_responses_builder();
        builder.gateway.stream_to_observer = true;

        let (result, progress) = builder.execute().await;

        result.expect("should succeed via text synthesis");
        assert_eq!(
            progress.streamed_text(&Model::ClaudeHaiku45),
            "Hello! I can help you with that."
        );
        assert_eq!(
            progress.streamed_text(&Model::ClaudeSonnet45),
            "Hi there! What do you need?"
        );
    }

    #[tokio::test]
    async fn test_ensemble_text_response_is_shown_once_without_the_observer() {
        // A provider whose sessions never call the observer (Bedrock): the
        // text sent after the session returns is the only way it is shown.
        let builder = ensemble_text_responses_builder();

        let (result, progress) = builder.execute().await;

        result.expect("should succeed via text synthesis");
        assert_eq!(
            progress.streamed_text(&Model::ClaudeHaiku45),
            "Hello! I can help you with that."
        );
        assert_eq!(
            progress.streamed_text(&Model::ClaudeSonnet45),
            "Hi there! What do you need?"
        );
    }

    /// Builder where ClaudeHaiku45 streams some text and then fails on the
    /// first attempt, and answers with `retry_response` on the retry.
    /// ClaudeSonnet45 returns a plan on the first attempt.
    fn ensemble_stream_then_fail_builder(retry_response: ScriptedResponse) -> FlowTestBuilder {
        let mut builder = FlowTestBuilder::ensemble_fast().with_ensemble_plan_responses(vec![
            (
                Model::ClaudeHaiku45,
                ScriptedResponse::StreamThenError {
                    text: "Partial text from the failed attempt".into(),
                    error: "transport closed".into(),
                },
            ),
            (Model::ClaudeSonnet45, make_plan_response("Sonnet plan")),
        ]);
        // The retry creates a non-streaming session for ClaudeHaiku45.
        builder
            .gateway
            .add_session(&Model::ClaudeHaiku45.to_string(), vec![retry_response]);
        builder.gateway.stream_to_observer = true;
        builder
    }

    /// Assert that the model's output is started over between the failed
    /// attempt's text and the retry's result, and return the retry's chunk.
    fn assert_output_started_over_before_retry_result(progress: &TrackingProgress) -> String {
        let calls = progress.stream_calls(&Model::ClaudeHaiku45);
        let [
            StreamCall::Start,
            StreamCall::Chunk(failed),
            StreamCall::End,
            StreamCall::Start,
            StreamCall::Chunk(retried),
            StreamCall::End,
        ] = calls.as_slice()
        else {
            panic!("unexpected stream calls for the retried model: {calls:?}");
        };
        assert_eq!(failed, "Partial text from the failed attempt");
        retried.clone()
    }

    #[tokio::test]
    async fn test_ensemble_retry_plan_starts_the_output_over() {
        // #359: the failed streaming attempt's text must not stay in the pane
        // in front of the plan the retry returned.
        let builder = ensemble_stream_then_fail_builder(make_plan_response("Haiku retry plan"));

        let (result, progress) = builder.execute().await;

        result.expect("should succeed with the plans");
        let retried = assert_output_started_over_before_retry_result(&progress);
        assert!(
            retried.contains("Haiku retry plan"),
            "the retry's chunk should be the plan summary, got: {retried}"
        );
    }

    #[tokio::test]
    async fn test_ensemble_retry_text_starts_the_output_over() {
        let builder =
            ensemble_stream_then_fail_builder(ScriptedResponse::Text("Text from the retry".into()));

        let (result, progress) = builder.execute().await;

        result.expect("should succeed with the other model's plan");
        let retried = assert_output_started_over_before_retry_result(&progress);
        assert_eq!(retried, "Text from the retry");
    }

    #[tokio::test]
    async fn test_ensemble_partial_plan_success() {
        // 1モデルがプラン、1モデルがテキスト → プランが使われる
        let (result, progress) = FlowTestBuilder::ensemble_fast()
            .with_ensemble_plan_responses(vec![
                (
                    Model::ClaudeHaiku45,
                    ScriptedResponse::Text("I don't think we need a plan for this.".into()),
                ),
                (Model::ClaudeSonnet45, make_plan_response("Sonnet's plan")),
            ])
            .execute()
            .await;

        let output = result.expect("should succeed with partial plan");
        assert!(
            output.success,
            "Ensemble should succeed when at least one model returns a plan, got: {}",
            output.summary
        );
        // Plan should have been set (the one that succeeded)
        assert!(
            output.state.plan.is_some(),
            "Plan should be set from the successful model"
        );
        assert!(progress.has_phase(&AgentPhase::Planning));
        // With Fast mode, execution should proceed
        assert!(progress.has_phase(&AgentPhase::Executing));
    }

    #[tokio::test]
    async fn test_ensemble_all_models_fail_falls_back_to_solo() {
        // 全モデルがエラー → Solo フォールバック → Solo で成功
        let mut builder = FlowTestBuilder::ensemble_fast().with_ensemble_plan_responses(vec![
            (
                Model::ClaudeHaiku45,
                ScriptedResponse::Error("API error".into()),
            ),
            (
                Model::ClaudeSonnet45,
                ScriptedResponse::Error("API error".into()),
            ),
        ]);

        // Solo fallback needs a planning session for decision_model
        builder.gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![make_plan_response("Solo fallback plan")],
        );
        // Solo execution session
        builder.gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Response(LlmResponse::from_text(
                "Task completed",
            ))],
        );

        let (result, progress) = builder.execute().await;

        let output = result.expect("should succeed via solo fallback");
        assert!(
            output.success,
            "Should succeed via solo fallback when ensemble fails, got: {}",
            output.summary
        );
        assert!(progress.has_phase(&AgentPhase::Planning));
        assert!(
            output.state.plan.is_some(),
            "Plan should be set from solo fallback"
        );
    }

    #[tokio::test]
    async fn test_ensemble_and_solo_both_fail_returns_error() {
        // 全 ensemble モデルがエラー + Solo もエラー → 失敗
        let mut builder = FlowTestBuilder::ensemble_fast().with_ensemble_plan_responses(vec![
            (
                Model::ClaudeHaiku45,
                ScriptedResponse::Error("API error".into()),
            ),
            (
                Model::ClaudeSonnet45,
                ScriptedResponse::Error("API error".into()),
            ),
        ]);

        // Solo fallback also fails
        builder.gateway.add_session(
            &Model::ClaudeSonnet45.to_string(),
            vec![ScriptedResponse::Error("Solo also failed".into())],
        );

        let (result, _progress) = builder.execute().await;

        let output = result.expect("should return output (not panic)");
        assert!(
            !output.success,
            "Should fail when both ensemble and solo fail"
        );
    }

    // ==================== ~/.claude/CLAUDE.md (#367) ====================

    use crate::config::QuorumConfig;
    use crate::ports::config_accessor::{ConfigAccessorPort, ConfigValue};
    use quorum_domain::{KnownContextFile, LoadedContextFile, USER_GLOBAL_INSTRUCTIONS_HEADING};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HOME_MARKER: &str = "MARKER-HOME-CLAUDE-MD-367";
    const PLANNING_PROMPT_MARK: &str = "Create a detailed plan to accomplish the user's request.";
    const EXPLORATION_PROMPT_MARK: &str =
        "Gather context about the project to understand its structure before planning.";

    /// Context loader double: fixed project files, and a home file it hands
    /// out (and counts) only when asked for it through `load_home_claude_md`.
    struct HomeAwareContextLoader {
        project_files: Vec<LoadedContextFile>,
        home_reads: AtomicUsize,
    }

    impl HomeAwareContextLoader {
        fn new(project_files: Vec<LoadedContextFile>) -> Self {
            Self {
                project_files,
                home_reads: AtomicUsize::new(0),
            }
        }

        fn home_reads(&self) -> usize {
            self.home_reads.load(Ordering::SeqCst)
        }
    }

    impl ContextLoaderPort for HomeAwareContextLoader {
        fn load_known_files(&self, _project_root: &Path) -> Vec<LoadedContextFile> {
            self.project_files.clone()
        }

        fn load_home_claude_md(&self) -> Option<LoadedContextFile> {
            self.home_reads.fetch_add(1, Ordering::SeqCst);
            Some(LoadedContextFile::new(
                KnownContextFile::ClaudeMdGlobal,
                "/home/user/.claude/CLAUDE.md",
                HOME_MARKER,
            ))
        }

        fn context_file_exists(&self, _project_root: &Path) -> bool {
            false
        }

        fn write_context_file(&self, _project_root: &Path, _content: &str) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The prompt section the home file must appear in.
    fn home_section() -> String {
        format!("{USER_GLOBAL_INSTRUCTIONS_HEADING}:\n{HOME_MARKER}")
    }

    /// Solo + PlanOnly config with a working dir, so Stage 1 loads files.
    fn plan_only_config() -> QuorumConfig {
        let mut config = QuorumConfig::default().with_working_dir("/project");
        config
            .config_set(
                "agent.phase_scope",
                ConfigValue::String("plan-only".to_string()),
            )
            .unwrap();
        config
    }

    fn planning_prompts(sent_prompts: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        sent_prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(PLANNING_PROMPT_MARK))
            .cloned()
            .collect()
    }

    fn exploration_prompt_count(sent_prompts: &Arc<Mutex<Vec<String>>>) -> usize {
        sent_prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(EXPLORATION_PROMPT_MARK))
            .count()
    }

    /// #367: context gathering asks the loader for the home file only when
    /// `context.home_claude_md` is true, and only then does the file reach
    /// the planning prompt, under its own heading.
    #[tokio::test]
    async fn test_home_claude_md_is_read_only_when_key_is_true() {
        for include in [false, true] {
            let gateway = ScriptedGateway::new();
            let sent_prompts = Arc::clone(&gateway.sent_prompts);
            let loader = Arc::new(HomeAwareContextLoader::new(vec![]));
            let use_case = RunAgentUseCase::with_context_loader(
                Arc::new(gateway),
                Arc::new(MockToolExecutor::new()),
                mock_tool_schema(),
                loader.clone(),
            );
            let mut config = plan_only_config();
            config
                .config_set("context.home_claude_md", ConfigValue::Boolean(include))
                .unwrap();

            let output = use_case
                .execute_with_progress(
                    config.to_agent_input("Test request"),
                    &TrackingProgress::new(),
                )
                .await
                .expect("should succeed");
            assert!(output.success);

            assert_eq!(
                loader.home_reads(),
                usize::from(include),
                "include={include}"
            );
            let planning = planning_prompts(&sent_prompts);
            assert_eq!(planning.len(), 1);
            assert_eq!(
                planning[0].contains(HOME_MARKER),
                include,
                "include={include}"
            );
            assert_eq!(
                planning[0].contains(&home_section()),
                include,
                "include={include}"
            );
            if !include {
                assert!(
                    sent_prompts
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|p| !p.contains(HOME_MARKER)),
                    "by default the home file reaches no prompt"
                );
            }
        }
    }

    /// #367: with one use case and one config, switching the key
    /// false -> true -> false between runs makes each run read the home file
    /// according to the value at that time.
    #[tokio::test]
    async fn test_home_claude_md_follows_key_value_at_each_run() {
        let gateway = ScriptedGateway::new();
        let sent_prompts = Arc::clone(&gateway.sent_prompts);
        let loader = Arc::new(HomeAwareContextLoader::new(vec![]));
        let use_case = RunAgentUseCase::with_context_loader(
            Arc::new(gateway),
            Arc::new(MockToolExecutor::new()),
            mock_tool_schema(),
            loader.clone(),
        );
        let mut config = plan_only_config();

        let mut expected_reads = 0;
        for (run, include) in [false, true, false].into_iter().enumerate() {
            config
                .config_set("context.home_claude_md", ConfigValue::Boolean(include))
                .unwrap();
            use_case
                .execute_with_progress(
                    config.to_agent_input("Test request"),
                    &TrackingProgress::new(),
                )
                .await
                .expect("should succeed");

            expected_reads += usize::from(include);
            assert_eq!(loader.home_reads(), expected_reads, "run {run}");
            let planning = planning_prompts(&sent_prompts);
            assert_eq!(planning.len(), run + 1);
            assert_eq!(
                planning[run].contains(&home_section()),
                include,
                "run {run} (include={include})"
            );
        }
    }

    /// #367: with only the home file and the key true, the context is not
    /// sufficient, so exploration runs; the planning prompt after exploration
    /// still carries the home file under its own heading, after what
    /// exploration found.
    #[tokio::test]
    async fn test_home_claude_md_alone_does_not_skip_exploration_and_survives_it() {
        let mut gateway = ScriptedGateway::new();
        let mut glob_input = HashMap::new();
        glob_input.insert("pattern".to_string(), serde_json::json!("**/*.toml"));
        let config = {
            let mut config = plan_only_config();
            config
                .config_set("context.home_claude_md", ConfigValue::Boolean(true))
                .unwrap();
            config
        };
        // Exploration: one glob_search call, then a final text answer
        gateway.add_session(
            &config.models().exploration.to_string(),
            vec![
                ScriptedResponse::Response(LlmResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "toolu_ctx_001".to_string(),
                        name: "glob_search".to_string(),
                        input: glob_input,
                    }],
                    stop_reason: Some(StopReason::ToolUse),
                    model: None,
                }),
                ScriptedResponse::Response(LlmResponse::from_text("Explored")),
            ],
        );
        let sent_prompts = Arc::clone(&gateway.sent_prompts);
        let loader = Arc::new(HomeAwareContextLoader::new(vec![]));
        let use_case = RunAgentUseCase::with_context_loader(
            Arc::new(gateway),
            Arc::new(MockToolExecutor::new()),
            mock_tool_schema(),
            loader.clone(),
        );

        let output = use_case
            .execute_with_progress(
                config.to_agent_input("Test request"),
                &TrackingProgress::new(),
            )
            .await
            .expect("should succeed");
        assert!(output.success);

        assert_eq!(loader.home_reads(), 1);
        assert_eq!(
            exploration_prompt_count(&sent_prompts),
            1,
            "the home file alone must not skip exploration"
        );
        let planning = planning_prompts(&sent_prompts);
        assert_eq!(planning.len(), 1);
        let explored_at = planning[0]
            .find("## glob_search")
            .expect("the planning prompt carries what exploration found");
        let section_at = planning[0]
            .find(&home_section())
            .expect("the home file survives exploration under its own heading");
        assert!(explored_at < section_at);
        assert!(!planning[0].contains("Primary Context:"));
    }

    /// #367: without a working directory, the home file is still read when
    /// the key is true (and only then), and reaches the planning prompt.
    #[tokio::test]
    async fn test_home_claude_md_is_read_without_working_dir() {
        for include in [false, true] {
            let gateway = ScriptedGateway::new();
            let sent_prompts = Arc::clone(&gateway.sent_prompts);
            let loader = Arc::new(HomeAwareContextLoader::new(vec![]));
            let use_case = RunAgentUseCase::with_context_loader(
                Arc::new(gateway),
                Arc::new(MockToolExecutor::new()),
                mock_tool_schema(),
                loader.clone(),
            );
            let mut config = plan_only_config();
            config.execution_mut().working_dir = None;
            config
                .config_set("context.home_claude_md", ConfigValue::Boolean(include))
                .unwrap();

            use_case
                .execute_with_progress(
                    config.to_agent_input("Test request"),
                    &TrackingProgress::new(),
                )
                .await
                .expect("should succeed");

            assert_eq!(
                loader.home_reads(),
                usize::from(include),
                "include={include}"
            );
            let planning = planning_prompts(&sent_prompts);
            assert_eq!(planning.len(), 1);
            assert_eq!(
                planning[0].contains(&home_section()),
                include,
                "include={include}"
            );
        }
    }

    /// #367: a project `CLAUDE.md` stays the primary context and still skips
    /// exploration when the key is true; the home file is added under its own
    /// heading, not under `Primary Context:`.
    #[tokio::test]
    async fn test_project_claude_md_still_skips_exploration_with_home_claude_md() {
        let gateway = ScriptedGateway::new();
        let sent_prompts = Arc::clone(&gateway.sent_prompts);
        let loader = Arc::new(HomeAwareContextLoader::new(vec![LoadedContextFile::new(
            KnownContextFile::ClaudeMdLocal,
            "/project/CLAUDE.md",
            "Project instructions",
        )]));
        let use_case = RunAgentUseCase::with_context_loader(
            Arc::new(gateway),
            Arc::new(MockToolExecutor::new()),
            mock_tool_schema(),
            loader.clone(),
        );
        let mut config = plan_only_config();
        config
            .config_set("context.home_claude_md", ConfigValue::Boolean(true))
            .unwrap();

        use_case
            .execute_with_progress(
                config.to_agent_input("Test request"),
                &TrackingProgress::new(),
            )
            .await
            .expect("should succeed");

        assert_eq!(exploration_prompt_count(&sent_prompts), 0);
        let planning = planning_prompts(&sent_prompts);
        assert_eq!(planning.len(), 1);
        let primary_at = planning[0]
            .find("Primary Context:\nProject instructions")
            .expect("the project CLAUDE.md is the primary context");
        let section_at = planning[0].find(&home_section()).unwrap();
        assert!(primary_at < section_at);
        assert!(!planning[0][primary_at..section_at].contains(HOME_MARKER));
    }
}
