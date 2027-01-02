//! Votes with read tools for the headless review (#388).
//!
//! With `review.tools = read`, each voting model reads the repository with
//! quorum's own read-only tools before it votes. Its session may use only the
//! tools passed to it ([`LlmGateway::create_passed_tools_only_session`]), so
//! the provider's built-in tools that write files or run commands are not
//! available, and the tools passed are exactly the [`ReviewReadTools`]: the
//! tools of the executor's spec that carry the review-read mark
//! ([`ReviewReadMark`]), in the order the spec registered them (#402). By
//! default these are `read_file`, `glob_search` and `grep_search`.
//!
//! The tool loop follows the Ask loop (`run_ask.rs`) and counts its turns the
//! same way, with three differences:
//!
//! 1. A call whose name is not one of the [`ReviewReadTools`] is not
//!    executed, even when the executor has the tool; the model gets an error
//!    result instead.
//! 2. At the tool turn limit the model is asked for its verdict instead of
//!    the loop just stopping: the tools of the turn that reaches the limit
//!    run and their results end with [`TOOL_LIMIT_NOTE`]; every call after
//!    that is answered, without running, with an error result carrying the
//!    same note (whatever its name), until the model writes text, for at
//!    most [`MAX_CALLS_AFTER_LIMIT`] calls. Past that, the vote is cut off
//!    ([`VoteAnswer::CutOff`]) and is a `no_verdict` vote whatever the model
//!    wrote so far: a text written while the model was still calling tools is
//!    not its final answer, so a verdict line in it is not counted.
//! 3. There is no progress notification and no HiL: every tool is read-only
//!    (the review refuses a marked tool whose risk level is high, #402).
//!
//! When the model stops calling tools by itself, the vote is the text of the
//! response that has no tool call ([`VoteAnswer::Final`]). When that response
//! has no text after the model called tools, the vote has no final answer
//! ([`VoteAnswer::NoFinalAnswer`]) and is a `no_verdict` vote too: a text the
//! model wrote earlier came with a tool call, before it saw that call's
//! result, so a verdict line in it is not counted either. (The system prompt
//! asks for a verdict line at the end of every response, so a model may well
//! write one in a response that also calls a tool.)
//!
//! How a turn is counted depends on the provider: the Copilot adapter returns
//! one tool call per response (calls the model makes at once arrive one by
//! one), so a turn is one call there, while a provider that returns several
//! calls in one response makes them one turn.
//!
//! The review still does not use `ExecutionParams`: the limit comes from
//! `RunReviewInput::max_tool_turns`
//! ([`DEFAULT_REVIEW_MAX_TOOL_TURNS`] by default).
//!
//! The loop also keeps a record of every call it handles (#396): the tool
//! name, the arguments the mark of its tool names
//! ([`ReviewReadMark::recorded_args`], #402), and what became of the call
//! ([`ToolCallStatus`]). With how the loop ended ([`VoteEnding`]), the
//! record becomes the vote's [`VoteToolReport`], which is returned whether
//! the loop ended with an answer or with a gateway error. The calls of the
//! response that makes the loop cut the vote off are not recorded: the loop
//! neither runs nor answers them.
//!
//! The vote deadline (#405) covers the whole loop: session creation, every
//! turn and every tool run. The loop stops only where it waits (for the
//! session or the model's answer, say): at its first wait after the
//! deadline it is dropped (and its session with it), the vote is
//! [`VoteAnswer::TimedOut`], and its report keeps the calls recorded so far
//! with [`VoteEnding::TimedOut`]. The local tool executor runs a built-in
//! read tool synchronously, so the loop cannot stop while such a tool runs.
//! A call whose tool is running at the deadline is recorded as soon as the
//! tool returns, with no wait in between, so it is in the report; the vote
//! then times out at the loop's next wait, and sending the tool results may
//! have begun by then. A tool that has not returned the grace
//! ([`super::VOTE_TIMEOUT_GRACE`]) after the deadline is left to the
//! collecting loop, which aborts the vote task: that vote has no report.

