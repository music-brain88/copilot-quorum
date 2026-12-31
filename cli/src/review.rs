//! Headless `review` subcommand (#300, RFC Discussion #304 D2).
//!
//! A thin wrapper over the headless `TuiApp` core: build it, spawn a Review
//! interaction (`InteractionForm::Review`), await its completion via
//! `run_headless_until`, then format `InteractionResult::ReviewResult` to
//! stdout. This is not a fork of the one-shot agent path below it in
//! `main.rs` — it reuses the same actor/event plumbing every other
//! interaction form does, so JSONL logging and Lua `QuorumResult` events
//! come along for free.

use anyhow::{Context, Result};
use quorum_application::QuorumConfig;
use quorum_application::{
    ContextLoaderPort, ConversationLogger, LlmGateway, ScriptingEnginePort, ToolExecutorPort,
    ToolSchemaPort,
};
use quorum_domain::{
    InteractionForm, InteractionResult, QuorumResultPayload, QuorumTarget, QuorumTopic,
    ReviewPromptTemplate, SynthesisResult, Vote, VoteResult,
};
use quorum_presentation::{InteractionOutcome, ReviewArgs, ReviewOutputFormat, TuiApp};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;

/// Exit codes per Issue #300: 0 = approved, 1 = rejected, 2 = execution error.
///
/// A review whose quorum was not met (fewer configured `models.review` cast a
/// vote than `review.quorum` requires, #339) is neither approved nor rejected
/// and also exits with 2. `--output json` still prints the record, with
/// `"quorum_met": false`, so the caller can see which votes are missing.
const EXIT_APPROVED: i32 = 0;
const EXIT_REJECTED: i32 = 1;
const EXIT_ERROR: i32 = 2;

#[allow(clippy::too_many_arguments)]
pub async fn run(
    args: ReviewArgs,
    gateway: Arc<dyn LlmGateway>,
    tool_executor: Arc<dyn ToolExecutorPort>,
    tool_schema: Arc<dyn ToolSchemaPort>,
    context_loader: Arc<dyn ContextLoaderPort>,
    shared_config: Arc<Mutex<QuorumConfig>>,
    conversation_logger: Arc<dyn ConversationLogger>,
    scripting_engine: Arc<dyn ScriptingEnginePort>,
) -> Result<i32> {
    let (diff, pr, title) = match (args.pr, &args.diff) {
        (Some(pr), _) => {
            let (diff, title) = fetch_pr_diff(pr).await?;
            (diff, Some(pr), title)
        }
        (None, Some(path)) => {
            let diff = tokio::fs::read_to_string(path)
                .await
                .with_context(|| format!("failed to read diff file: {}", path.display()))?;
            (diff, None, None)
        }
        (None, None) => {
            let mut diff = String::new();
            tokio::io::stdin()
                .read_to_string(&mut diff)
                .await
                .context("failed to read diff from stdin")?;
            if diff.trim().is_empty() {
                anyhow::bail!(
                    "no diff provided — use --pr, --diff, or pipe a diff to stdin \
                     (e.g. `git diff main...feature | copilot-quorum review`)"
                );
            }
            (diff, None, None)
        }
    };

    let pr_context = pr.map(|pr| match &title {
        Some(t) => format!("PR #{}: {}", pr, t),
        None => format!("PR #{}", pr),
    });
    let material =
        ReviewPromptTemplate::build_material(&diff, args.focus.as_deref(), pr_context.as_deref());
    let label = match pr {
        Some(pr) => format!("Review PR #{}", pr),
        None => "Review diff".to_string(),
    };

    // No clipboard, no --listen: review is a one-shot, non-interactive
    // process (`TuiApp` already defaults clipboard to `NoClipboard`).
    // No supervisor reporter either (#354): `review` typically runs inside a
    // pane another agent already owns, so it never reports its status to
    // herdr, whatever `supervisor.reporter` says. JSONL logging and Lua
    // subscribers are unaffected.
    let mut tui_app = TuiApp::new_with_logger(
        gateway,
        tool_executor,
        tool_schema,
        context_loader,
        shared_config,
        conversation_logger,
        None,
    )
    .with_scripting_engine(scripting_engine);

    let interaction_id = tui_app
        .spawn_root_interaction(InteractionForm::Review, label, material)
        .await?;

    match tui_app.run_headless_until(interaction_id).await? {
        InteractionOutcome::Completed(InteractionResult::ReviewResult {
            approved,
            quorum_met,
            votes,
            synthesis,
        }) => {
            if !quorum_met {
                // `RunReviewUseCase` leaves exactly one vote per distinct
                // configured review model (a failed or crashed model becomes
                // `model_error`, an answer without a verdict line
                // `no_verdict`), so `votes.len()` is the configured model
                // count, not just the number of models that cast a vote.
                let cast = votes.iter().filter(|v| v.is_cast()).count();
                eprintln!(
                    "Review quorum not met: {} of {} review models cast a vote \
                     (see `review.quorum`); the review is neither approved nor rejected",
                    cast,
                    votes.len()
                );
            }
            print_output(args.output, pr, title, votes, quorum_met, synthesis)?;
            Ok(exit_code(approved, quorum_met))
        }
        InteractionOutcome::Completed(other) => {
            anyhow::bail!("unexpected interaction result for review: {:?}", other);
        }
        InteractionOutcome::Failed(error) => {
            eprintln!("Review failed: {}", error);
            Ok(EXIT_ERROR)
        }
        InteractionOutcome::Interrupted => {
            eprintln!("Review interrupted before completion");
            Ok(EXIT_ERROR)
        }
    }
}

