//! Vote and synthesis timeouts of the headless review (#405).
//!
//! The tests run on a paused clock (`start_paused = true`): a session that
//! never answers makes the runtime idle, so tokio moves the clock straight to
//! the next timer and no test waits in real time. Every call of `execute`
//! is wrapped in [`OUTER_LIMIT`], longer than any limit the review sets
//! itself, so a review that does not return fails the test instead of
//! hanging it.
//!
//! 審査の票と統合役の時間の上限のテスト。止めた時計で流すので、実際には待たない。
//! `execute` は、審査が自分で置く上限より長い外側の上限で包む。

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The test's own limit around `execute`: longer than any limit the review
/// sets itself.
const OUTER_LIMIT: Duration = Duration::from_secs(3600);

/// A session whose `send` never returns. Sets `dropped` when it is dropped.
struct SilentSession {
    model: Model,
    dropped: Arc<AtomicBool>,
}

impl SilentSession {
    fn new(model: Model) -> (Box<dyn LlmSession>, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        (
            Box::new(Self {
                model,
                dropped: Arc::clone(&dropped),
            }),
            dropped,
        )
    }
}

impl Drop for SilentSession {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl LlmSession for SilentSession {
    fn model(&self) -> &Model {
        &self.model
    }

    async fn send(&self, _content: &str) -> Result<String, GatewayError> {
        std::future::pending().await
    }
}

/// A session that answers `send` with `response` after `delay`.
struct SlowSession {
    model: Model,
    delay: Duration,
    response: String,
}

#[async_trait]
impl LlmSession for SlowSession {
    fn model(&self) -> &Model {
        &self.model
    }

    async fn send(&self, _content: &str) -> Result<String, GatewayError> {
        tokio::time::sleep(self.delay).await;
        Ok(self.response.clone())
    }
}

/// A session whose `send` fails with `error()`.
struct FailingSession {
    model: Model,
    error: fn() -> GatewayError,
}

#[async_trait]
impl LlmSession for FailingSession {
    fn model(&self) -> &Model {
        &self.model
    }

    async fn send(&self, _content: &str) -> Result<String, GatewayError> {
        Err((self.error)())
    }
}

/// A session with read tools that answers `send_with_tools` and
/// `send_tool_results` with the next scripted response, and never returns
/// once the responses run out.
struct ToolThenSilentSession {
    model: Model,
    responses: Mutex<VecDeque<LlmResponse>>,
}

impl ToolThenSilentSession {
    async fn next_or_silent(&self) -> Result<LlmResponse, GatewayError> {
        let next = self.responses.lock().unwrap().pop_front();
        match next {
            Some(response) => Ok(response),
            None => std::future::pending().await,
        }
    }
}

#[async_trait]
impl LlmSession for ToolThenSilentSession {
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
        _tools: &[serde_json::Value],
    ) -> Result<LlmResponse, GatewayError> {
        self.next_or_silent().await
    }

    async fn send_tool_results(
        &self,
        _results: &[ToolResultMessage],
    ) -> Result<LlmResponse, GatewayError> {
        self.next_or_silent().await
    }
}

fn silent_model() -> Model {
    Model::Custom("silent-model".to_string())
}

/// The `verdict` of `vote` as it is written in the JSON.
fn verdict_of(vote: &Vote) -> String {
    serde_json::to_value(vote.verdict)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

/// The vote of `model` in `output`.
fn vote_of<'a>(output: &'a RunReviewOutput, model: &Model) -> &'a Vote {
    output
        .votes
        .iter()
        .find(|v| v.model == model.to_string())
        .unwrap_or_else(|| panic!("no vote of {}", model))
}

/// Run `input` through `use_case` within [`OUTER_LIMIT`], and return the
/// output with the time the review took on the (paused) clock.
async fn run_within_outer_limit(
    use_case: &RunReviewUseCase,
    input: RunReviewInput,
) -> (RunReviewOutput, Duration) {
    let start = tokio::time::Instant::now();
    let output = tokio::time::timeout(
        OUTER_LIMIT,
        use_case.execute(input, &crate::ports::agent_progress::NoAgentProgress),
    )
    .await
    .expect("the review did not return within the test's outer limit")
    .expect("the review failed");
    (output, start.elapsed())
}

fn three_models_with_silent() -> ModelConfig {
    model_config(
        vec![Model::ClaudeSonnet45, Model::Gpt53Codex, silent_model()],
        Model::ClaudeSonnet45,
    )
}