use super::{RunReviewError, VoteAnswer};
use crate::ports::llm_gateway::{GatewayError, LlmGateway, ToolResultMessage};
use crate::ports::tool_executor::ToolExecutorPort;
use crate::ports::tool_schema::ToolSchemaPort;
use quorum_domain::quorum::{ToolCallRecord, ToolCallStatus, VoteEnding, VoteToolReport};
#[cfg(doc)]
use quorum_domain::tool::entities::ReviewReadMark;
use quorum_domain::tool::entities::{RecordedToolArg, RiskLevel, ToolSpec};
use quorum_domain::{Model, ToolCall};
use tracing::{debug, info, warn};

/// The tools a voting model gets with `review.tools = read` (#402): the
/// definitions of the executor's [`ToolSpec`] that carry the
/// [`ReviewReadMark`], in the order the spec registered them. By default
/// these are quorum's own read-only tools `read_file`, `glob_search` and
/// `grep_search`, which read the working directory (`-w`) or the tree of
/// the PR's head commit.
///
/// It is the one list a review reads a vote's tools from: the schemas the
/// vote session is given, which calls the vote loop runs, the arguments the
/// record of each call keeps, the tool names in the vote's system prompt
/// and `review_tool_names` of the result. The review builds it once, before
/// any model is queried.
#[derive(Debug, Clone)]
pub struct ReviewReadTools {
    /// Name and the arguments its calls' records keep, in spec order
    tools: Vec<(String, Vec<RecordedToolArg>)>,
    /// The JSON schema of each tool, in the same order
    schemas: Vec<serde_json::Value>,
}

impl ReviewReadTools {
    /// Build the list from `spec`, with each tool's schema from
    /// `tool_schema`.
    ///
    /// Fails with [`RunReviewError::HighRiskReviewReadTool`] naming the
    /// first marked definition whose risk level is high, and with
    /// [`RunReviewError::NoReviewReadTools`] when no definition carries the
    /// mark: a review with read tools must not fall back to one without
    /// them.
    pub fn from_spec(
        spec: &ToolSpec,
        tool_schema: &dyn ToolSchemaPort,
    ) -> Result<Self, RunReviewError> {
        let mut tools = Vec::new();
        let mut schemas = Vec::new();
        for definition in spec.all() {
            let Some(mark) = definition.review_read_mark() else {
                continue;
            };
            if definition.risk_level == RiskLevel::High {
                return Err(RunReviewError::HighRiskReviewReadTool(
                    definition.name.clone(),
                ));
            }
            tools.push((definition.name.clone(), mark.recorded_args().to_vec()));
            schemas.push(tool_schema.tool_to_schema(definition));
        }
        if tools.is_empty() {
            return Err(RunReviewError::NoReviewReadTools);
        }
        Ok(Self { tools, schemas })
    }

    /// The names of the tools, in their order
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|(name, _)| name.as_str())
    }

    /// The JSON schemas of the tools, in their order: what the vote session
    /// is given
    pub(crate) fn schemas(&self) -> &[serde_json::Value] {
        &self.schemas
    }

    /// The arguments the record of a call to `name` keeps, or `None` when
    /// the vote is not given a tool named `name`
    fn recorded_args(&self, name: &str) -> Option<&[RecordedToolArg]> {
        self.tools
            .iter()
            .find(|(tool, _)| tool == name)
            .map(|(_, args)| args.as_slice())
    }
}

/// Default tool turn limit of a vote with read tools
/// (`RunReviewInput::max_tool_turns`).
pub const DEFAULT_REVIEW_MAX_TOOL_TURNS: usize = 10;

/// How many tool calls after the limit are answered with an error result
/// before the vote stops waiting for the model's text.
///
/// The calls after the limit are mostly calls the model made in the same
/// message as the call that reached the limit, before it saw the note: on
/// Copilot CLI 1.0.122 a model made up to 5 calls at once.
pub const MAX_CALLS_AFTER_LIMIT: usize = 10;

/// The note that asks a voting model for its verdict at the tool turn limit:
/// appended to the results of the turn that reaches the limit, and the error
/// result of every call after it.
pub const TOOL_LIMIT_NOTE: &str = "Tool turn limit reached. Do not call any more tools. Write your review now, ending with the verdict line.";

/// The note that ends the reasoning of a vote that was cut off
/// ([`VoteAnswer::CutOff`]), so a reader of the vote sees why it is a
/// `no_verdict` vote even when the text before the note has a verdict line.
pub const CUT_OFF_NOTE: &str = "[copilot-quorum] This vote was cut off: the model kept calling tools after the tool turn limit and wrote no final answer. Any text before this note was written while it was still calling tools, and is not counted as a vote.";