/// Map a completed review to its exit code. The quorum check comes first:
/// below the floor the vote outcome is not a decision at all.
fn exit_code(approved: bool, quorum_met: bool) -> i32 {
    match (quorum_met, approved) {
        (false, _) => EXIT_ERROR,
        (true, true) => EXIT_APPROVED,
        (true, false) => EXIT_REJECTED,
    }
}

fn print_output(
    output: ReviewOutputFormat,
    pr: Option<u64>,
    title: Option<String>,
    votes: Vec<Vote>,
    quorum_met: bool,
    synthesis: Option<SynthesisResult>,
) -> Result<()> {
    match output {
        ReviewOutputFormat::Synthesis => {
            // No synthesis when the quorum was not met: nothing on stdout,
            // the reason already went to stderr.
            if let Some(synthesis) = synthesis {
                println!("{}", synthesis.conclusion);
            }
        }
        ReviewOutputFormat::Json => {
            let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let record = build_json_record(pr, title, votes, quorum_met, synthesis, timestamp);
            println!("{}", serde_json::to_string_pretty(&record)?);
        }
    }
    Ok(())
}

/// Build the `quorum_result` v1 record for `--output json`.
///
/// `QuorumTarget::pr_review` already returns `None` when neither `pr` nor
/// `title` is known (e.g. a bare stdin diff) — pass it straight through
/// rather than wrapping it in `Some(..)`, so `target` is omitted from the
/// record entirely instead of serializing as `"target": {}`.
///
/// `quorum_met` is always emitted for `pr_review` (#339); when it is `false`,
/// `approved` is forced to `false` and `synthesis` is omitted.
fn build_json_record(
    pr: Option<u64>,
    title: Option<String>,
    votes: Vec<Vote>,
    quorum_met: bool,
    synthesis: Option<SynthesisResult>,
    timestamp: String,
) -> serde_json::Value {
    let vote_result = VoteResult::from_votes(votes);
    let target = QuorumTarget::pr_review(pr, title);
    let mut payload = QuorumResultPayload::new(QuorumTopic::PrReview, target, &vote_result)
        .with_quorum_met(quorum_met);
    if let Some(synthesis) = synthesis {
        payload = payload.with_synthesis(synthesis);
    }
    payload.to_record(timestamp)
}