// ==================== Fails before #405 ====================

// #405: one model never answers, the other two approve. The review returns
// within the vote timeout with the two votes and the tally; the silent
// model's vote is kept as `timed_out`, not cast, and its session is dropped.
#[tokio::test(start_paused = true)]
async fn test_silent_vote_times_out_and_the_other_votes_decide() {
    let (silent, silent_dropped) = SilentSession::new(silent_model());
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        silent,
        // Moderator synthesis session
        scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
    ]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new("diff --git a b", three_models_with_silent());

    let (output, elapsed) = run_within_outer_limit(&use_case, input).await;

    assert!(output.quorum_met);
    assert!(output.approved);
    assert_eq!(output.votes.len(), 3);
    let silent_vote = vote_of(&output, &silent_model());
    assert_eq!(verdict_of(silent_vote), "timed_out");
    assert!(!silent_vote.is_cast());
    assert!(silent_vote.tool_report.is_none());
    assert_eq!(
        output.synthesis.as_ref().unwrap().conclusion,
        "Two reviewers approved."
    );
    assert_eq!(gateway.remaining_sessions(), 0);
    assert!(silent_dropped.load(Ordering::SeqCst));
    // The default vote timeout is 300 seconds.
    assert!(elapsed >= Duration::from_secs(300), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(305), "{elapsed:?}");
}

// #405: when no model answers, every vote is `timed_out` and the quorum is
// not met; the moderator is not asked.
#[tokio::test(start_paused = true)]
async fn test_all_votes_silent_is_quorum_not_met() {
    let (first, _) = SilentSession::new(Model::ClaudeSonnet45);
    let (second, _) = SilentSession::new(Model::Gpt53Codex);
    let gateway = Arc::new(ScriptedGateway::new(vec![first, second]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );

    let (output, _) = run_within_outer_limit(&use_case, input).await;

    assert!(!output.quorum_met);
    assert!(!output.approved);
    assert!(output.synthesis.is_none());
    assert_eq!(output.votes.len(), 2);
    for vote in &output.votes {
        assert_eq!(verdict_of(vote), "timed_out");
        assert!(!vote.is_cast());
    }
    // Only the two vote sessions were created: no moderator session.
    assert_eq!(gateway.kinds().len(), 2);
}

// #405: a vote with read tools that times out keeps the calls it made
// before the timeout in its tool report, whose ending is `timed_out`.
#[tokio::test(start_paused = true)]
async fn test_silent_read_tools_vote_keeps_its_tool_report() {
    let session = ToolThenSilentSession {
        model: Model::Gpt53Codex,
        responses: Mutex::new(VecDeque::from(vec![tool_use(
            Some("Let me read the file."),
            &[("t1", "read_file")],
        )])),
    };
    let gateway = Arc::new(ScriptedGateway::new(vec![Box::new(session)]));
    let executor = Arc::new(RecordingToolExecutor::with_read_tools_and_more());
    let use_case = RunReviewUseCase::new(gateway.clone())
        .with_tools(executor.clone(), Arc::new(NameOnlySchema));
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
    )
    .with_tools(ReviewTools::Read);

    let (output, _) = run_within_outer_limit(&use_case, input).await;

    assert!(!output.quorum_met);
    let vote = vote_of(&output, &Model::Gpt53Codex);
    assert_eq!(verdict_of(vote), "timed_out");
    let report = vote.tool_report.as_ref().expect("a tool report");
    assert_eq!(
        serde_json::to_value(report.ending()).unwrap(),
        serde_json::json!("timed_out")
    );
    assert_eq!(report.calls().len(), 1);
    assert_eq!(report.calls()[0].tool, "read_file");
    assert_eq!(report.calls()[0].status, ToolCallStatus::Ok);
    assert_eq!(executor.executed(), vec!["read_file".to_string()]);
}