/// The note that ends the reasoning of a vote without a final answer
/// ([`VoteAnswer::NoFinalAnswer`]), for the same reason as [`CUT_OFF_NOTE`].
pub const NO_FINAL_ANSWER_NOTE: &str = "[copilot-quorum] This vote has no final answer: after calling tools, the model ended its turn without writing any text. Any text before this note was written while it was still calling tools, and is not counted as a vote.";

/// The record of `call` in the vote's tool report (#396), with the
/// arguments the mark of its tool names (#402): the ones that say what the
/// call read. A call to a name the vote was not given keeps no argument,
/// since the arguments of such a tool may hold anything (a command, the
/// content of a file). Which arguments a call keeps depends only on its
/// name, not on what became of it.
fn call_record(call: &ToolCall, status: ToolCallStatus, tools: &ReviewReadTools) -> ToolCallRecord {
    tools
        .recorded_args(&call.tool_name)
        .unwrap_or(&[])
        .iter()
        .fold(
            ToolCallRecord::new(&call.tool_name, status),
            |record, arg| record.with_arg_of(call, *arg),
        )
}

/// The reasoning recorded for a vote that is not read for a verdict line
/// ([`VoteAnswer::CutOff`] with [`CUT_OFF_NOTE`], [`VoteAnswer::NoFinalAnswer`]
/// with [`NO_FINAL_ANSWER_NOTE`]): the last text the model wrote (if any),
/// then `note`.
pub(crate) fn not_final_reasoning(last_text: &str, note: &str) -> String {
    if last_text.is_empty() {
        note.to_string()
    } else {
        format!("{}\n\n{}", last_text, note)
    }
}

/// The error result of a call to a tool that is not one of the
/// [`ReviewReadTools`].
fn not_available_message(tool_name: &str) -> String {
    format!("Tool '{}' is not available in this review.", tool_name)
}

/// Query a single model for a review vote in a session that may use only
/// `tools` (the [`ReviewReadTools`]), running the tool loop
/// described in the module docs. Returns the text of the response without a
/// tool call as [`VoteAnswer::Final`]; when the model called tools and that
/// response has no text, or when the loop stopped waiting for the model, it
/// returns the last text the model wrote as [`VoteAnswer::NoFinalAnswer`] or
/// [`VoteAnswer::CutOff`].
///
/// Returns the vote's tool report with the answer, also when the answer is a
/// gateway error: the report then holds the calls made before the error, and
/// its ending is [`VoteEnding::Error`].
///
/// Stops at the first wait of the loop after `deadline` (#405): the answer
/// is then [`VoteAnswer::TimedOut`], and the report holds the calls recorded
/// until then, with the ending [`VoteEnding::TimedOut`]. A call whose
/// synchronous tool was running at the deadline is among them, recorded
/// when its tool returned (see the module docs).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn query_model_for_review_with_read_tools(
    gateway: &dyn LlmGateway,
    tool_executor: &dyn ToolExecutorPort,
    model: &Model,
    system_prompt: &str,
    prompt: &str,
    tools: &ReviewReadTools,
    max_tool_turns: usize,
    deadline: tokio::time::Instant,
) -> (Result<VoteAnswer, GatewayError>, VoteToolReport) {
    // `calls` lives out here, so dropping the loop at the deadline keeps the
    // calls it recorded.
    let mut calls = Vec::new();
    let answer = match tokio::time::timeout_at(
        deadline,
        run_tool_loop(
            gateway,
            tool_executor,
            model,
            system_prompt,
            prompt,
            tools,
            max_tool_turns,
            &mut calls,
        ),
    )
    .await
    {
        Ok(answer) => answer,
        Err(_) => Ok(VoteAnswer::TimedOut),
    };
    let ending = match &answer {
        Ok(VoteAnswer::Final(_)) => VoteEnding::Final,
        Ok(VoteAnswer::CutOff(_)) => VoteEnding::CutOff,
        Ok(VoteAnswer::NoFinalAnswer(_)) => VoteEnding::NoFinalAnswer,
        Ok(VoteAnswer::TimedOut) => VoteEnding::TimedOut,
        Err(_) => VoteEnding::Error,
    };
    (answer, VoteToolReport::new(ending, calls))
}

