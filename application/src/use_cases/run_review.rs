//! Run Review use case (#300, RFC Discussion #304 D2)
//!
//! Headless multi-model Quorum review of a diff/PR: reuses
//! `run_agent::review::query_model_for_review` for the per-model vote phase,
//! and the `RunQuorumUseCase::phase_synthesis` pattern (moderator synthesizes
//! votes + feedback into one review) for the synthesis phase. Read-only, with no HiL.
//!
//! Tools (#388): by default (`review.tools = none`) each vote is one request
//! in a text-only session that sees only the review material. With
//! `review.tools = read`, each voting model may first read the repository
//! with the read-only tools of the executor that carry the review-read mark
//! ([`ReviewReadTools`], #402; by default `read_file`, `glob_search` and
//! `grep_search`) in a session that may use only those tools, and gets
//! [`ReviewPromptTemplate::review_tools_system`] instead of `review_system`;
//! see [`read_tools`] for the tool loop and what happens at its turn limit.
//! The moderator never gets tools. The review still does not use
//! `ExecutionParams`: the tool turn limit is
//! [`RunReviewInput::max_tool_turns`].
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
//!
//! Timeouts (#405): the votes and the moderator each have a time limit, so a
//! review always returns within `vote_timeout + VOTE_TIMEOUT_GRACE +
//! synthesis_timeout` ([`RunReviewInput::vote_timeout`],
//! [`VOTE_TIMEOUT_GRACE`], [`RunReviewInput::synthesis_timeout`]; config keys
//! `review.vote_timeout_secs` and `review.synthesis_timeout_secs`).
//!
//! - Every vote task gets the same deadline, set once before the tasks are
//!   spawned, and stops itself at it (`tokio::time::timeout_at` inside the
//!   task; for a vote with read tools, around its tool loop, so the calls
//!   made before the deadline stay in its tool report). A vote that stops at
//!   the deadline is a `timed_out` vote: recorded, not cast, so it counts
//!   against the quorum floor like a model error. The deadline covers the
//!   whole vote: session creation, every tool turn and every tool run.
//! - As a safety net, the loop that collects the votes stops waiting
//!   [`VOTE_TIMEOUT_GRACE`] after the deadline, aborts the tasks still
//!   running (a task that never yields to its timer, e.g. stuck in a
//!   blocking call) and records their models as `timed_out`.
//! - Once the votes meet the quorum floor, the review returns the votes and
//!   the tally whatever becomes of the moderator: when the moderator's
//!   session cannot be created, its answer fails, or it does not answer
//!   within the synthesis timeout, the output has no synthesis and
//!   [`RunReviewOutput::synthesis_error`] says why.
//! - A timed-out session is dropped, nothing more: no request to stop it is
//!   sent to the provider.

mod read_tools;

pub use read_tools::{
    CUT_OFF_NOTE, DEFAULT_REVIEW_MAX_TOOL_TURNS, MAX_CALLS_AFTER_LIMIT, NO_FINAL_ANSWER_NOTE,
    ReviewReadTools, TOOL_LIMIT_NOTE,
};

use super::run_agent::review::query_model_for_review;
use crate::ports::agent_progress::AgentProgressNotifier;
use crate::ports::event_publisher::{AppEvent, EventPublisher, NoEventPublisher};
use crate::ports::llm_gateway::{GatewayError, LlmGateway};
use crate::ports::tool_executor::ToolExecutorPort;
use crate::ports::tool_schema::ToolSchemaPort;
use quorum_domain::quorum::{
    QuorumResultPayload, QuorumTopic, ReviewQuorum, ReviewTools, ReviewVerdict, Vote, VoteResult,
    VoteToolReport, parse_review_verdict,
};
use quorum_domain::{Model, ModelConfig, ReviewPromptTemplate, SynthesisResult};
use read_tools::{not_final_reasoning, query_model_for_review_with_read_tools};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Default of `review.vote_timeout_secs` (#405): how long the review waits
/// for the votes, counted from when the vote tasks are spawned.
pub const DEFAULT_REVIEW_VOTE_TIMEOUT_SECS: u64 = 300;

/// Default of `review.synthesis_timeout_secs` (#405): how long the review
/// waits for the moderator (session creation and answer).
pub const DEFAULT_REVIEW_SYNTHESIS_TIMEOUT_SECS: u64 = 90;

/// How long after the vote deadline the review still waits for a vote task
/// that has not stopped by itself before it aborts the task (#405). A
/// constant, not a setting: a task normally stops at the deadline.
pub const VOTE_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// `timeout` as written in a vote's reasoning and in the moderator's error:
/// whole seconds as `N seconds`, anything finer as a `Duration`.
fn describe_timeout(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        format!("{} seconds", timeout.as_secs())
    } else {
        format!("{:?}", timeout)
    }
}

/// `now + timeout`, without panicking on any input: about 30 years ahead
/// when that overflows (a huge `review.vote_timeout_secs`), so a large value
/// waits long; and `now` itself when that overflows too (`now` near the
/// largest `Instant`, as the safety net's deadline after a vote deadline
/// there can be). Never earlier than `now`.
fn deadline_after(now: Instant, timeout: Duration) -> Instant {
    now.checked_add(timeout)
        .or_else(|| now.checked_add(Duration::from_secs(86_400 * 365 * 30)))
        .unwrap_or(now)
}

/// The reasoning of a vote that did not answer within `vote_timeout` (#405).
fn timed_out_reasoning(vote_timeout: Duration) -> String {
    format!(
        "[copilot-quorum] This vote timed out: the model did not answer within {} \
         (review.vote_timeout_secs). It is not counted as a vote.",
        describe_timeout(vote_timeout)
    )
}

/// Errors that can occur during a headless review
#[derive(Error, Debug)]
pub enum RunReviewError {
    #[error("No review models configured")]
    NoModels,
    #[error("Gateway error: {0}")]
    GatewayError(#[from] GatewayError),
    #[error("Cancelled")]
    Cancelled,
    /// `review.tools = read` was given to a use case built without the tool
    /// executor and schema ports ([`RunReviewUseCase::with_tools`]).
    #[error(
        "review.tools = read needs the tool executor and tool schema, but the review was built without them"
    )]
    ReadToolsNotWired,
    /// `review.tools = read`, but no tool of the tool executor carries the
    /// review-read mark (#402): the review does not fall back to one
    /// without tools.
    #[error(
        "review.tools = read needs at least one tool marked for review votes, but the tool executor has none"
    )]
    NoReviewReadTools,
    /// `review.tools = read`, and a tool that carries the review-read mark
    /// has the risk level `high` (#402): the vote loop would run it without
    /// looking at its risk level or asking anyone.
    #[error(
        "review.tools = read cannot give the voting models the tool '{0}': it is marked for review votes, but its risk level is high"
    )]
    HighRiskReviewReadTool(String),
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
    /// Tools the voting models may use (`review.tools`, #388)
    pub tools: ReviewTools,
    /// Tool turn limit of a vote with read tools (#388): `review.max_tool_turns`
    /// (passed by `execute_review`); not read from `ExecutionParams`
    pub max_tool_turns: usize,
    /// How long the review waits for the votes (#405):
    /// `review.vote_timeout_secs`. Every vote shares one deadline, this long
    /// after the vote tasks are spawned.
    pub vote_timeout: Duration,
    /// How long the review waits for the moderator, session creation
    /// included (#405): `review.synthesis_timeout_secs`
    pub synthesis_timeout: Duration,
}

impl RunReviewInput {
    pub fn new(material: impl Into<String>, models: ModelConfig) -> Self {
        Self {
            material: material.into(),
            models,
            quorum: ReviewQuorum::default(),
            tools: ReviewTools::default(),
            max_tool_turns: DEFAULT_REVIEW_MAX_TOOL_TURNS,
            vote_timeout: Duration::from_secs(DEFAULT_REVIEW_VOTE_TIMEOUT_SECS),
            synthesis_timeout: Duration::from_secs(DEFAULT_REVIEW_SYNTHESIS_TIMEOUT_SECS),
        }
    }

    pub fn with_quorum(mut self, quorum: ReviewQuorum) -> Self {
        self.quorum = quorum;
        self
    }

    pub fn with_tools(mut self, tools: ReviewTools) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_max_tool_turns(mut self, max_tool_turns: usize) -> Self {
        self.max_tool_turns = max_tool_turns;
        self
    }

    pub fn with_vote_timeout(mut self, vote_timeout: Duration) -> Self {
        self.vote_timeout = vote_timeout;
        self
    }

    pub fn with_synthesis_timeout(mut self, synthesis_timeout: Duration) -> Self {
        self.synthesis_timeout = synthesis_timeout;
        self
    }
}

/// What a vote with read tools needs, shared by the vote tasks.
struct ReadToolsVote {
    tool_executor: Arc<dyn ToolExecutorPort>,
    tools: ReviewReadTools,
    system_prompt: String,
    max_tool_turns: usize,
}

/// How the vote tasks query their model.
#[derive(Clone)]
enum VotePath {
    /// `review.tools = none`: [`query_model_for_review`].
    TextOnly,
    /// `review.tools = read`: [`query_model_for_review_with_read_tools`].
    ReadTools(Arc<ReadToolsVote>),
}