// #405: the votes meet the quorum, but the moderator never answers. The
// review returns the votes and the tally without a synthesis, within the
// synthesis timeout after the votes.
#[tokio::test(start_paused = true)]
async fn test_silent_moderator_returns_votes_and_tally() {
    let (moderator, moderator_dropped) = SilentSession::new(Model::ClaudeSonnet45);
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        moderator,
    ]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );

    let (output, elapsed) = run_within_outer_limit(&use_case, input).await;

    assert!(output.quorum_met);
    assert!(output.approved);
    assert!(output.synthesis.is_none());
    assert_eq!(output.votes.len(), 2);
    assert!(output.votes.iter().all(|v| v.is_cast()));
    assert!(moderator_dropped.load(Ordering::SeqCst));
    // The default synthesis timeout is 90 seconds.
    assert!(elapsed >= Duration::from_secs(90), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(95), "{elapsed:?}");
}

// #405: the votes meet the quorum and reject, but the moderator's session
// cannot be created. The review returns the votes and the tally (rejected)
// without a synthesis instead of failing.
#[tokio::test(start_paused = true)]
async fn test_moderator_session_error_returns_votes_and_tally() {
    // No session is left for the moderator: its creation fails.
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Unsafe.\n\nVERDICT: REJECT"),
        scripted(Model::Gpt53Codex, "Broken.\n\nVERDICT: REJECT"),
    ]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );

    let (output, _) = run_within_outer_limit(&use_case, input).await;

    assert!(output.quorum_met);
    assert!(!output.approved);
    assert!(output.synthesis.is_none());
    assert_eq!(output.votes.len(), 2);
    assert!(output.votes.iter().all(|v| v.is_reject()));
}

// #405: the votes meet the quorum, but the moderator's `send` fails. The
// review returns the votes and the tally without a synthesis.
#[tokio::test(start_paused = true)]
async fn test_moderator_send_error_returns_votes_and_tally() {
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        Box::new(FailingSession {
            model: Model::ClaudeSonnet45,
            error: || GatewayError::RequestFailed("moderator failed".to_string()),
        }),
    ]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );

    let (output, _) = run_within_outer_limit(&use_case, input).await;

    assert!(output.quorum_met);
    assert!(output.approved);
    assert!(output.synthesis.is_none());
    assert_eq!(gateway.remaining_sessions(), 0);
}

// ==================== Passes before and after #405 ====================

// A vote that answers late, but within the vote timeout (the 4 min 50 s of
// the review in #405), is counted like any other vote.
#[tokio::test(start_paused = true)]
async fn test_slow_vote_within_the_timeout_is_counted() {
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        Box::new(SlowSession {
            model: Model::Gpt53Codex,
            delay: Duration::from_secs(290),
            response: "LGTM after a long look.\n\nVERDICT: APPROVE".to_string(),
        }),
        scripted(Model::ClaudeSonnet45, "Both reviewers approved."),
    ]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );

    let (output, elapsed) = run_within_outer_limit(&use_case, input).await;

    assert!(output.quorum_met);
    assert!(output.approved);
    assert!(output.votes.iter().all(|v| v.is_approve()));
    assert_eq!(
        output.synthesis.as_ref().unwrap().conclusion,
        "Both reviewers approved."
    );
    assert!(elapsed >= Duration::from_secs(290), "{elapsed:?}");
}

// A timeout the provider itself reports (`GatewayError::Timeout`, e.g. the
// Copilot session creation timeout) stays a `model_error` vote: only the
// review's own vote timeout makes a `timed_out` vote.
#[tokio::test(start_paused = true)]
async fn test_provider_timeout_error_stays_model_error() {
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        Box::new(FailingSession {
            model: silent_model(),
            error: || GatewayError::Timeout,
        }),
        scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
    ]));
    let use_case = RunReviewUseCase::new(gateway.clone());
    let input = RunReviewInput::new("diff --git a b", three_models_with_silent());

    let (output, _) = run_within_outer_limit(&use_case, input).await;

    assert!(output.quorum_met);
    assert!(output.approved);
    assert_eq!(verdict_of(vote_of(&output, &silent_model())), "model_error");
}

// ==================== After #405: the settings and the output ====================

// `vote_timeout` sets the deadline of every vote, and the reasoning of a
// timed-out vote names it.
#[tokio::test(start_paused = true)]
async fn test_vote_timeout_sets_the_deadline_and_the_reasoning() {
    let (silent, _) = SilentSession::new(silent_model());
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        silent,
        scripted(Model::ClaudeSonnet45, "Two reviewers approved."),
    ]));
    let use_case = RunReviewUseCase::new(gateway);
    let input = RunReviewInput::new("diff --git a b", three_models_with_silent())
        .with_vote_timeout(Duration::from_secs(30));

    let (output, elapsed) = run_within_outer_limit(&use_case, input).await;

    assert!(elapsed >= Duration::from_secs(30), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(35), "{elapsed:?}");
    let silent_vote = vote_of(&output, &silent_model());
    assert_eq!(silent_vote.verdict, VoteVerdict::TimedOut);
    assert_eq!(
        silent_vote.reasoning,
        "[copilot-quorum] This vote timed out: the model did not answer within 30 seconds \
         (review.vote_timeout_secs). It is not counted as a vote."
    );
    assert!(output.synthesis_error.is_none());
}