/// The tool loop of [`query_model_for_review_with_read_tools`]. Pushes the
/// record of each call to `calls` as soon as the call is handled, so the
/// calls made before a gateway error stay recorded.
#[allow(clippy::too_many_arguments)]
async fn run_tool_loop(
    gateway: &dyn LlmGateway,
    tool_executor: &dyn ToolExecutorPort,
    model: &Model,
    system_prompt: &str,
    prompt: &str,
    tools: &ReviewReadTools,
    max_tool_turns: usize,
    calls: &mut Vec<ToolCallRecord>,
) -> Result<VoteAnswer, GatewayError> {
    let session = gateway
        .create_passed_tools_only_session(model, system_prompt)
        .await?;

    let mut response = session.send_with_tools(prompt, tools.schemas()).await?;
    // The last non-empty text of any response: what a vote that is not read
    // for a verdict keeps as its reasoning. The vote itself is the text of
    // the response without a tool call (see the end of this function).
    let mut last_text = response.text_content();

    let mut turn_count = 0usize;
    let mut calls_after_limit = 0usize;
    let mut cut_off = false;

    loop {
        let tool_calls = response.tool_calls();
        if tool_calls.is_empty() {
            break;
        }

        turn_count += 1;
        let after_limit = turn_count > max_tool_turns;
        if after_limit {
            if calls_after_limit + tool_calls.len() > MAX_CALLS_AFTER_LIMIT {
                warn!(
                    "Review vote by {} kept calling tools after the tool turn limit ({}); \
                     the vote is cut off and not counted",
                    model, max_tool_turns
                );
                cut_off = true;
                break;
            }
            calls_after_limit += tool_calls.len();
        }
        let at_limit = turn_count == max_tool_turns;

        let mut tool_result_messages = Vec::with_capacity(tool_calls.len());
        for call in &tool_calls {
            // The limit is checked before the name: after the limit every
            // call, whatever its name, gets the note that asks for the
            // verdict, so a call to a tool the model was not given does not
            // get an answer that invites it to try another tool.
            let (mut output, is_error, status) = if after_limit {
                (
                    TOOL_LIMIT_NOTE.to_string(),
                    true,
                    ToolCallStatus::AfterLimit,
                )
            } else if tools.recorded_args(&call.tool_name).is_none() {
                warn!(
                    "Review vote by {} called '{}', which it was not given; not executed",
                    model, call.tool_name
                );
                (
                    not_available_message(&call.tool_name),
                    true,
                    ToolCallStatus::NotAvailable,
                )
            } else {
                let result = tool_executor.execute(call).await;
                if result.is_success() {
                    (
                        result.output().unwrap_or("").to_string(),
                        false,
                        ToolCallStatus::Ok,
                    )
                } else {
                    let message = result
                        .error()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "Unknown error".to_string());
                    (message, true, ToolCallStatus::Error)
                }
            };
            calls.push(call_record(call, status, tools));
            if at_limit {
                output.push_str("\n\n");
                output.push_str(TOOL_LIMIT_NOTE);
            }

            if let Some(native_id) = call.native_id.clone() {
                tool_result_messages.push(ToolResultMessage {
                    tool_use_id: native_id,
                    tool_name: call.tool_name.clone(),
                    output,
                    is_error,
                    is_rejected: false,
                });
            } else {
                warn!(
                    "Missing native_id for tool call '{}'; skipping result.",
                    call.tool_name
                );
            }
        }

        debug!(
            "Review vote by {}: tool turn {}/{}: sending {} tool results",
            model,
            turn_count,
            max_tool_turns,
            tool_result_messages.len()
        );
        response = session.send_tool_results(&tool_result_messages).await?;
        let text = response.text_content();
        if !text.is_empty() {
            last_text = text;
        }
    }

    info!(
        "Review vote by {} finished after {} tool turns ({} calls answered after the limit)",
        model, turn_count, calls_after_limit
    );
    if cut_off {
        return Ok(VoteAnswer::CutOff(last_text));
    }
    // `response` is the response without a tool call that ended the loop.
    let final_text = response.text_content();
    Ok(if turn_count > 0 && final_text.is_empty() {
        warn!(
            "Review vote by {} ended without any text after calling tools; \
             the vote has no final answer and is not counted",
            model
        );
        VoteAnswer::NoFinalAnswer(last_text)
    } else {
        VoteAnswer::Final(final_text)
    })
}