/// `vote` with the tool report of a vote with read tools (#396), if it has
/// one. A vote whose task died (panic) has no report: the report was inside
/// the task.
fn with_tool_report(vote: Vote, tool_report: Option<VoteToolReport>) -> Vote {
    match tool_report {
        Some(report) => vote.with_tool_report(report),
        None => vote,
    }
}

/// What a vote task got from its model.
pub(crate) enum VoteAnswer {
    /// The model's answer, read for its verdict line by
    /// [`parse_review_verdict`].
    Final(String),
    /// A vote with read tools that was stopped because the model kept
    /// calling tools after the tool turn limit (see [`read_tools`]). The
    /// text is the last one the model wrote before that, while it was still
    /// calling tools: it is not the model's final answer, so the vote is
    /// `no_verdict` whatever the text says.
    CutOff(String),
    /// A vote with read tools whose model, after calling tools, ended its
    /// turn with a response that has no text. The text is the last one the
    /// model wrote before that (empty if it wrote none); like the text of
    /// [`Self::CutOff`] it came with a tool call, so the vote is `no_verdict`
    /// whatever the text says.
    NoFinalAnswer(String),
    /// The vote did not finish by the vote deadline (#405); the vote is
    /// `timed_out`. Any text the model wrote before is not kept.
    TimedOut,
}

/// Output of a completed review
///
/// `approved` is only ever `true` when `quorum_met` is `true`. Once the
/// votes meet the quorum floor, the output carries the votes and the tally
/// whatever becomes of the moderator (#405): `synthesis` is present only
/// when `quorum_met` is `true` and the moderator answered within the
/// synthesis timeout; when `quorum_met` is `true` and there is no
/// synthesis, `synthesis_error` says why.
#[derive(Debug, Clone)]
pub struct RunReviewOutput {
    /// Whether the quorum approved (quorum met and majority of cast votes approve)
    pub approved: bool,
    /// Whether enough configured review models cast a vote (#339)
    pub quorum_met: bool,
    /// All individual votes (including model_error / no_verdict / timed_out)
    pub votes: Vec<Vote>,
    /// The moderator's synthesized review (`None` when the quorum was not
    /// met, or when the moderator gave no synthesis — see `synthesis_error`)
    pub synthesis: Option<SynthesisResult>,
    /// Why there is no synthesis although the quorum was met (#405): the
    /// moderator timed out, or its session or answer failed. `None` otherwise.
    pub synthesis_error: Option<String>,
    /// The tools the voting models were given (`RunReviewInput::tools`, #388)
    pub review_tools: ReviewTools,
    /// The names of the tools the voting models were given, in the order
    /// they were given ([`ReviewReadTools::names`]); empty with
    /// `review.tools = none` (#402)
    pub review_tool_names: Vec<String>,
}

/// Use case for running a headless PR/diff review
#[derive(Clone)]
pub struct RunReviewUseCase {
    gateway: Arc<dyn LlmGateway>,
    event_publisher: Arc<dyn EventPublisher>,
    cancellation_token: Option<CancellationToken>,
    tool_executor: Option<Arc<dyn ToolExecutorPort>>,
    tool_schema: Option<Arc<dyn ToolSchemaPort>>,
    /// [`VOTE_TIMEOUT_GRACE`]; shorter only in tests of the safety net.
    vote_timeout_grace: Duration,
}

impl RunReviewUseCase {
    pub fn new(gateway: Arc<dyn LlmGateway>) -> Self {
        Self {
            gateway,
            event_publisher: Arc::new(NoEventPublisher),
            cancellation_token: None,
            tool_executor: None,
            tool_schema: None,
            vote_timeout_grace: VOTE_TIMEOUT_GRACE,
        }
    }

    /// Replace [`VOTE_TIMEOUT_GRACE`], so a test of the safety net that
    /// runs on the real clock does not wait 5 seconds.
    #[cfg(test)]
    pub(crate) fn with_vote_timeout_grace(mut self, grace: Duration) -> Self {
        self.vote_timeout_grace = grace;
        self
    }

    /// Give the review the ports a vote with read tools needs
    /// (`review.tools = read`, #388). Without them, a review with
    /// `review.tools = read` fails with [`RunReviewError::ReadToolsNotWired`].
    pub fn with_tools(
        mut self,
        tool_executor: Arc<dyn ToolExecutorPort>,
        tool_schema: Arc<dyn ToolSchemaPort>,
    ) -> Self {
        self.tool_executor = Some(tool_executor);
        self.tool_schema = Some(tool_schema);
        self
    }

    /// How the vote tasks of `input` query their model. Fails, before any
    /// model is queried, when `review.tools = read` cannot be honoured: a
    /// review with read tools never falls back to one without them. The
    /// tools of a vote with read tools are built here, once per review
    /// ([`ReviewReadTools::from_spec`], #402).
    fn vote_path(&self, input: &RunReviewInput) -> Result<VotePath, RunReviewError> {
        match input.tools {
            ReviewTools::None => Ok(VotePath::TextOnly),
            ReviewTools::Read => {
                let (Some(tool_executor), Some(tool_schema)) =
                    (&self.tool_executor, &self.tool_schema)
                else {
                    return Err(RunReviewError::ReadToolsNotWired);
                };
                let tools =
                    ReviewReadTools::from_spec(tool_executor.tool_spec(), tool_schema.as_ref())?;
                let names: Vec<&str> = tools.names().collect();
                let system_prompt = ReviewPromptTemplate::review_tools_system(&names);
                Ok(VotePath::ReadTools(Arc::new(ReadToolsVote {
                    tool_executor: Arc::clone(tool_executor),
                    tools,
                    system_prompt,
                    max_tool_turns: input.max_tool_turns,
                })))
            }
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
        let vote_path = self.vote_path(&input)?;
        // The names the result reports (#402): the tools the votes are
        // given, from the same list as their schemas.
        let review_tool_names: Vec<String> = match &vote_path {
            VotePath::TextOnly => Vec::new(),
            VotePath::ReadTools(read) => read.tools.names().map(str::to_string).collect(),
        };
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

        // One deadline for every vote (#405): each task stops itself at it.
        let vote_deadline = deadline_after(Instant::now(), input.vote_timeout);

        let mut join_set = JoinSet::new();
        // Task id -> model of the tasks that have not ended yet, so a task
        // that dies (panic) still leaves a `model_error` vote for its model,
        // and a task still running at the safety net a `timed_out` vote:
        // `votes` then always holds exactly one vote per distinct configured
        // model (#339, #405).
        let mut task_models: HashMap<tokio::task::Id, Model> = HashMap::new();
        for model in &models {
            let gateway = Arc::clone(&self.gateway);
            let task_model = model.clone();
            let prompt = prompt.clone();
            let vote_path = vote_path.clone();

            let handle = join_set.spawn(async move {
                // A vote with read tools also returns its tool report (#396),
                // a text-only vote has none.
                let (result, tool_report) = match vote_path {
                    VotePath::TextOnly => {
                        let answer = tokio::time::timeout_at(
                            vote_deadline,
                            query_model_for_review(
                                gateway.as_ref(),
                                &task_model,
                                system_prompt,
                                &prompt,
                            ),
                        )
                        .await;
                        let result = match answer {
                            Ok(answer) => answer.map(VoteAnswer::Final),
                            // Dropping the query drops its session (#405).
                            Err(_) => Ok(VoteAnswer::TimedOut),
                        };
                        (result, None)
                    }
                    VotePath::ReadTools(read) => {
                        let (answer, report) = query_model_for_review_with_read_tools(
                            gateway.as_ref(),
                            read.tool_executor.as_ref(),
                            &task_model,
                            &read.system_prompt,
                            &prompt,
                            &read.tools,
                            read.max_tool_turns,
                            vote_deadline,
                        )
                        .await;
                        (answer, Some(report))
                    }
                };
                (task_model, result, tool_report)
            });
            task_models.insert(handle.id(), model.clone());
        }

        let mut votes = Vec::new();
        // Safety net (#405): a task still running this long after the vote
        // deadline did not stop at it by itself.
        let collect_deadline = deadline_after(vote_deadline, self.vote_timeout_grace);

        loop {
            let next = if let Some(ref token) = self.cancellation_token {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        join_set.abort_all();
                        return Err(RunReviewError::Cancelled);
                    }
                    next = tokio::time::timeout_at(
                        collect_deadline,
                        join_set.join_next_with_id(),
                    ) => next,
                }
            } else {
                tokio::time::timeout_at(collect_deadline, join_set.join_next_with_id()).await
            };

            let result = match next {
                Ok(Some(result)) => result,
                Ok(None) => break,
                Err(_) => {
                    // Abort the tasks still running, without waiting for
                    // them, and record their models as timed out, in the
                    // configured order.
                    join_set.abort_all();
                    let remaining = std::mem::take(&mut task_models);
                    for model in models
                        .iter()
                        .filter(|m| remaining.values().any(|r| r == *m))
                    {
                        warn!(
                            "Review vote task of {} was still running {:?} after the vote deadline; aborted, and its vote is not counted",
                            model, self.vote_timeout_grace
                        );
                        progress.on_quorum_model_complete(model, false);
                        votes.push(Vote::timed_out(
                            model.to_string(),
                            timed_out_reasoning(input.vote_timeout),
                        ));
                    }
                    break;
                }
            };

            match result {
                Ok((id, (model, Ok(answer), tool_report))) => {
                    task_models.remove(&id);
                    // A no-verdict response reports `approved = false` to the
                    // progress notifier, like a model error: the notifier
                    // only knows approved / not approved, and the final
                    // `on_quorum_complete_with_votes` carries the verdict.
                    let (vote, approved) = match answer {
                        VoteAnswer::Final(response) => match parse_review_verdict(&response) {
                            ReviewVerdict::Approve => {
                                (Vote::approve(model.to_string(), response), true)
                            }
                            ReviewVerdict::Reject => {
                                (Vote::reject(model.to_string(), response), false)
                            }
                            ReviewVerdict::NoVerdict => {
                                warn!(
                                    "Model {} answered without a verdict line; its vote is not counted",
                                    model
                                );
                                (Vote::no_verdict(model.to_string(), response), false)
                            }
                        },
                        // Not read for a verdict line: the text was written
                        // while the model was still calling tools (#388).
                        VoteAnswer::CutOff(last_text) => {
                            warn!(
                                "Model {} was cut off after the tool turn limit; its vote is not counted",
                                model
                            );
                            (
                                Vote::no_verdict(
                                    model.to_string(),
                                    not_final_reasoning(&last_text, CUT_OFF_NOTE),
                                ),
                                false,
                            )
                        }
                        VoteAnswer::NoFinalAnswer(last_text) => {
                            warn!(
                                "Model {} wrote no final answer after calling tools; its vote is not counted",
                                model
                            );
                            (
                                Vote::no_verdict(
                                    model.to_string(),
                                    not_final_reasoning(&last_text, NO_FINAL_ANSWER_NOTE),
                                ),
                                false,
                            )
                        }
                        // #405: reported like a model error (not approved).
                        VoteAnswer::TimedOut => {
                            warn!(
                                "Model {} did not answer within the vote timeout ({}); its vote is not counted",
                                model,
                                describe_timeout(input.vote_timeout)
                            );
                            (
                                Vote::timed_out(
                                    model.to_string(),
                                    timed_out_reasoning(input.vote_timeout),
                                ),
                                false,
                            )
                        }
                    };
                    progress.on_quorum_model_complete(&model, approved);
                    votes.push(with_tool_report(vote, tool_report));
                }
                Ok((id, (model, Err(e), tool_report))) => {
                    task_models.remove(&id);
                    warn!("Model {} failed to review: {}", model, e);
                    progress.on_quorum_model_complete(&model, false);
                    // A vote with read tools keeps the calls it made before
                    // the error (#396).
                    votes.push(with_tool_report(
                        Vote::model_error(model.to_string(), e.to_string()),
                        tool_report,
                    ));
                }
                Err(e) => {
                    warn!("Task join error: {}", e);
                    if let Some(model) = task_models.remove(&e.id()) {
                        progress.on_quorum_model_complete(&model, false);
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
        // model that errored out (or whose task died), that answered
        // without a verdict line (#340), or that timed out (#405), must not
        // shrink the denominator.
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
                        .with_quorum_met(false)
                        .with_review_tools(input.tools, review_tool_names.clone()),
                )));
            return Ok(RunReviewOutput {
                approved: false,
                quorum_met: false,
                votes: vote_result.votes,
                synthesis: None,
                synthesis_error: None,
                review_tools: input.tools,
                review_tool_names,
            });
        }