// `synthesis_timeout` limits the moderator, and `synthesis_error` says why
// there is no synthesis.
#[tokio::test(start_paused = true)]
async fn test_synthesis_timeout_and_synthesis_error() {
    let (moderator, _) = SilentSession::new(Model::ClaudeSonnet45);
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        moderator,
    ]));
    let use_case = RunReviewUseCase::new(gateway);
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    )
    .with_synthesis_timeout(Duration::from_secs(10));

    let (output, elapsed) = run_within_outer_limit(&use_case, input).await;

    assert!(elapsed >= Duration::from_secs(10), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    assert!(output.synthesis.is_none());
    assert_eq!(
        output.synthesis_error.as_deref(),
        Some(
            "the moderator claude-sonnet-4.5 did not answer within 10 seconds \
             (review.synthesis_timeout_secs)"
        )
    );
}

// A moderator whose session cannot be created leaves `synthesis_error` with
// the gateway's error; a review below the quorum floor has none (the
// moderator was not asked).
#[tokio::test(start_paused = true)]
async fn test_synthesis_error_of_a_failed_moderator_and_of_no_quorum() {
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
    ]));
    let use_case = RunReviewUseCase::new(gateway);
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );
    let (output, _) = run_within_outer_limit(&use_case, input).await;
    let reason = output.synthesis_error.expect("a synthesis error");
    assert!(
        reason.starts_with("the moderator claude-sonnet-4.5 failed: "),
        "{reason}"
    );
    assert!(reason.contains("no more sessions"), "{reason}");

    let (first, _) = SilentSession::new(Model::ClaudeSonnet45);
    let (second, _) = SilentSession::new(Model::Gpt53Codex);
    let gateway = Arc::new(ScriptedGateway::new(vec![first, second]));
    let use_case = RunReviewUseCase::new(gateway);
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(
            vec![Model::ClaudeSonnet45, Model::Gpt53Codex],
            Model::ClaudeSonnet45,
        ),
    );
    let (output, _) = run_within_outer_limit(&use_case, input).await;
    assert!(!output.quorum_met);
    assert!(output.synthesis_error.is_none());
}