/// Fetch a PR's diff and title via the `gh` CLI.
///
/// Title lookup failure is non-fatal (falls back to `None`) — the diff is
/// the only thing the review actually needs; the title is just nicer output.
async fn fetch_pr_diff(pr: u64) -> Result<(String, Option<String>)> {
    let diff_output = tokio::process::Command::new("gh")
        .args(["pr", "diff", &pr.to_string()])
        .output()
        .await
        .context("failed to run `gh pr diff` (is the `gh` CLI installed and authenticated?)")?;
    if !diff_output.status.success() {
        anyhow::bail!(
            "`gh pr diff {}` failed: {}",
            pr,
            String::from_utf8_lossy(&diff_output.stderr).trim()
        );
    }
    let diff = String::from_utf8_lossy(&diff_output.stdout).into_owned();

    let title = tokio::process::Command::new("gh")
        .args([
            "pr",
            "view",
            &pr.to_string(),
            "--json",
            "title",
            "-q",
            ".title",
        ])
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|title| !title.is_empty());

    Ok((diff, title))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_votes() -> Vec<Vote> {
        vec![Vote::approve("claude-opus-4.5", "Looks safe")]
    }

    fn sample_synthesis() -> SynthesisResult {
        SynthesisResult::new("claude-opus-4.5", "Looks good, ship it.")
    }

    // Regression test: `--diff` / stdin review (no --pr, so no title either)
    // must omit `target` entirely, per the `quorum_result` contract
    // ("target: object? — omitted when absent", docs/reference/logging.md).
    // This previously serialized as `"target": {}` because the caller always
    // wrapped `QuorumTarget::pr_review(..)` in `Some(..)`.
    #[test]
    fn json_record_omits_target_for_diff_or_stdin_review() {
        let record = build_json_record(
            None,
            None,
            sample_votes(),
            true,
            Some(sample_synthesis()),
            "2026-07-04T00:00:00.000Z".to_string(),
        );
        assert!(
            record.get("target").is_none(),
            "expected no `target` key, got: {}",
            record
        );
    }

    #[test]
    fn json_record_includes_target_for_pr_review() {
        let record = build_json_record(
            Some(123),
            Some("Fix the bug".to_string()),
            sample_votes(),
            true,
            Some(sample_synthesis()),
            "2026-07-04T00:00:00.000Z".to_string(),
        );
        assert_eq!(record["target"]["pr"], 123);
        assert_eq!(record["target"]["title"], "Fix the bug");
        assert_eq!(record["quorum_met"], true);
        assert_eq!(record["approved"], true);
    }

    #[test]
    fn exit_code_follows_quorum_then_vote() {
        assert_eq!(exit_code(true, true), EXIT_APPROVED);
        assert_eq!(exit_code(false, true), EXIT_REJECTED);
        assert_eq!(exit_code(false, false), EXIT_ERROR);
        // Defensive: even if `approved` were somehow true, a review below its
        // quorum floor must not exit as approved.
        assert_eq!(exit_code(true, false), EXIT_ERROR);
    }

    // #339 (5): a review below its quorum floor exits with 2 and its JSON
    // record says `"quorum_met": false`, keeps every vote (so the caller can
    // see which model is missing) and carries no synthesis.
    #[test]
    fn quorum_not_met_exits_2_and_json_reports_quorum_met_false() {
        let votes = vec![
            Vote::approve("claude-sonnet-4.5", "Looks safe"),
            Vote::model_error("unavailable-model", "model unavailable"),
        ];
        assert_eq!(exit_code(false, false), 2);

        let record = build_json_record(
            Some(123),
            None,
            votes,
            false,
            None,
            "2026-12-27T00:00:00.000Z".to_string(),
        );
        assert_eq!(record["quorum_met"], false);
        assert_eq!(record["approved"], false);
        assert_eq!(record["topic"], "pr_review");
        let votes = record["votes"].as_array().unwrap();
        assert_eq!(votes.len(), 2);
        assert_eq!(votes[1]["model"], "unavailable-model");
        assert_eq!(votes[1]["verdict"], "model_error");
        assert!(record.get("synthesis").is_none());
    }

    // #340: a response without a verdict line appears in the JSON record as
    // `"verdict": "no_verdict"` with the full response as `reasoning`, and
    // does not move `approved` (1 approve of 1 cast vote still approves).
    #[test]
    fn json_record_reports_no_verdict_vote() {
        let votes = vec![
            Vote::approve("claude-sonnet-4.5", "Looks safe\n\nVERDICT: APPROVE"),
            Vote::no_verdict("gpt-5.3-codex", "Let me check the repo first."),
        ];
        let record = build_json_record(
            None,
            None,
            votes,
            true,
            Some(sample_synthesis()),
            "2026-12-28T00:00:00.000Z".to_string(),
        );
        assert_eq!(record["approved"], true);
        let votes = record["votes"].as_array().unwrap();
        assert_eq!(votes[1]["model"], "gpt-5.3-codex");
        assert_eq!(votes[1]["verdict"], "no_verdict");
        assert_eq!(votes[1]["reasoning"], "Let me check the repo first.");
    }

    // ---- `review::run` end to end (#339) ----
    //
    // These drive the real headless path — `TuiApp` → Review interaction →
    // `RunReviewUseCase` → exit code — with a scripted gateway, so the exit
    // code is checked where the CLI actually picks it, not just via
    // `exit_code`.

    use async_trait::async_trait;
    use quorum_application::ports::llm_gateway::{GatewayError, LlmSession, StreamObserver};
    use quorum_application::{
        ConfigAccessorPort, ConfigValue, NoConversationLogger, NoScriptingEngine,
    };
    use quorum_domain::Model;
    use quorum_infrastructure::{JsonSchemaToolConverter, LocalContextLoader, LocalToolExecutor};

    const UNAVAILABLE: &str = "unavailable-model-339";
    /// A model that answers without a verdict line (#340).
    const NO_VERDICT: &str = "no-verdict-model-340";

    struct ScriptedSession {
        model: Model,
        response: &'static str,
    }

    #[async_trait]
    impl LlmSession for ScriptedSession {
        fn model(&self) -> &Model {
            &self.model
        }

        async fn send(&self, _content: &str) -> Result<String, GatewayError> {
            Ok(self.response.to_string())
        }
    }

    /// Every model approves (and the moderator echoes an approval), except
    /// `UNAVAILABLE`, whose session creation fails like an unknown model,
    /// and `NO_VERDICT`, which answers with a preamble and no verdict line.
    struct ScriptedGateway;

    #[async_trait]
    impl LlmGateway for ScriptedGateway {
        async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
            let name = model.to_string();
            if name == UNAVAILABLE {
                return Err(GatewayError::Other(format!("model unavailable: {}", model)));
            }
            let response = if name == NO_VERDICT {
                "Let me quickly check that the docs match the repo state."
            } else {
                "Looks safe.\n\nVERDICT: APPROVE"
            };
            Ok(Box::new(ScriptedSession {
                model: model.clone(),
                response,
            }))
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
            Ok(vec![Model::default()])
        }
    }

    async fn run_review_exit_code(review_models: &[&str], quorum: &str, test_name: &str) -> i32 {
        let diff_path = std::env::temp_dir().join(format!(
            "copilot-quorum-review-{}-{}.diff",
            std::process::id(),
            test_name
        ));
        std::fs::write(
            &diff_path,
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1,2 @@\n+// doc\n fn a() {}\n",
        )
        .unwrap();

        let mut config = QuorumConfig::default();
        config
            .config_set(
                "models.review",
                ConfigValue::StringList(review_models.iter().map(|m| m.to_string()).collect()),
            )
            .unwrap();
        config
            .config_set("review.quorum", ConfigValue::String(quorum.to_string()))
            .unwrap();

        let args = ReviewArgs {
            pr: None,
            diff: Some(diff_path.clone()),
            focus: None,
            output: ReviewOutputFormat::Json,
        };
        let exit = run(
            args,
            Arc::new(ScriptedGateway),
            Arc::new(LocalToolExecutor::new()),
            Arc::new(JsonSchemaToolConverter),
            Arc::new(LocalContextLoader::new()),
            Arc::new(Mutex::new(config)),
            Arc::new(NoConversationLogger),
            Arc::new(NoScriptingEngine),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&diff_path);
        exit
    }

    #[tokio::test]
    async fn run_exits_0_when_quorum_met_and_approved() {
        let exit = run_review_exit_code(
            &["claude-sonnet-4.5", "gpt-5.3-codex", UNAVAILABLE],
            "majority",
            "met",
        )
        .await;
        assert_eq!(exit, EXIT_APPROVED);
    }

    #[tokio::test]
    async fn run_exits_2_when_quorum_not_met() {
        // 2 configured models, 1 cast vote (an approve) → below the floor.
        let exit =
            run_review_exit_code(&["claude-sonnet-4.5", UNAVAILABLE], "majority", "not-met").await;
        assert_eq!(exit, EXIT_ERROR);
    }

    #[tokio::test]
    async fn run_exits_2_when_quorum_all_not_met() {
        let exit = run_review_exit_code(
            &["claude-sonnet-4.5", "gpt-5.3-codex", UNAVAILABLE],
            "all",
            "all-not-met",
        )
        .await;
        assert_eq!(exit, EXIT_ERROR);
    }

    // #340: a no-verdict response is not cast. With `majority`, 2 of 3
    // models cast a vote, which meets the floor, and the two approvals
    // decide (exit 0).
    #[tokio::test]
    async fn run_exits_0_when_one_no_verdict_and_majority() {
        let exit = run_review_exit_code(
            &["claude-sonnet-4.5", "gpt-5.3-codex", NO_VERDICT],
            "majority",
            "no-verdict-majority",
        )
        .await;
        assert_eq!(exit, EXIT_APPROVED);
    }

    // #340: with `all`, a no-verdict response leaves the quorum unmet
    // (exit 2). Before #340 the same response was a cast rejection, so the
    // quorum was met and 2 approvals of 3 exited 0.
    #[tokio::test]
    async fn run_exits_2_when_one_no_verdict_and_all() {
        let exit = run_review_exit_code(
            &["claude-sonnet-4.5", "gpt-5.3-codex", NO_VERDICT],
            "all",
            "no-verdict-all",
        )
        .await;
        assert_eq!(exit, EXIT_ERROR);
    }

    /// The session kind of every text-only and passed-tools-only session a
    /// review creates, with its model (#388). Sessions answer like
    /// [`ScriptedGateway`]'s, so every vote approves.
    #[derive(Default)]
    struct KindRecordingGateway {
        kinds: Mutex<Vec<(&'static str, String)>>,
    }

    #[async_trait]
    impl LlmGateway for KindRecordingGateway {
        async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
            ScriptedGateway.create_session(model).await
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
            self.kinds
                .lock()
                .unwrap()
                .push(("text_only", model.to_string()));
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
                .push(("passed_tools_only", model.to_string()));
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

    /// Run `review` on one review model with `review.tools` set to `tools`
    /// (left at its default when `None`), and return the exit code and the
    /// session kinds it created, votes first and the moderator last.
    async fn run_review_session_kinds(
        tools: Option<&str>,
        test_name: &str,
    ) -> (i32, Vec<(&'static str, String)>) {
        let diff_path = std::env::temp_dir().join(format!(
            "copilot-quorum-review-{}-{}.diff",
            std::process::id(),
            test_name
        ));
        std::fs::write(
            &diff_path,
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1,2 @@\n+// doc\n fn a() {}\n",
        )
        .unwrap();

        let mut config = QuorumConfig::default();
        config
            .config_set(
                "models.review",
                ConfigValue::StringList(vec!["gpt-5.3-codex".to_string()]),
            )
            .unwrap();
        if let Some(tools) = tools {
            config
                .config_set("review.tools", ConfigValue::String(tools.to_string()))
                .unwrap();
        }
        let moderator = config.models().moderator.to_string();

        let gateway = Arc::new(KindRecordingGateway::default());
        let args = ReviewArgs {
            pr: None,
            diff: Some(diff_path.clone()),
            focus: None,
            output: ReviewOutputFormat::Json,
        };
        let exit = run(
            args,
            gateway.clone(),
            Arc::new(LocalToolExecutor::new()),
            Arc::new(JsonSchemaToolConverter),
            Arc::new(LocalContextLoader::new()),
            Arc::new(Mutex::new(config)),
            Arc::new(NoConversationLogger),
            Arc::new(NoScriptingEngine),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&diff_path);

        let kinds = gateway.kinds.lock().unwrap().clone();
        assert_eq!(kinds.last().map(|(_, m)| m.clone()), Some(moderator));
        (exit, kinds)
    }

    // #388: `review.tools` reaches the review through `execute_review`, and
    // the controller gives the review the tool ports: with `read` the vote
    // runs in a passed-tools-only session, and the moderator stays
    // text-only.
    #[tokio::test]
    async fn run_with_review_tools_read_votes_in_passed_tools_only_session() {
        let (exit, kinds) = run_review_session_kinds(Some("read"), "tools-read").await;
        assert_eq!(exit, EXIT_APPROVED);
        let kinds: Vec<&str> = kinds.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec!["passed_tools_only", "text_only"]);
    }

    #[tokio::test]
    async fn run_with_default_review_tools_votes_in_text_only_session() {
        let (exit, kinds) = run_review_session_kinds(None, "tools-default").await;
        assert_eq!(exit, EXIT_APPROVED);
        let kinds: Vec<&str> = kinds.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec!["text_only", "text_only"]);
    }
}