        // Synthesis phase: moderator combines material + votes into one review.
        // The votes met the quorum, so whatever becomes of the moderator the
        // review returns the votes and the tally (#405).
        let moderator = input.models.moderator.clone();
        let synthesis_prompt =
            ReviewPromptTemplate::synthesis_prompt(&input.material, &vote_result.votes);
        let (synthesis, synthesis_error) = match tokio::time::timeout(
            input.synthesis_timeout,
            self.synthesize(&moderator, &synthesis_prompt),
        )
        .await
        {
            Ok(Ok(content)) => (
                Some(SynthesisResult::new(moderator.to_string(), content)),
                None,
            ),
            Ok(Err(e)) => (
                None,
                Some(format!("the moderator {} failed: {}", moderator, e)),
            ),
            // Dropping the synthesis drops the moderator's session.
            Err(_) => (
                None,
                Some(format!(
                    "the moderator {} did not answer within {} (review.synthesis_timeout_secs)",
                    moderator,
                    describe_timeout(input.synthesis_timeout)
                )),
            ),
        };
        if let Some(reason) = &synthesis_error {
            warn!(
                "Review has no synthesis: {}; the result has the votes and the tally only",
                reason
            );
        }

        let mut payload = QuorumResultPayload::new(QuorumTopic::PrReview, None, &vote_result)
            .with_quorum_met(true)
            .with_review_tools(input.tools, review_tool_names.clone());
        if let Some(synthesis) = &synthesis {
            payload = payload.with_synthesis(synthesis.clone());
        }
        self.event_publisher
            .publish(AppEvent::QuorumResult(Box::new(payload)));