// The `quorum_result` event (JSONL and Lua `votes_json`) carries the
// timed-out vote as `verdict: "timed_out"`, and a met quorum without a
// synthesis as `quorum_met: true` with no `synthesis`.
#[tokio::test(start_paused = true)]
async fn test_timed_out_vote_and_missing_synthesis_published() {
    struct RecordingPublisher {
        events: Mutex<Vec<AppEvent>>,
    }
    impl EventPublisher for RecordingPublisher {
        fn publish(&self, event: AppEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    let (silent, _) = SilentSession::new(silent_model());
    let (moderator, _) = SilentSession::new(Model::ClaudeSonnet45);
    let gateway = Arc::new(ScriptedGateway::new(vec![
        scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
        scripted(Model::Gpt53Codex, "LGTM.\n\nVERDICT: APPROVE"),
        silent,
        moderator,
    ]));
    let publisher = Arc::new(RecordingPublisher {
        events: Mutex::new(Vec::new()),
    });
    let use_case = RunReviewUseCase::new(gateway).with_event_publisher(publisher.clone());
    let input = RunReviewInput::new("diff --git a b", three_models_with_silent());

    let (output, _) = run_within_outer_limit(&use_case, input).await;
    assert!(output.quorum_met && output.approved);

    let events = publisher.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    let AppEvent::QuorumResult(payload) = &events[0] else {
        panic!("expected a QuorumResult event");
    };
    assert_eq!(payload.quorum_met, Some(true));
    assert!(payload.approved);
    assert!(payload.synthesis.is_none());
    let json = serde_json::to_value(payload.as_ref()).unwrap();
    assert!(json.get("synthesis").is_none());
    let verdicts: Vec<&str> = json["votes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["verdict"].as_str().unwrap())
        .collect();
    assert_eq!(verdicts.iter().filter(|v| **v == "timed_out").count(), 1);
    assert_eq!(verdicts.iter().filter(|v| **v == "approve").count(), 2);
}

// A huge vote timeout (the largest `review.vote_timeout_secs` accepts, and
// more) does not overflow the deadline: the review runs as usual.
#[tokio::test(start_paused = true)]
async fn test_huge_timeouts_do_not_overflow() {
    for secs in [i64::MAX as u64, u64::MAX] {
        let gateway = Arc::new(ScriptedGateway::new(vec![
            scripted(Model::ClaudeSonnet45, "Looks safe.\n\nVERDICT: APPROVE"),
            scripted(Model::ClaudeSonnet45, "Approved."),
        ]));
        let use_case = RunReviewUseCase::new(gateway);
        let input = RunReviewInput::new(
            "diff --git a b",
            model_config(vec![Model::ClaudeSonnet45], Model::ClaudeSonnet45),
        )
        .with_vote_timeout(Duration::from_secs(secs))
        .with_synthesis_timeout(Duration::from_secs(secs));

        let (output, _) = run_within_outer_limit(&use_case, input).await;

        assert!(output.quorum_met && output.approved);
        assert!(output.synthesis.is_some());
    }
}

// `deadline_after` does not panic near the largest `Instant` it can
// represent (a vote deadline there, from a `--vote-timeout` just short of
// the overflow, makes the safety net's deadline `deadline_after(vote
// deadline, grace)`), and returns a time no earlier than the one it is
// given.
#[test]
fn test_deadline_after_does_not_panic_near_the_largest_instant() {
    let now = Instant::now();
    // The largest whole second `s` with `now + s` representable: `fits`
    // always fits, `overflows` always overflows.
    let (mut fits, mut overflows) = (0u64, u64::MAX);
    while overflows - fits > 1 {
        let mid = fits + (overflows - fits) / 2;
        if now.checked_add(Duration::from_secs(mid)).is_some() {
            fits = mid;
        } else {
            overflows = mid;
        }
    }
    let near_max = now + Duration::from_secs(fits);

    for timeout in [
        Duration::ZERO,
        Duration::from_secs(1),
        VOTE_TIMEOUT_GRACE,
        Duration::from_secs(u64::MAX),
        Duration::MAX,
    ] {
        let deadline = deadline_after(near_max, timeout);
        assert!(deadline >= near_max, "{timeout:?}");
    }
}

// ==================== After #405: the safety net ====================

/// A tool executor whose every call blocks its thread for `block` (it never
/// yields), so the timer of the vote task cannot fire while it runs.
struct BlockingToolExecutor {
    inner: RecordingToolExecutor,
    block: Duration,
}

#[async_trait]
impl ToolExecutorPort for BlockingToolExecutor {
    fn tool_spec(&self) -> &ToolSpec {
        self.inner.tool_spec()
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        std::thread::sleep(self.block);
        self.inner.result(call)
    }

    fn execute_sync(&self, call: &ToolCall) -> ToolResult {
        std::thread::sleep(self.block);
        self.inner.result(call)
    }
}

// A vote task stuck in a call that never yields cannot stop itself at the
// deadline. The collecting loop stops waiting the grace after the deadline,
// aborts the task, and records a `timed_out` vote without a tool report
// (the report was inside the task). Runs on the real clock: a blocked
// worker thread cannot be skipped over by a paused clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_safety_net_aborts_a_vote_task_that_never_yields() {
    let session = ToolThenSilentSession {
        model: Model::Gpt53Codex,
        responses: Mutex::new(VecDeque::from(vec![tool_use(None, &[("t1", "read_file")])])),
    };
    let gateway = Arc::new(ScriptedGateway::new(vec![Box::new(session)]));
    let executor = Arc::new(BlockingToolExecutor {
        inner: RecordingToolExecutor::with_read_tools_and_more(),
        block: Duration::from_secs(2),
    });
    let use_case = RunReviewUseCase::new(gateway)
        .with_tools(executor, Arc::new(NameOnlySchema))
        .with_vote_timeout_grace(Duration::from_millis(100));
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
    )
    .with_tools(ReviewTools::Read)
    .with_vote_timeout(Duration::from_millis(50));

    let start = std::time::Instant::now();
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        use_case.execute(input, &crate::ports::agent_progress::NoAgentProgress),
    )
    .await
    .expect("the review did not return within the test's outer limit")
    .expect("the review failed");
    let elapsed = start.elapsed();

    // Returned by the safety net (50 ms + 100 ms), not after the 2 s call.
    assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
    assert!(!output.quorum_met);
    let vote = vote_of(&output, &Model::Gpt53Codex);
    assert_eq!(vote.verdict, VoteVerdict::TimedOut);
    assert!(vote.tool_report.is_none());
}

