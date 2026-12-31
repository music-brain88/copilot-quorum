//! Votes with read tools for the headless review (#388).
//!
//! With `review.tools = read`, each voting model reads the repository with
//! quorum's own read-only tools before it votes. Its session may use only the
//! tools passed to it ([`LlmGateway::create_passed_tools_only_session`]), so
//! the provider's built-in tools that write files or run commands are not
//! available, and the tools passed are exactly [`REVIEW_READ_TOOLS`].
//!
//! The tool loop follows the Ask loop (`run_ask.rs`) and counts its turns the
//! same way, with three differences:
//!
//! 1. A call whose name is not one of [`REVIEW_READ_TOOLS`] is not executed;
//!    the model gets an error result instead.
//! 2. At the tool turn limit the model is asked for its verdict instead of
//!    the loop just stopping: the tools of the turn that reaches the limit
//!    run and their results end with [`TOOL_LIMIT_NOTE`]; every call after
//!    that is answered, without running, with an error result carrying the
//!    same note (whatever its name), until the model writes text, for at
//!    most [`MAX_CALLS_AFTER_LIMIT`] calls. Past that, the vote is cut off
//!    ([`VoteAnswer::CutOff`]) and is a `no_verdict` vote whatever the model
//!    wrote so far: a text written while the model was still calling tools is
//!    not its final answer, so a verdict line in it is not counted.
//! 3. There is no progress notification and no HiL: every tool is read-only.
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

use super::VoteAnswer;
use crate::ports::llm_gateway::{GatewayError, LlmGateway, ToolResultMessage};
use crate::ports::tool_executor::ToolExecutorPort;
use crate::ports::tool_schema::ToolSchemaPort;
use quorum_domain::Model;
use tracing::{debug, info, warn};

/// The tools a voting model gets with `review.tools = read`: quorum's own
/// read-only tools, which read the working directory (`-w`).
pub const REVIEW_READ_TOOLS: [&str; 3] = ["read_file", "glob_search", "grep_search"];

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

/// The error result of a call to a tool that is not one of
/// [`REVIEW_READ_TOOLS`].
fn not_available_message(tool_name: &str) -> String {
    format!("Tool '{}' is not available in this review.", tool_name)
}

/// The JSON schemas of [`REVIEW_READ_TOOLS`], built from the executor's
/// [`ToolSpec`](quorum_domain::tool::entities::ToolSpec).
///
/// Returns the first name the spec does not have as the error: a review
/// with read tools must not fall back to a review without them.
pub(crate) fn read_tools_schema(
    tool_executor: &dyn ToolExecutorPort,
    tool_schema: &dyn ToolSchemaPort,
) -> Result<Vec<serde_json::Value>, &'static str> {
    let spec = tool_executor.tool_spec();
    REVIEW_READ_TOOLS
        .iter()
        .map(|name| {
            spec.get(name)
                .map(|tool| tool_schema.tool_to_schema(tool))
                .ok_or(*name)
        })
        .collect()
}

/// Query a single model for a review vote in a session that may use only
/// `tools` (the schemas of [`REVIEW_READ_TOOLS`]), running the tool loop
/// described in the module docs. Returns the text of the response without a
/// tool call as [`VoteAnswer::Final`]; when the model called tools and that
/// response has no text, or when the loop stopped waiting for the model, it
/// returns the last text the model wrote as [`VoteAnswer::NoFinalAnswer`] or
/// [`VoteAnswer::CutOff`].
pub(crate) async fn query_model_for_review_with_read_tools(
    gateway: &dyn LlmGateway,
    tool_executor: &dyn ToolExecutorPort,
    model: &Model,
    system_prompt: &str,
    prompt: &str,
    tools: &[serde_json::Value],
    max_tool_turns: usize,
) -> Result<VoteAnswer, GatewayError> {
    let session = gateway
        .create_passed_tools_only_session(model, system_prompt)
        .await?;

    let mut response = session.send_with_tools(prompt, tools).await?;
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
            let (mut output, is_error) = if after_limit {
                (TOOL_LIMIT_NOTE.to_string(), true)
            } else if !REVIEW_READ_TOOLS.contains(&call.tool_name.as_str()) {
                warn!(
                    "Review vote by {} called '{}', which it was not given; not executed",
                    model, call.tool_name
                );
                (not_available_message(&call.tool_name), true)
            } else {
                let result = tool_executor.execute(call).await;
                if result.is_success() {
                    (result.output().unwrap_or("").to_string(), false)
                } else {
                    let message = result
                        .error()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "Unknown error".to_string());
                    (message, true)
                }
            };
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