        Ok(RunReviewOutput {
            approved,
            quorum_met: true,
            votes: vote_result.votes,
            synthesis,
            synthesis_error,
            review_tools: input.tools,
            review_tool_names,
        })
    }

    /// Ask `moderator` for the synthesis of `synthesis_prompt` in a text-only
    /// session; session creation and answer, so that one timeout covers both.
    async fn synthesize(
        &self,
        moderator: &Model,
        synthesis_prompt: &str,
    ) -> Result<String, GatewayError> {
        let session = self
            .gateway
            .create_text_only_session(moderator, ReviewPromptTemplate::synthesis_system())
            .await?;
        session.send(synthesis_prompt).await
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

    const TEXT_ONLY: &str = "text_only";
    const PASSED_TOOLS_ONLY: &str = "passed_tools_only";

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
        // (session kind, model) of every text-only and passed-tools-only
        // session, in order (#388).
        kinds: Mutex<Vec<(&'static str, Model)>>,
    }

    impl ScriptedGateway {
        fn new(sessions: Vec<Box<dyn LlmSession>>) -> Self {
            Self {
                sessions: Mutex::new(VecDeque::from(sessions)),
                failing: Vec::new(),
                panicking: Vec::new(),
                system_prompts: Mutex::new(Vec::new()),
                kinds: Mutex::new(Vec::new()),
            }
        }

        fn kinds(&self) -> Vec<(&'static str, Model)> {
            self.kinds.lock().unwrap().clone()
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
            self.kinds.lock().unwrap().push((TEXT_ONLY, model.clone()));
            self.create_session_with_system_prompt(model, system_prompt)
                .await
        }

        async fn create_passed_tools_only_session(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.kinds
                .lock()
                .unwrap()
                .push((PASSED_TOOLS_ONLY, model.clone()));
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

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();
        assert_eq!(output.review_tools, ReviewTools::None);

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
        // #388: a review without tools says so too, below its quorum floor
        // included; #402: and it names no tool.
        assert_eq!(payload.review_tools, Some(ReviewTools::None));
        assert!(output.review_tool_names.is_empty());
        assert_eq!(payload.review_tool_names, Some(Vec::new()));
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

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();
        assert_eq!(output.review_tools, ReviewTools::None);

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(payload) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(payload.topic, QuorumTopic::PrReview);
        assert!(payload.synthesis.is_some());
        assert_eq!(payload.quorum_met, Some(true));
        assert_eq!(payload.review_tools, Some(ReviewTools::None));
        // #402: a review without tools names no tool.
        assert!(output.review_tool_names.is_empty());
        assert_eq!(payload.review_tool_names, Some(Vec::new()));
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

    // ==================== review.tools = read (#388) ====================

    use crate::ports::llm_gateway::ToolResultMessage;
    use quorum_domain::quorum::{ToolCallRecord, ToolCallStatus, VoteEnding, VoteVerdict};
    use quorum_domain::session::response::{ContentBlock, LlmResponse, StopReason};
    use quorum_domain::tool::entities::{
        RecordedToolArg, RecordedToolArg as Arg, RiskLevel, ToolCall, ToolDefinition, ToolSpec,
    };
    use quorum_domain::tool::value_objects::{ToolError, ToolResult};

    /// What a [`ToolScriptedSession`] saw.
    #[derive(Default)]
    struct ToolSessionLog {
        /// Tool names passed to `send_with_tools`.
        tool_names: Vec<String>,
        /// Every batch of tool results sent back, in order.
        results: Vec<Vec<ToolResultMessage>>,
    }

    /// A session that answers `send_with_tools` and each `send_tool_results`
    /// with the next scripted response.
    struct ToolScriptedSession {
        model: Model,
        responses: Mutex<VecDeque<LlmResponse>>,
        log: Arc<Mutex<ToolSessionLog>>,
    }

    impl ToolScriptedSession {
        fn new(model: Model, responses: Vec<LlmResponse>) -> (Self, Arc<Mutex<ToolSessionLog>>) {
            let log = Arc::new(Mutex::new(ToolSessionLog::default()));
            (
                Self {
                    model,
                    responses: Mutex::new(VecDeque::from(responses)),
                    log: Arc::clone(&log),
                },
                log,
            )
        }

        fn next_response(&self) -> Result<LlmResponse, GatewayError> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| GatewayError::Other("no more responses".to_string()))
        }
    }

    #[async_trait]
    impl LlmSession for ToolScriptedSession {
        fn model(&self) -> &Model {
            &self.model
        }

        async fn send(&self, _content: &str) -> Result<String, GatewayError> {
            Err(GatewayError::Other(
                "a vote with read tools does not use send()".to_string(),
            ))
        }

        async fn send_with_tools(
            &self,
            _content: &str,
            tools: &[serde_json::Value],
        ) -> Result<LlmResponse, GatewayError> {
            self.log.lock().unwrap().tool_names = tools
                .iter()
                .map(|t| t["name"].as_str().unwrap_or_default().to_string())
                .collect();
            self.next_response()
        }

        async fn send_tool_results(
            &self,
            results: &[ToolResultMessage],
        ) -> Result<LlmResponse, GatewayError> {
            self.log.lock().unwrap().results.push(results.to_vec());
            self.next_response()
        }
    }

    /// A response with one `ToolUse` block per `(id, tool name)`, after an
    /// optional text.
    fn tool_use(text: Option<&str>, calls: &[(&str, &str)]) -> LlmResponse {
        let calls: Vec<_> = calls
            .iter()
            .map(|(id, name)| (*id, *name, serde_json::json!({})))
            .collect();
        tool_use_with_args(text, &calls)
    }

    /// A response with one `ToolUse` block per `(id, tool name, arguments)`,
    /// after an optional text. `arguments` is a JSON object.
    fn tool_use_with_args(
        text: Option<&str>,
        calls: &[(&str, &str, serde_json::Value)],
    ) -> LlmResponse {
        let mut content: Vec<ContentBlock> = text
            .map(|t| ContentBlock::Text(t.to_string()))
            .into_iter()
            .collect();
        content.extend(calls.iter().map(|(id, name, args)| {
            ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input: args
                    .as_object()
                    .map(|map| map.clone().into_iter().collect())
                    .unwrap_or_else(HashMap::new),
            }
        }));
        LlmResponse {
            content,
            stop_reason: Some(StopReason::ToolUse),
            model: None,
        }
    }

    /// A `Low` test tool named `name`, without the review-read mark: a
    /// review vote is not given it (#402).
    fn unmarked(name: &str) -> ToolDefinition {
        ToolDefinition::new(name, "test tool", RiskLevel::Low)
    }

    /// A `Low` test tool named `name` with the review-read mark, which
    /// names `recorded_args` (#402).
    fn marked(name: &str, recorded_args: &[RecordedToolArg]) -> ToolDefinition {
        unmarked(name).with_review_read_mark(recorded_args)
    }

    /// One of the three read tools, marked with the arguments the real one
    /// records (`file::read_file_definition()` and
    /// `search::{glob,grep}_search_definition()` in infrastructure).
    fn read_tool(name: &str) -> ToolDefinition {
        let recorded_args: &[RecordedToolArg] = match name {
            "read_file" => &[Arg::Path, Arg::Offset, Arg::Limit],
            "glob_search" => &[Arg::Pattern, Arg::BaseDir],
            "grep_search" => &[Arg::Pattern, Arg::Path, Arg::FilePattern],
            other => panic!("{} is not one of the three read tools", other),
        };
        marked(name, recorded_args)
    }

    /// A tool executor whose spec holds the given definitions and which
    /// records the calls it executes. A call whose `path` argument is one
    /// of `failing_paths` fails; every other call succeeds.
    struct RecordingToolExecutor {
        spec: ToolSpec,
        executed: Mutex<Vec<String>>,
        failing_paths: Vec<String>,
    }

    impl RecordingToolExecutor {
        /// An executor whose spec registers `definitions` in their order.
        fn with_definitions(definitions: Vec<ToolDefinition>) -> Self {
            let spec = definitions
                .into_iter()
                .fold(ToolSpec::new(), ToolSpec::register);
            Self {
                spec,
                executed: Mutex::new(Vec::new()),
                failing_paths: Vec::new(),
            }
        }

        /// An executor whose spec holds `names`, none of them marked.
        fn with_tools(names: &[&str]) -> Self {
            Self::with_definitions(names.iter().map(|name| unmarked(name)).collect())
        }

        /// Make a call whose `path` argument is `path` fail.
        fn failing_on_path(mut self, path: &str) -> Self {
            self.failing_paths.push(path.to_string());
            self
        }

        /// The three read tools, marked, plus unmarked tools a review must
        /// not pass or run.
        fn with_read_tools_and_more() -> Self {
            Self::with_definitions(vec![
                read_tool("read_file"),
                read_tool("glob_search"),
                read_tool("grep_search"),
                unmarked("run_command"),
                unmarked("write_file"),
                unmarked("web_fetch"),
            ])
        }

        fn executed(&self) -> Vec<String> {
            self.executed.lock().unwrap().clone()
        }

        fn result(&self, call: &ToolCall) -> ToolResult {
            match call.get_string("path") {
                Some(path) if self.failing_paths.iter().any(|p| p == path) => {
                    ToolResult::failure(&call.tool_name, ToolError::not_found(path.to_string()))
                }
                _ => ToolResult::success(&call.tool_name, format!("output of {}", call.tool_name)),
            }
        }
    }

    #[async_trait]
    impl ToolExecutorPort for RecordingToolExecutor {
        fn tool_spec(&self) -> &ToolSpec {
            &self.spec
        }

        async fn execute(&self, call: &ToolCall) -> ToolResult {
            self.executed.lock().unwrap().push(call.tool_name.clone());
            self.result(call)
        }

        fn execute_sync(&self, call: &ToolCall) -> ToolResult {
            self.executed.lock().unwrap().push(call.tool_name.clone());
            self.result(call)
        }
    }

    /// A schema port whose schema of a tool is just its name.
    struct NameOnlySchema;

    impl ToolSchemaPort for NameOnlySchema {
        fn tool_to_schema(&self, tool: &ToolDefinition) -> serde_json::Value {
            serde_json::json!({ "name": tool.name })
        }

        fn all_tools_schema(&self, spec: &ToolSpec) -> Vec<serde_json::Value> {
            spec.all().map(|t| self.tool_to_schema(t)).collect()
        }

        fn low_risk_tools_schema(&self, spec: &ToolSpec) -> Vec<serde_json::Value> {
            spec.all().map(|t| self.tool_to_schema(t)).collect()
        }
    }

    /// Run a review of one model (`Gpt53Codex`) with `review.tools = read`
    /// whose vote session answers with `responses`, and a moderator
    /// (`ClaudeSonnet45`) that says "Synthesized.".
    async fn run_read_tools_review(
        responses: Vec<LlmResponse>,
        max_tool_turns: usize,
    ) -> (
        RunReviewOutput,
        Arc<ScriptedGateway>,
        Arc<RecordingToolExecutor>,
        Arc<Mutex<ToolSessionLog>>,
    ) {
        run_read_tools_review_with(
            responses,
            max_tool_turns,
            RecordingToolExecutor::with_read_tools_and_more(),
        )
        .await
    }

    /// [`run_read_tools_review`] with the given tool executor.
    async fn run_read_tools_review_with(
        responses: Vec<LlmResponse>,
        max_tool_turns: usize,
        executor: RecordingToolExecutor,
    ) -> (
        RunReviewOutput,
        Arc<ScriptedGateway>,
        Arc<RecordingToolExecutor>,
        Arc<Mutex<ToolSessionLog>>,
    ) {
        let (session, log) = ToolScriptedSession::new(Model::Gpt53Codex, responses);
        let gateway = Arc::new(ScriptedGateway::new(vec![
            Box::new(session),
            scripted(Model::ClaudeSonnet45, "Synthesized."),
        ]));
        let executor = Arc::new(executor);
        let use_case = RunReviewUseCase::new(gateway.clone())
            .with_tools(executor.clone(), Arc::new(NameOnlySchema));
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        )
        .with_tools(ReviewTools::Read)
        .with_max_tool_turns(max_tool_turns);

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();
        (output, gateway, executor, log)
    }

    // #388: a review with read tools publishes `review_tools = read` and
    // returns it in its output; #402: with the names of the tools the vote
    // session was given, in the order it was given them.
    #[tokio::test]
    async fn test_review_tools_read_published_in_quorum_result() {
        struct RecordingPublisher {
            events: Mutex<Vec<AppEvent>>,
        }
        impl EventPublisher for RecordingPublisher {
            fn publish(&self, event: AppEvent) {
                self.events.lock().unwrap().push(event);
            }
        }

        let (session, log) = ToolScriptedSession::new(
            Model::Gpt53Codex,
            vec![LlmResponse::from_text("Looks safe.\n\nVERDICT: APPROVE")],
        );
        let gateway = Arc::new(ScriptedGateway::new(vec![
            Box::new(session),
            scripted(Model::ClaudeSonnet45, "Synthesized."),
        ]));
        let publisher = Arc::new(RecordingPublisher {
            events: Mutex::new(Vec::new()),
        });
        let use_case = RunReviewUseCase::new(gateway)
            .with_tools(
                Arc::new(RecordingToolExecutor::with_read_tools_and_more()),
                Arc::new(NameOnlySchema),
            )
            .with_event_publisher(publisher.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        )
        .with_tools(ReviewTools::Read);

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();
        assert!(output.approved);
        assert_eq!(output.review_tools, ReviewTools::Read);
        let given = log.lock().unwrap().tool_names.clone();
        assert_eq!(given, vec!["read_file", "glob_search", "grep_search"]);
        assert_eq!(output.review_tool_names, given);

        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(payload) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(payload.review_tools, Some(ReviewTools::Read));
        assert_eq!(payload.review_tool_names, Some(given));
        // The published vote carries its tool report (#396), so the JSONL log
        // and Lua `votes_json` get it too.
        let report = payload.votes[0]
            .tool_report
            .as_ref()
            .expect("a vote with read tools has a tool report");
        assert_eq!(report.ending(), VoteEnding::Final);
        assert!(report.calls().is_empty());
    }

    // `review.tools = none` (the default) keeps the votes in text-only
    // sessions, even when the use case has the tool ports.
    #[tokio::test]
    async fn test_review_tools_none_collects_votes_in_text_only_sessions() {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::Gpt53Codex, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeSonnet45, "Approved."),
        ]));
        let executor = Arc::new(RecordingToolExecutor::with_read_tools_and_more());
        let use_case = RunReviewUseCase::new(gateway.clone())
            .with_tools(executor.clone(), Arc::new(NameOnlySchema));
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        );
        assert_eq!(input.tools, ReviewTools::None);

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(output.approved);
        assert_eq!(
            gateway.kinds(),
            vec![
                (TEXT_ONLY, Model::Gpt53Codex),
                (TEXT_ONLY, Model::ClaudeSonnet45)
            ]
        );
        assert!(executor.executed().is_empty());
        // A vote without tools has no tool report, and its JSON has no
        // `tool_report` key (#396).
        assert!(output.votes[0].tool_report.is_none());
        let json = serde_json::to_value(&output.votes[0]).unwrap();
        assert!(json.get("tool_report").is_none());
    }

    // `review.tools = read` collects the votes in passed-tools-only sessions
    // given exactly the three read tools and the vote's system prompt with
    // the read-tools sentence; the moderator stays text-only with the
    // synthesis system prompt.
    #[tokio::test]
    async fn test_review_tools_read_collects_votes_in_passed_tools_only_sessions() {
        let (output, gateway, executor, log) = run_read_tools_review(
            vec![
                tool_use(None, &[("c1", "read_file")]),
                LlmResponse::from_text("Checked the callers.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert!(output.approved);
        assert_eq!(
            output.votes[0].reasoning,
            "Checked the callers.\n\nVERDICT: APPROVE"
        );
        assert_eq!(
            gateway.kinds(),
            vec![
                (PASSED_TOOLS_ONLY, Model::Gpt53Codex),
                (TEXT_ONLY, Model::ClaudeSonnet45)
            ]
        );
        assert_eq!(
            log.lock().unwrap().tool_names,
            vec!["read_file", "glob_search", "grep_search"]
        );
        assert_eq!(executor.executed(), vec!["read_file"]);
        assert_eq!(
            gateway.system_prompts.lock().unwrap().clone(),
            vec![
                (
                    Model::Gpt53Codex,
                    ReviewPromptTemplate::review_tools_system(&[
                        "read_file",
                        "glob_search",
                        "grep_search"
                    ])
                ),
                (
                    Model::ClaudeSonnet45,
                    ReviewPromptTemplate::synthesis_system().to_string()
                ),
            ]
        );
    }

    // A call to a tool that is not one of the three read tools is not
    // executed, even when the executor has it; the model gets an error.
    #[tokio::test]
    async fn test_read_tools_vote_does_not_execute_tools_it_was_not_given() {
        let (output, _gateway, executor, log) = run_read_tools_review(
            vec![
                tool_use(None, &[("c1", "run_command"), ("c2", "read_file")]),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert!(output.approved);
        assert_eq!(executor.executed(), vec!["read_file"]);
        let log = log.lock().unwrap();
        assert_eq!(log.results.len(), 1);
        let rejected = &log.results[0][0];
        assert_eq!(rejected.tool_use_id, "c1");
        assert!(rejected.is_error);
        assert_eq!(
            rejected.output,
            "Tool 'run_command' is not available in this review."
        );
        let read = &log.results[0][1];
        assert_eq!(read.tool_use_id, "c2");
        assert!(!read.is_error);
        assert_eq!(read.output, "output of read_file");
    }

    // At the limit, the turn's tools run and their results end with the
    // note; a call after the limit (here one the model made in the same
    // message) gets the note as an error result without running, and the
    // model's next text is the vote.
    #[tokio::test]
    async fn test_read_tools_vote_asks_for_verdict_at_the_limit() {
        let (output, _gateway, executor, log) = run_read_tools_review(
            vec![
                tool_use(None, &[("c1", "read_file")]),
                tool_use(None, &[("c2", "grep_search")]),
                tool_use(None, &[("c3", "glob_search")]),
                LlmResponse::from_text("Missing tests.\n\nVERDICT: REJECT"),
            ],
            2,
        )
        .await;

        assert!(!output.approved);
        assert_eq!(output.votes[0].verdict, VoteVerdict::Reject);
        assert_eq!(executor.executed(), vec!["read_file", "grep_search"]);
        let log = log.lock().unwrap();
        assert_eq!(log.results.len(), 3);
        assert_eq!(log.results[0][0].output, "output of read_file");
        assert!(!log.results[0][0].is_error);
        assert_eq!(
            log.results[1][0].output,
            format!("output of grep_search\n\n{}", TOOL_LIMIT_NOTE)
        );
        assert!(!log.results[1][0].is_error);
        assert_eq!(log.results[2][0].output, TOOL_LIMIT_NOTE);
        assert!(log.results[2][0].is_error);
    }

    // After the limit, a call to a tool the model was not given gets the
    // note too (not "not available"), without running: every answer after
    // the limit asks for the verdict.
    #[tokio::test]
    async fn test_read_tools_vote_answers_a_tool_it_was_not_given_with_the_note_after_the_limit() {
        let (output, _gateway, executor, log) = run_read_tools_review(
            vec![
                tool_use(None, &[("c1", "read_file")]),
                tool_use(None, &[("c2", "run_command")]),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            1,
        )
        .await;

        assert!(output.approved);
        assert_eq!(executor.executed(), vec!["read_file"]);
        let log = log.lock().unwrap();
        assert_eq!(log.results.len(), 2);
        assert_eq!(log.results[1][0].tool_use_id, "c2");
        assert_eq!(log.results[1][0].output, TOOL_LIMIT_NOTE);
        assert!(log.results[1][0].is_error);
    }

    // Past `MAX_CALLS_AFTER_LIMIT` calls after the limit, the vote stops
    // waiting and is cut off: a `no_verdict` vote whose reasoning is the
    // model's last text and the cut-off note.
    #[tokio::test]
    async fn test_read_tools_vote_stops_after_max_calls_after_limit() {
        let mut responses = vec![tool_use(Some("Let me look."), &[("c0", "read_file")])];
        for i in 0..=MAX_CALLS_AFTER_LIMIT {
            responses.push(tool_use(None, &[(&format!("c{}", i + 1), "grep_search")]));
        }
        let (output, _gateway, executor, log) = run_read_tools_review(responses, 1).await;

        assert_eq!(output.votes[0].verdict, VoteVerdict::NoVerdict);
        assert_eq!(
            output.votes[0].reasoning,
            format!("Let me look.\n\n{}", CUT_OFF_NOTE)
        );
        assert_eq!(executor.executed(), vec!["read_file"]);
        let log = log.lock().unwrap();
        // The turn at the limit, then MAX_CALLS_AFTER_LIMIT error results.
        assert_eq!(log.results.len(), 1 + MAX_CALLS_AFTER_LIMIT);
        assert!(
            log.results[1..]
                .iter()
                .all(|batch| batch[0].is_error && batch[0].output == TOOL_LIMIT_NOTE)
        );
    }

    // A vote that is cut off is `no_verdict` even when the last text the
    // model wrote ends with a verdict line: that text came with a tool call,
    // so it is not the model's final answer. It is neither an approval nor
    // a cast vote.
    #[tokio::test]
    async fn test_read_tools_vote_cut_off_after_a_verdict_line_is_not_an_approval() {
        let mut responses = vec![tool_use(
            Some("Looks fine so far.\n\nVERDICT: APPROVE"),
            &[("c0", "read_file")],
        )];
        for i in 0..=MAX_CALLS_AFTER_LIMIT {
            responses.push(tool_use(None, &[(&format!("c{}", i + 1), "grep_search")]));
        }
        let (output, _gateway, _executor, _log) = run_read_tools_review(responses, 1).await;

        assert!(!output.approved);
        assert!(!output.quorum_met);
        assert_eq!(output.votes[0].verdict, VoteVerdict::NoVerdict);
        assert!(!output.votes[0].is_cast());
        assert_eq!(
            output.votes[0].reasoning,
            format!("Looks fine so far.\n\nVERDICT: APPROVE\n\n{}", CUT_OFF_NOTE)
        );
        // The recorded reasoning does not read as an approval either.
        assert_eq!(
            parse_review_verdict(&output.votes[0].reasoning),
            ReviewVerdict::NoVerdict
        );
    }

    // A vote whose model writes a verdict line in a response that also calls
    // a tool, then ends its turn with an empty response, has no final
    // answer: the verdict line was written before the model saw the tool's
    // result, so the vote is `no_verdict`, neither an approval nor a cast
    // vote.
    #[tokio::test]
    async fn test_read_tools_vote_with_an_empty_last_response_is_not_an_approval() {
        let (output, _gateway, executor, _log) = run_read_tools_review(
            vec![
                tool_use(
                    Some("Looks fine so far.\n\nVERDICT: APPROVE"),
                    &[("c0", "read_file")],
                ),
                LlmResponse::from_text(""),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert_eq!(executor.executed(), vec!["read_file"]);
        assert!(!output.approved);
        assert!(!output.quorum_met);
        assert_eq!(output.votes[0].verdict, VoteVerdict::NoVerdict);
        assert!(!output.votes[0].is_cast());
        assert_eq!(
            output.votes[0].reasoning,
            format!(
                "Looks fine so far.\n\nVERDICT: APPROVE\n\n{}",
                NO_FINAL_ANSWER_NOTE
            )
        );
        assert_eq!(
            parse_review_verdict(&output.votes[0].reasoning),
            ReviewVerdict::NoVerdict
        );
    }

    // The vote is the text of the response without a tool call, not a text
    // the model wrote earlier with a tool call: here the earlier text
    // approves and the last response rejects, so the vote is a rejection.
    #[tokio::test]
    async fn test_read_tools_vote_is_the_text_of_the_response_without_a_tool_call() {
        let (output, _gateway, _executor, _log) = run_read_tools_review(
            vec![
                tool_use(
                    Some("Looks fine so far.\n\nVERDICT: APPROVE"),
                    &[("c0", "read_file")],
                ),
                LlmResponse::from_text("The caller breaks.\n\nVERDICT: REJECT"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert!(!output.approved);
        assert_eq!(output.votes[0].verdict, VoteVerdict::Reject);
        assert_eq!(
            output.votes[0].reasoning,
            "The caller breaks.\n\nVERDICT: REJECT"
        );
    }

    // A model that calls no tool and answers with an empty text is read as
    // before (an empty response, `no_verdict`), without the note.
    #[tokio::test]
    async fn test_read_tools_vote_without_any_tool_call_keeps_its_text() {
        let (output, _gateway, executor, _log) = run_read_tools_review(
            vec![LlmResponse::from_text("")],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert!(executor.executed().is_empty());
        assert_eq!(output.votes[0].verdict, VoteVerdict::NoVerdict);
        assert_eq!(output.votes[0].reasoning, "");
        // A vote that had tools but called none still has a tool report
        // (#396): it tells a vote that did not use its tools from a vote
        // that had none.
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Final);
        assert!(report.calls().is_empty());
        assert_eq!(
            (
                report.executed(),
                report.after_limit(),
                report.not_available()
            ),
            (0, 0, 0)
        );
    }

    // When the model stops calling tools by itself and writes its answer in
    // the response without a tool call, that text is read for the verdict.
    #[tokio::test]
    async fn test_read_tools_vote_that_ends_by_itself_is_read_for_its_verdict() {
        let (output, _gateway, _executor, _log) = run_read_tools_review(
            vec![
                tool_use(None, &[("c0", "read_file")]),
                LlmResponse::from_text("Looks fine.\n\nVERDICT: APPROVE"),
            ],
            1,
        )
        .await;

        assert!(output.approved);
        assert_eq!(output.votes[0].verdict, VoteVerdict::Approve);
        assert_eq!(output.votes[0].reasoning, "Looks fine.\n\nVERDICT: APPROVE");
    }

    // ---- The tool report of a vote with read tools (#396) ----

    /// The tool report of the only vote of `output`.
    fn tool_report(output: &RunReviewOutput) -> &VoteToolReport {
        output.votes[0]
            .tool_report
            .as_ref()
            .expect("a vote with read tools has a tool report")
    }

    /// `(executed, after_limit, not_available)` of `report`, after checking
    /// that the length of its calls is their sum.
    fn counts(report: &VoteToolReport) -> (usize, usize, usize) {
        assert_eq!(
            report.calls().len(),
            report.executed() + report.after_limit() + report.not_available()
        );
        (
            report.executed(),
            report.after_limit(),
            report.not_available(),
        )
    }

    /// A record of a call to `tool` with `status` and the string arguments
    /// `args`.
    fn record(
        tool: &str,
        status: ToolCallStatus,
        args: &[(RecordedToolArg, &str)],
    ) -> ToolCallRecord {
        let call = args.iter().fold(ToolCall::new(tool), |call, (arg, value)| {
            call.with_arg(arg.name(), *value)
        });
        args.iter()
            .fold(ToolCallRecord::new(tool, status), |record, (arg, _)| {
                record.with_arg_of(&call, *arg)
            })
    }

    // The report lists the calls in the order the model made them, with the
    // arguments the mark of each tool names and no other (#402).
    #[tokio::test]
    async fn test_tool_report_records_calls_in_order_with_their_arguments() {
        let (output, _gateway, executor, _log) = run_read_tools_review(
            vec![
                tool_use_with_args(
                    None,
                    &[(
                        "c1",
                        "grep_search",
                        serde_json::json!({
                            "pattern": "fn collect_files",
                            "path": "infrastructure",
                            "file_pattern": "*.rs",
                            "context_lines": 2,
                            "case_insensitive": true
                        }),
                    )],
                ),
                tool_use_with_args(
                    None,
                    &[(
                        "c2",
                        "read_file",
                        serde_json::json!({
                            "path": "infrastructure/src/tools/search.rs",
                            "offset": 360,
                            "limit": 50
                        }),
                    )],
                ),
                tool_use_with_args(
                    None,
                    &[
                        (
                            "c3",
                            "glob_search",
                            serde_json::json!({
                                "pattern": "**/*.rs",
                                "base_dir": "domain",
                                "max_results": 5
                            }),
                        ),
                        (
                            "c4",
                            "read_file",
                            serde_json::json!({"path": "domain/src/lib.rs"}),
                        ),
                    ],
                ),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert!(output.approved);
        assert_eq!(
            executor.executed(),
            vec!["grep_search", "read_file", "glob_search", "read_file"]
        );
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Final);
        assert_eq!(counts(report), (4, 0, 0));
        assert_eq!(
            report.calls(),
            &[
                record(
                    "grep_search",
                    ToolCallStatus::Ok,
                    &[
                        (Arg::Pattern, "fn collect_files"),
                        (Arg::Path, "infrastructure"),
                        (Arg::FilePattern, "*.rs"),
                    ],
                ),
                ToolCallRecord {
                    path: Some("infrastructure/src/tools/search.rs".to_string()),
                    offset: Some(360),
                    limit: Some(50),
                    ..ToolCallRecord::new("read_file", ToolCallStatus::Ok)
                },
                record(
                    "glob_search",
                    ToolCallStatus::Ok,
                    &[(Arg::Pattern, "**/*.rs"), (Arg::BaseDir, "domain")],
                ),
                record(
                    "read_file",
                    ToolCallStatus::Ok,
                    &[(Arg::Path, "domain/src/lib.rs")],
                ),
            ]
        );

        let json = serde_json::to_value(&output.votes[0]).unwrap();
        assert_eq!(
            json["tool_report"]["calls"][0],
            serde_json::json!({
                "tool": "grep_search",
                "pattern": "fn collect_files",
                "path": "infrastructure",
                "file_pattern": "*.rs",
                "status": "ok"
            })
        );
        assert_eq!(
            json["tool_report"]["calls"][1],
            serde_json::json!({
                "tool": "read_file",
                "path": "infrastructure/src/tools/search.rs",
                "offset": 360,
                "limit": 50,
                "status": "ok"
            })
        );
    }

    // A call the tool ran and that failed is recorded as `error`, and counts
    // as executed.
    #[tokio::test]
    async fn test_tool_report_records_a_failed_call_as_error() {
        let (output, _gateway, executor, log) = run_read_tools_review_with(
            vec![
                tool_use_with_args(
                    None,
                    &[(
                        "c1",
                        "read_file",
                        serde_json::json!({"path": "no/such/file.rs"}),
                    )],
                ),
                tool_use_with_args(
                    None,
                    &[("c2", "read_file", serde_json::json!({"path": "src/lib.rs"}))],
                ),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
            RecordingToolExecutor::with_read_tools_and_more().failing_on_path("no/such/file.rs"),
        )
        .await;

        assert_eq!(executor.executed(), vec!["read_file", "read_file"]);
        assert!(log.lock().unwrap().results[0][0].is_error);
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Final);
        assert_eq!(counts(report), (2, 0, 0));
        assert_eq!(
            report.calls(),
            &[
                record(
                    "read_file",
                    ToolCallStatus::Error,
                    &[(Arg::Path, "no/such/file.rs")],
                ),
                record(
                    "read_file",
                    ToolCallStatus::Ok,
                    &[(Arg::Path, "src/lib.rs")]
                ),
            ]
        );
    }

    // Calls after the limit are recorded as `after_limit` and counted, a
    // call to a tool the vote was not given included (the limit is checked
    // before the name). A read tool keeps its arguments after the limit; any
    // other name keeps none.
    #[tokio::test]
    async fn test_tool_report_counts_calls_after_the_limit() {
        let (output, _gateway, executor, _log) = run_read_tools_review(
            vec![
                tool_use_with_args(
                    None,
                    &[("c1", "read_file", serde_json::json!({"path": "a.rs"}))],
                ),
                tool_use_with_args(
                    None,
                    &[
                        (
                            "c2",
                            "grep_search",
                            serde_json::json!({"pattern": "todo", "path": "src"}),
                        ),
                        (
                            "c3",
                            "run_command",
                            serde_json::json!({"command": "ls", "path": "src"}),
                        ),
                    ],
                ),
                LlmResponse::from_text("Missing tests.\n\nVERDICT: REJECT"),
            ],
            1,
        )
        .await;

        assert_eq!(output.votes[0].verdict, VoteVerdict::Reject);
        assert_eq!(executor.executed(), vec!["read_file"]);
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Final);
        assert_eq!(counts(report), (1, 2, 0));
        assert_eq!(
            report.calls(),
            &[
                record("read_file", ToolCallStatus::Ok, &[(Arg::Path, "a.rs")]),
                record(
                    "grep_search",
                    ToolCallStatus::AfterLimit,
                    &[(Arg::Pattern, "todo"), (Arg::Path, "src")],
                ),
                ToolCallRecord::new("run_command", ToolCallStatus::AfterLimit),
            ]
        );
    }

    // Boundary: a call to a tool the vote was not given is recorded as
    // `not_available`, with no argument, and counted in `not_available`, not
    // in `executed`.
    #[tokio::test]
    async fn test_tool_report_records_a_tool_it_was_not_given_as_not_available() {
        let (output, _gateway, executor, _log) = run_read_tools_review(
            vec![
                tool_use_with_args(
                    None,
                    &[
                        (
                            "c1",
                            "run_command",
                            serde_json::json!({"command": "cat secret", "path": "secret"}),
                        ),
                        ("c2", "read_file", serde_json::json!({"path": "a.rs"})),
                    ],
                ),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert_eq!(executor.executed(), vec!["read_file"]);
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Final);
        assert_eq!(counts(report), (1, 0, 1));
        assert_eq!(
            report.calls(),
            &[
                ToolCallRecord::new("run_command", ToolCallStatus::NotAvailable),
                record("read_file", ToolCallStatus::Ok, &[(Arg::Path, "a.rs")]),
            ]
        );
        let json = serde_json::to_value(&output.votes[0]).unwrap();
        assert_eq!(
            json["tool_report"]["calls"][0],
            serde_json::json!({"tool": "run_command", "status": "not_available"})
        );
    }

    // Boundary: the calls of the response that makes the loop cut the vote
    // off are not recorded (the loop neither runs nor answers them); the
    // report ends with `cut_off` and counts the MAX_CALLS_AFTER_LIMIT calls
    // answered after the limit.
    #[tokio::test]
    async fn test_tool_report_of_a_cut_off_vote_leaves_out_the_last_calls() {
        let mut responses = vec![tool_use_with_args(
            None,
            &[("c0", "read_file", serde_json::json!({"path": "a.rs"}))],
        )];
        for i in 0..MAX_CALLS_AFTER_LIMIT {
            responses.push(tool_use(None, &[(&format!("c{}", i + 1), "grep_search")]));
        }
        // The response that makes the loop cut the vote off.
        responses.push(tool_use_with_args(
            None,
            &[(
                "cut",
                "read_file",
                serde_json::json!({"path": "cut/off.rs"}),
            )],
        ));
        let (output, _gateway, executor, log) = run_read_tools_review(responses, 1).await;

        assert_eq!(output.votes[0].verdict, VoteVerdict::NoVerdict);
        assert_eq!(executor.executed(), vec!["read_file"]);
        assert_eq!(log.lock().unwrap().results.len(), 1 + MAX_CALLS_AFTER_LIMIT);
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::CutOff);
        assert_eq!(counts(report), (1, MAX_CALLS_AFTER_LIMIT, 0));
        assert_eq!(report.calls().len(), 1 + MAX_CALLS_AFTER_LIMIT);
        assert_eq!(
            report.calls()[0],
            record("read_file", ToolCallStatus::Ok, &[(Arg::Path, "a.rs")])
        );
        assert!(
            report.calls()[1..]
                .iter()
                .all(|c| c.tool == "grep_search" && c.status == ToolCallStatus::AfterLimit)
        );
        assert!(
            report
                .calls()
                .iter()
                .all(|c| c.path.as_deref() != Some("cut/off.rs"))
        );
    }

    // A vote whose last response after calling tools has no text ends with
    // `no_final_answer`.
    #[tokio::test]
    async fn test_tool_report_of_a_vote_without_a_final_answer() {
        let (output, _gateway, _executor, _log) = run_read_tools_review(
            vec![
                tool_use_with_args(
                    Some("Looks fine so far.\n\nVERDICT: APPROVE"),
                    &[("c0", "read_file", serde_json::json!({"path": "a.rs"}))],
                ),
                LlmResponse::from_text(""),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert_eq!(output.votes[0].verdict, VoteVerdict::NoVerdict);
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::NoFinalAnswer);
        assert_eq!(counts(report), (1, 0, 0));
        assert_eq!(
            report.calls(),
            &[record(
                "read_file",
                ToolCallStatus::Ok,
                &[(Arg::Path, "a.rs")]
            )]
        );
    }

    // Boundary: when the loop returns a gateway error, the vote is
    // `model_error` and its report keeps the calls made before the error,
    // with the ending `error`. An error before the first call leaves a
    // report without calls.
    #[tokio::test]
    async fn test_tool_report_of_a_vote_that_fails_keeps_the_calls_before_the_error() {
        // The session has no response for the tool results: sending them
        // fails.
        let (output, _gateway, executor, _log) = run_read_tools_review(
            vec![tool_use_with_args(
                None,
                &[
                    ("c1", "read_file", serde_json::json!({"path": "a.rs"})),
                    ("c2", "run_command", serde_json::json!({"command": "ls"})),
                ],
            )],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
        )
        .await;

        assert!(!output.quorum_met);
        assert_eq!(output.votes[0].verdict, VoteVerdict::ModelError);
        assert_eq!(executor.executed(), vec!["read_file"]);
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Error);
        assert_eq!(counts(report), (1, 0, 1));
        assert_eq!(
            report.calls(),
            &[
                record("read_file", ToolCallStatus::Ok, &[(Arg::Path, "a.rs")]),
                ToolCallRecord::new("run_command", ToolCallStatus::NotAvailable),
            ]
        );
        let json = serde_json::to_value(&output.votes[0]).unwrap();
        assert_eq!(json["verdict"], "model_error");
        assert_eq!(json["tool_report"]["ending"], "error");

        // The first request fails: no call was made.
        let (output, _gateway, executor, _log) =
            run_read_tools_review(Vec::new(), DEFAULT_REVIEW_MAX_TOOL_TURNS).await;

        assert_eq!(output.votes[0].verdict, VoteVerdict::ModelError);
        assert!(executor.executed().is_empty());
        let report = tool_report(&output);
        assert_eq!(report.ending(), VoteEnding::Error);
        assert!(report.calls().is_empty());
        assert_eq!(counts(report), (0, 0, 0));
    }

    // `review.tools = read` without the tool ports, or with an executor that
    // lacks one of the three read tools, fails before any session is made:
    // it never falls back to a review without tools.
    #[tokio::test]
    async fn test_review_tools_read_without_tool_ports_is_an_error() {
        let gateway = Arc::new(ScriptedGateway::new(vec![]));
        let use_case = RunReviewUseCase::new(gateway.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        )
        .with_tools(ReviewTools::Read);

        let err = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap_err();

        assert!(matches!(err, RunReviewError::ReadToolsNotWired), "{err}");
        assert!(gateway.kinds().is_empty());
    }

    /// Run a review of one model with `review.tools = read` on `executor`,
    /// expecting it to fail, and return the error and the gateway.
    async fn read_tools_review_error(
        executor: RecordingToolExecutor,
    ) -> (RunReviewError, Arc<ScriptedGateway>) {
        let gateway = Arc::new(ScriptedGateway::new(vec![]));
        let use_case = RunReviewUseCase::new(gateway.clone())
            .with_tools(Arc::new(executor), Arc::new(NameOnlySchema));
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        )
        .with_tools(ReviewTools::Read);

        let err = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap_err();
        (err, gateway)
    }

    // #402 (K5): an executor with no marked tool fails the review before any
    // session is made, even when it has tools named like the read tools: the
    // review never falls back to one without tools.
    #[tokio::test]
    async fn test_review_tools_read_without_a_marked_tool_is_an_error() {
        let (err, gateway) = read_tools_review_error(RecordingToolExecutor::with_tools(&[
            "read_file",
            "glob_search",
            "grep_search",
            "run_command",
        ]))
        .await;

        assert!(matches!(err, RunReviewError::NoReviewReadTools), "{err}");
        assert!(gateway.kinds().is_empty());
    }

    // #402 (K6): a marked tool whose risk level is `High` fails the review
    // before any session is made, and the error names it: the vote loop runs
    // a given tool without looking at its risk level or asking anyone.
    #[tokio::test]
    async fn test_review_tools_read_with_a_marked_high_risk_tool_is_an_error() {
        let (err, gateway) =
            read_tools_review_error(RecordingToolExecutor::with_definitions(vec![
                read_tool("read_file"),
                ToolDefinition::new("run_command", "test tool", RiskLevel::High)
                    .with_review_read_mark(&[]),
                read_tool("glob_search"),
                read_tool("grep_search"),
            ]))
            .await;

        assert!(
            matches!(&err, RunReviewError::HighRiskReviewReadTool(name) if name == "run_command"),
            "{err}"
        );
        assert!(err.to_string().contains("'run_command'"), "{err}");
        assert!(gateway.kinds().is_empty());
    }

    // #402: a marked tool added to the executor reaches the vote without any
    // change to the review: its schema is passed in the order the spec
    // registered it, the sentence of the system prompt names it, a call to
    // it runs, its record keeps the arguments its mark names, and the output
    // names all four tools.
    #[tokio::test]
    async fn test_review_tools_read_gives_the_vote_a_marked_tool_added_to_the_executor() {
        let executor = RecordingToolExecutor::with_definitions(vec![
            read_tool("read_file"),
            marked("list_dir", &[Arg::Path]),
            unmarked("run_command"),
            read_tool("glob_search"),
            read_tool("grep_search"),
        ]);
        let (output, gateway, executor, log) = run_read_tools_review_with(
            vec![
                tool_use_with_args(
                    None,
                    &[(
                        "c1",
                        "list_dir",
                        serde_json::json!({"path": "src", "depth": 2}),
                    )],
                ),
                LlmResponse::from_text("Listed src.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
            executor,
        )
        .await;

        let four = ["read_file", "list_dir", "glob_search", "grep_search"];
        assert!(output.approved);
        assert_eq!(log.lock().unwrap().tool_names, four);
        assert_eq!(executor.executed(), vec!["list_dir"]);
        assert_eq!(
            tool_report(&output).calls(),
            &[record(
                "list_dir",
                ToolCallStatus::Ok,
                &[(Arg::Path, "src")]
            )]
        );
        assert_eq!(output.review_tool_names, four);
        assert_eq!(
            gateway.system_prompts.lock().unwrap()[0],
            (
                Model::Gpt53Codex,
                ReviewPromptTemplate::review_tools_system(&four)
            )
        );
    }

    // #402: what a vote is given is decided by the marks, not by the names:
    // a tool the executor has without the mark is neither passed nor run,
    // even when it is named like a read tool, and its call is recorded as
    // `not_available` without any argument.
    #[tokio::test]
    async fn test_read_tools_vote_refuses_a_tool_without_the_mark() {
        let executor = RecordingToolExecutor::with_definitions(vec![
            unmarked("read_file"),
            read_tool("glob_search"),
            read_tool("grep_search"),
        ]);
        let (output, _gateway, executor, log) = run_read_tools_review_with(
            vec![
                tool_use_with_args(
                    None,
                    &[(
                        "c1",
                        "read_file",
                        serde_json::json!({"path": "a.rs", "offset": 3}),
                    )],
                ),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
            executor,
        )
        .await;

        assert!(output.approved);
        assert!(executor.executed().is_empty());
        let log = log.lock().unwrap();
        assert_eq!(log.tool_names, vec!["glob_search", "grep_search"]);
        let refused = &log.results[0][0];
        assert!(refused.is_error);
        assert_eq!(
            refused.output,
            "Tool 'read_file' is not available in this review."
        );
        assert_eq!(
            tool_report(&output).calls(),
            &[ToolCallRecord::new(
                "read_file",
                ToolCallStatus::NotAvailable
            )]
        );
        assert_eq!(output.review_tool_names, vec!["glob_search", "grep_search"]);
    }

    // #402: the arguments a mark can name and the argument fields of a
    // record are one to one: a call to a tool marked with every
    // `RecordedToolArg` fills every argument field of its record, each under
    // the name of its variant.
    #[tokio::test]
    async fn test_tool_report_fills_every_argument_field_for_a_tool_marked_with_every_arg() {
        let every_arg = [
            Arg::Path,
            Arg::Pattern,
            Arg::BaseDir,
            Arg::FilePattern,
            Arg::Offset,
            Arg::Limit,
        ];
        // Fails to compile when a variant is added, as a reminder to list
        // it in `every_arg`.
        for arg in every_arg {
            match arg {
                Arg::Path
                | Arg::Pattern
                | Arg::BaseDir
                | Arg::FilePattern
                | Arg::Offset
                | Arg::Limit => {}
            }
        }
        let executor =
            RecordingToolExecutor::with_definitions(vec![marked("read_everything", &every_arg)]);
        let (output, _gateway, executor, _log) = run_read_tools_review_with(
            vec![
                tool_use_with_args(
                    None,
                    &[(
                        "c1",
                        "read_everything",
                        serde_json::json!({
                            "path": "a.rs",
                            "pattern": "fn main",
                            "base_dir": "src",
                            "file_pattern": "*.rs",
                            "offset": 3,
                            "limit": 4
                        }),
                    )],
                ),
                LlmResponse::from_text("Fine.\n\nVERDICT: APPROVE"),
            ],
            DEFAULT_REVIEW_MAX_TOOL_TURNS,
            executor,
        )
        .await;

        assert_eq!(executor.executed(), vec!["read_everything"]);
        let calls = tool_report(&output).calls();
        assert_eq!(calls.len(), 1);
        // Names every field: fails to compile when a field is added to the
        // record, as a reminder to add its variant.
        let ToolCallRecord {
            tool,
            path,
            pattern,
            base_dir,
            file_pattern,
            offset,
            limit,
            status,
        } = calls[0].clone();
        assert_eq!(tool, "read_everything");
        assert_eq!(status, ToolCallStatus::Ok);
        assert_eq!(path.as_deref(), Some("a.rs"));
        assert_eq!(pattern.as_deref(), Some("fn main"));
        assert_eq!(base_dir.as_deref(), Some("src"));
        assert_eq!(file_pattern.as_deref(), Some("*.rs"));
        assert_eq!(offset, Some(3));
        assert_eq!(limit, Some(4));

        let json = serde_json::to_value(&calls[0]).unwrap();
        let keys = json.as_object().unwrap();
        assert_eq!(keys.len(), every_arg.len() + 2, "{json}");
        for arg in every_arg {
            assert!(keys.contains_key(arg.name()), "{} in {json}", arg.name());
        }
    }

    // #402 (K8): a review with read tools whose votes miss the quorum still
    // publishes and returns the names of the tools its votes were given.
    #[tokio::test]
    async fn test_review_tool_names_published_when_a_review_with_read_tools_misses_its_quorum() {
        let (session, log) = ToolScriptedSession::new(
            Model::Gpt53Codex,
            vec![LlmResponse::from_text("I could not decide.")],
        );
        let gateway = Arc::new(ScriptedGateway::new(vec![Box::new(session)]));
        let publisher = Arc::new(crate::ports::event_publisher::RecordingEventPublisher::new());
        let use_case = RunReviewUseCase::new(gateway)
            .with_tools(
                Arc::new(RecordingToolExecutor::with_read_tools_and_more()),
                Arc::new(NameOnlySchema),
            )
            .with_event_publisher(publisher.clone());
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
        )
        .with_tools(ReviewTools::Read);

        let output = use_case
            .execute(input, &crate::ports::agent_progress::NoAgentProgress)
            .await
            .unwrap();

        assert!(!output.quorum_met);
        let given = log.lock().unwrap().tool_names.clone();
        assert_eq!(given, vec!["read_file", "glob_search", "grep_search"]);
        assert_eq!(output.review_tool_names, given);
        let events = publisher.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let AppEvent::QuorumResult(payload) = &events[0] else {
            panic!("expected QuorumResult, got {:?}", events[0]);
        };
        assert_eq!(payload.quorum_met, Some(false));
        assert_eq!(payload.review_tools, Some(ReviewTools::Read));
        assert_eq!(payload.review_tool_names, Some(given));
    }

    // Vote and synthesis timeouts (#405).
    mod timeout;
}