// ==================== After #405: a tool running at the deadline ====================

/// A [`BlockingToolExecutor`] that also records, on the real clock, when
/// each call started and when it ended.
struct TimedBlockingToolExecutor {
    inner: BlockingToolExecutor,
    times: Mutex<Vec<(std::time::Instant, std::time::Instant)>>,
}

#[async_trait]
impl ToolExecutorPort for TimedBlockingToolExecutor {
    fn tool_spec(&self) -> &ToolSpec {
        self.inner.tool_spec()
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let started = std::time::Instant::now();
        let result = self.inner.execute(call).await;
        let ended = std::time::Instant::now();
        self.times.lock().unwrap().push((started, ended));
        result
    }

    fn execute_sync(&self, call: &ToolCall) -> ToolResult {
        let started = std::time::Instant::now();
        let result = self.inner.execute_sync(call);
        let ended = std::time::Instant::now();
        self.times.lock().unwrap().push((started, ended));
        result
    }
}

// A call whose tool is still running at the vote deadline. The tool runs
// synchronously, so the vote cannot stop while it runs: the loop records
// the call as soon as the tool returns, and the vote times out at its next
// wait (the model's answer to the tool result, which never comes). The vote
// is `timed_out`, and its report ends `timed_out` with that call in it.
// Runs on the real clock with the default grace (5 s): the tool returns
// well within the grace, so the vote stops by itself and keeps its report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_call_running_at_the_deadline_is_recorded_once_its_tool_returns() {
    let vote_timeout = Duration::from_millis(500);
    let session = ToolThenSilentSession {
        model: Model::Gpt53Codex,
        responses: Mutex::new(VecDeque::from(vec![tool_use(None, &[("t1", "read_file")])])),
    };
    let gateway = Arc::new(ScriptedGateway::new(vec![Box::new(session)]));
    let executor = Arc::new(TimedBlockingToolExecutor {
        inner: BlockingToolExecutor {
            inner: RecordingToolExecutor::with_read_tools_and_more(),
            block: Duration::from_secs(2),
        },
        times: Mutex::new(Vec::new()),
    });
    let use_case =
        RunReviewUseCase::new(gateway).with_tools(executor.clone(), Arc::new(NameOnlySchema));
    let input = RunReviewInput::new(
        "diff --git a b",
        model_config(vec![Model::Gpt53Codex], Model::ClaudeSonnet45),
    )
    .with_tools(ReviewTools::Read)
    .with_vote_timeout(vote_timeout);

    let start = std::time::Instant::now();
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        use_case.execute(input, &crate::ports::agent_progress::NoAgentProgress),
    )
    .await
    .expect("the review did not return within the test's outer limit")
    .expect("the review failed");

    // The premise: the call started before the deadline and ended after it.
    // The review sets the deadline after `start` and before the vote's
    // first call, so the deadline is no earlier than `start + vote_timeout`
    // and no later than `call_started + vote_timeout`.
    let times = executor.times.lock().unwrap().clone();
    assert_eq!(times.len(), 1, "the tool was not called exactly once");
    let (call_started, call_ended) = times[0];
    assert!(
        call_started < start + vote_timeout,
        "the call started after the deadline"
    );
    assert!(
        call_ended > call_started + vote_timeout,
        "the call ended before the deadline"
    );

    assert!(!output.quorum_met);
    let vote = vote_of(&output, &Model::Gpt53Codex);
    assert_eq!(vote.verdict, VoteVerdict::TimedOut);
    let report = vote.tool_report.as_ref().expect("a tool report");
    assert_eq!(report.ending(), VoteEnding::TimedOut);
    assert_eq!(report.calls().len(), 1);
    assert_eq!(report.calls()[0].tool, "read_file");
    assert_eq!(report.calls()[0].status, ToolCallStatus::Ok);
}
