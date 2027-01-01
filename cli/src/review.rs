//! Headless `review` subcommand (#300, RFC Discussion #304 D2).
//!
//! A thin wrapper over the headless `TuiApp` core: build it, spawn a Review
//! interaction (`InteractionForm::Review`), await its completion via
//! `run_headless_until`, then format `InteractionResult::ReviewResult` to
//! stdout. This is not a fork of the one-shot agent path below it in
//! `main.rs` — it reuses the same actor/event plumbing every other
//! interaction form does, so JSONL logging and Lua `QuorumResult` events
//! come along for free.
//!
//! `--tools` and `--max-tool-turns` override `review.tools` and
//! `review.max_tool_turns` here, before the interaction is spawned (#388).
//! A `--pr` review with `review.tools = read` first checks that the working
//! directory (`-w`) is a git work tree whose HEAD is the PR's head commit, so
//! the voting models read the tree the diff came from.

use anyhow::{Context, Result};
use quorum_application::QuorumConfig;
use quorum_application::{
    ConfigAccessorPort, ConfigValue, ContextLoaderPort, ConversationLogger, LlmGateway,
    ScriptingEnginePort, ToolExecutorPort, ToolSchemaPort,
};
use quorum_domain::quorum::ReviewTools;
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
    run_with_sources(
        args,
        gateway,
        tool_executor,
        tool_schema,
        context_loader,
        shared_config,
        conversation_logger,
        scripting_engine,
        &GhGitSources,
    )
    .await
}

/// [`run`], with the `gh` and `git` lookups taken from `sources` so tests can
/// stub them.
#[allow(clippy::too_many_arguments)]
async fn run_with_sources<S: ReviewSources>(
    args: ReviewArgs,
    gateway: Arc<dyn LlmGateway>,
    tool_executor: Arc<dyn ToolExecutorPort>,
    tool_schema: Arc<dyn ToolSchemaPort>,
    context_loader: Arc<dyn ContextLoaderPort>,
    shared_config: Arc<Mutex<QuorumConfig>>,
    conversation_logger: Arc<dyn ConversationLogger>,
    scripting_engine: Arc<dyn ScriptingEnginePort>,
    sources: &S,
) -> Result<i32> {
    // The overrides go into the shared config before the interaction is
    // spawned: the Review interaction reads `review.tools` and
    // `review.max_tool_turns` from the config it is spawned with.
    let (review_tools, working_dir) = {
        let mut config = shared_config.lock().unwrap();
        apply_review_overrides(&mut config, &args)?;
        (
            config.review_tools(),
            config.execution().working_dir.clone(),
        )
    };

    let (diff, pr, title) = match (args.pr, &args.diff) {
        (Some(pr), _) => {
            // Before any model is called, and before the diff is fetched:
            // with read tools the models read the working directory, which
            // must be the tree the PR's diff came from.
            let verified_head = if review_tools == ReviewTools::Read {
                Some(verify_working_dir_at_pr_head(sources, pr, working_dir.as_deref()).await?)
            } else {
                None
            };
            let (diff, title) = sources.pr_diff(pr).await?;
            // `gh pr diff` cannot be pinned to a commit, so read the head
            // again: a push between the two lookups would give the votes the
            // diff of a newer head than the tree they read.
            if let Some(before) = verified_head {
                let after = sources.pr_head_commit(pr).await;
                check_pr_head_unchanged(pr, &before, &after)?;
            }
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
            synthesis_error,
            review_tools,
        }) => {
            if let Some(reason) = &synthesis_error {
                // #405: the votes met the quorum, so the result still has
                // the votes and the tally, and the exit code follows them.
                eprintln!(
                    "Review synthesis unavailable: {}; the result has the votes and the tally only",
                    reason
                );
            }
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
            print_output(
                args.output,
                pr,
                title,
                votes,
                quorum_met,
                synthesis,
                review_tools,
            )?;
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
    review_tools: ReviewTools,
) -> Result<()> {
    match output {
        ReviewOutputFormat::Synthesis => {
            // No synthesis when the quorum was not met, or when the
            // moderator gave none (#405): nothing on stdout, the reason
            // already went to stderr.
            if let Some(synthesis) = synthesis {
                println!("{}", synthesis.conclusion);
            }
        }
        ReviewOutputFormat::Json => {
            let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let record = build_json_record(
                pr,
                title,
                votes,
                quorum_met,
                synthesis,
                review_tools,
                timestamp,
            );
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
///
/// `review_tools` is always emitted too (#388): `"none"` or `"read"`, the
/// tools the voting models were given.
fn build_json_record(
    pr: Option<u64>,
    title: Option<String>,
    votes: Vec<Vote>,
    quorum_met: bool,
    synthesis: Option<SynthesisResult>,
    review_tools: ReviewTools,
    timestamp: String,
) -> serde_json::Value {
    let vote_result = VoteResult::from_votes(votes);
    let target = QuorumTarget::pr_review(pr, title);
    let mut payload = QuorumResultPayload::new(QuorumTopic::PrReview, target, &vote_result)
        .with_quorum_met(quorum_met)
        .with_review_tools(review_tools);
    if let Some(synthesis) = synthesis {
        payload = payload.with_synthesis(synthesis);
    }
    payload.to_record(timestamp)
}

/// Apply `--tools` and `--max-tool-turns` on top of the config init.lua set
/// (#388). Each one overrides its key only when it is given.
fn apply_review_overrides(config: &mut QuorumConfig, args: &ReviewArgs) -> Result<()> {
    if let Some(tools) = args.tools {
        let tools = ReviewTools::from(tools);
        config
            .config_set("review.tools", ConfigValue::String(tools.to_string()))
            .context("failed to apply --tools")?;
    }
    if let Some(turns) = args.max_tool_turns {
        let turns = i64::try_from(turns).context("--max-tool-turns is too large")?;
        config
            .config_set("review.max_tool_turns", ConfigValue::Integer(turns))
            .context("failed to apply --max-tool-turns")?;
    }
    if let Some(secs) = args.vote_timeout {
        let secs = i64::try_from(secs).context("--vote-timeout is too large")?;
        config
            .config_set("review.vote_timeout_secs", ConfigValue::Integer(secs))
            .context("failed to apply --vote-timeout")?;
    }
    if let Some(secs) = args.synthesis_timeout {
        let secs = i64::try_from(secs).context("--synthesis-timeout is too large")?;
        config
            .config_set("review.synthesis_timeout_secs", ConfigValue::Integer(secs))
            .context("failed to apply --synthesis-timeout")?;
    }
    Ok(())
}

/// What `git` said about the working directory's HEAD (#388).
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeHead {
    /// The commit HEAD points at.
    Commit(String),
    /// The directory is not inside a git work tree (for example, a tree
    /// extracted with `git archive`), with git's message.
    NotAWorkTree(String),
    /// HEAD could not be read (`git` could not be run or failed), with the
    /// reason.
    Unavailable(String),
    /// The directory is inside a git work tree but is not its root; the
    /// tools would read only part of the tree, under paths that differ from
    /// the diff's (which are relative to the root).
    NotWorkTreeRoot { dir: String, toplevel: String },
}

/// Where `review` gets a PR's diff, title and head commit, and the HEAD of the
/// working directory. [`GhGitSources`] runs `gh` and `git`; tests stub it.
trait ReviewSources {
    /// The PR's diff and title ([`fetch_pr_diff`]).
    async fn pr_diff(&self, pr: u64) -> Result<(String, Option<String>)>;
    /// The PR's head commit, or why it could not be read.
    async fn pr_head_commit(&self, pr: u64) -> std::result::Result<String, String>;
    /// The HEAD of the work tree at `dir`.
    async fn worktree_head(&self, dir: &str) -> WorktreeHead;
}

/// [`ReviewSources`] that runs `gh` in the process's current directory, like
/// [`fetch_pr_diff`], and `git -C <dir>`.
struct GhGitSources;

impl ReviewSources for GhGitSources {
    async fn pr_diff(&self, pr: u64) -> Result<(String, Option<String>)> {
        fetch_pr_diff(pr).await
    }

    async fn pr_head_commit(&self, pr: u64) -> std::result::Result<String, String> {
        let output = tokio::process::Command::new("gh")
            .args([
                "pr",
                "view",
                &pr.to_string(),
                "--json",
                "headRefOid",
                "-q",
                ".headRefOid",
            ])
            .output()
            .await
            .map_err(|e| {
                format!(
                    "failed to run `gh pr view` (is the `gh` CLI installed and authenticated?): {}",
                    e
                )
            })?;
        if !output.status.success() {
            return Err(format!(
                "`gh pr view {} --json headRefOid` failed: {}",
                pr,
                one_line(&output.stderr)
            ));
        }
        let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if commit.is_empty() {
            return Err(format!(
                "`gh pr view {} --json headRefOid` returned no commit",
                pr
            ));
        }
        Ok(commit)
    }

    async fn worktree_head(&self, dir: &str) -> WorktreeHead {
        // `rev-parse HEAD` alone also succeeds inside a bare repository or a
        // `.git` directory, which have no work tree for the tools to read.
        let inside = git_command(dir, &["rev-parse", "--is-inside-work-tree"])
            .output()
            .await;
        match inside {
            Err(e) => return WorktreeHead::Unavailable(format!("failed to run `git`: {}", e)),
            Ok(output) if !output.status.success() => {
                return WorktreeHead::NotAWorkTree(one_line(&output.stderr));
            }
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if stdout != "true" {
                    return WorktreeHead::NotAWorkTree(format!(
                        "`git rev-parse --is-inside-work-tree` printed {:?}",
                        stdout
                    ));
                }
            }
        }

        // The tools read `dir`, so it must be the root of the work tree: a
        // subdirectory (or a plain directory inside a checkout) would pass on
        // the checkout's HEAD while the tools read another tree.
        let toplevel = git_command(dir, &["rev-parse", "--show-toplevel"])
            .output()
            .await;
        let toplevel = match toplevel {
            Err(e) => return WorktreeHead::Unavailable(format!("failed to run `git`: {}", e)),
            Ok(output) if !output.status.success() => {
                return WorktreeHead::Unavailable(format!(
                    "`git rev-parse --show-toplevel` failed: {}",
                    one_line(&output.stderr)
                ));
            }
            // git ends the path with one newline: only that newline is removed,
            // so a root whose name starts or ends with whitespace is kept as is.
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                stdout.strip_suffix('\n').unwrap_or(&stdout).to_string()
            }
        };
        match (std::fs::canonicalize(dir), std::fs::canonicalize(&toplevel)) {
            (Ok(dir_path), Ok(top_path)) if dir_path == top_path => {}
            (Ok(_), Ok(_)) => {
                return WorktreeHead::NotWorkTreeRoot {
                    dir: dir.to_string(),
                    toplevel,
                };
            }
            (Err(e), _) | (_, Err(e)) => {
                return WorktreeHead::Unavailable(format!(
                    "failed to resolve the working directory or its work tree root {}: {}",
                    toplevel, e
                ));
            }
        }

        let head = git_command(dir, &["rev-parse", "HEAD"]).output().await;
        match head {
            Err(e) => WorktreeHead::Unavailable(format!("failed to run `git`: {}", e)),
            Ok(output) if !output.status.success() => WorktreeHead::Unavailable(format!(
                "`git rev-parse HEAD` failed: {}",
                one_line(&output.stderr)
            )),
            Ok(output) => {
                let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if commit.is_empty() {
                    WorktreeHead::Unavailable("`git rev-parse HEAD` printed nothing".to_string())
                } else {
                    WorktreeHead::Commit(commit)
                }
            }
        }
    }
}

/// The environment variables git treats as local to one repository (the list
/// `git rev-parse --local-env-vars` prints, and what git itself clears before
/// it runs a command in another repository). [`git_command`] removes them all,
/// not just `GIT_DIR`/`GIT_WORK_TREE`/`GIT_COMMON_DIR`/`GIT_INDEX_FILE`: any of
/// them set by a caller such as a git hook or `git rebase --exec` would make
/// git read a repository, object store or index other than the one at `-C
/// <dir>`, and none of them is needed to read `<dir>`'s own HEAD.
const GIT_REPO_LOCAL_ENV: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// `git -C <dir> <args>` without [`GIT_REPO_LOCAL_ENV`], so `-C <dir>` alone
/// decides which repository and work tree git reads. Every `git` call of the
/// commit check goes through here.
fn git_command(dir: &str, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command.arg("-C").arg(dir).args(args);
    for var in GIT_REPO_LOCAL_ENV {
        command.env_remove(var);
    }
    command
}

/// After the diff is fetched, check that the PR's head commit read again is
/// still the one the working directory was checked against (#388).
fn check_pr_head_unchanged(
    pr: u64,
    before: &str,
    after: &std::result::Result<String, String>,
) -> Result<()> {
    let after = match after {
        Ok(after) if after.eq_ignore_ascii_case(before) => return Ok(()),
        Ok(after) => after.clone(),
        Err(reason) => format!("(could not be read: {})", reason),
    };
    anyhow::bail!(
        "the head commit of PR #{pr} moved while its diff was fetched (or could not be \
         read again), so the diff may not match the tree the voting models would read\n\
         \x20 PR #{pr} head before the diff: {before}\n\
         \x20 PR #{pr} head after the diff:  {after}\n\
         To fix it, check out the new head commit in the work tree passed as -w and run \
         the review again, or pass --tools none to review the diff without tools"
    )
}

/// A command's stderr on one line, so it fits the indented lines of the
/// commit check error (git, for one, may write a message over two lines).
fn one_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Look up the PR's head commit and the working directory's HEAD, check them
/// with [`check_working_dir_at_pr_head`], and return the PR's head commit.
async fn verify_working_dir_at_pr_head<S: ReviewSources>(
    sources: &S,
    pr: u64,
    working_dir: Option<&str>,
) -> Result<String> {
    let pr_head = sources.pr_head_commit(pr).await;
    let (working_dir, worktree_head) = match working_dir {
        Some(dir) => (dir.to_string(), sources.worktree_head(dir).await),
        // `main` falls back to the current directory, so this only happens
        // when that could not be read either.
        None => (
            "(unknown)".to_string(),
            WorktreeHead::Unavailable("the working directory is not known".to_string()),
        ),
    };
    check_working_dir_at_pr_head(&working_dir, pr, &pr_head, &worktree_head)?;
    pr_head.map_err(anyhow::Error::msg)
}

/// Decide whether a `--pr` review with `review.tools = read` may run (#388):
/// only when the working directory's HEAD is the PR's head commit. Every
/// other case is an error that names the working directory, its HEAD and the
/// PR's head commit, and the two ways to fix it; the review never falls back
/// to `review.tools = none` on its own.
///
/// Uncommitted changes in the work tree are not checked: a work tree whose
/// HEAD matches passes.
fn check_working_dir_at_pr_head(
    working_dir: &str,
    pr: u64,
    pr_head: &std::result::Result<String, String>,
    worktree_head: &WorktreeHead,
) -> Result<()> {
    let summary = match (worktree_head, pr_head) {
        (WorktreeHead::Commit(head), Ok(pr_head)) if head.eq_ignore_ascii_case(pr_head) => {
            return Ok(());
        }
        (WorktreeHead::Commit(_), Ok(_)) => format!(
            "the working directory's HEAD is not the head commit of PR #{}, so with \
             --tools read the voting models would read a different tree than the diff",
            pr
        ),
        (WorktreeHead::NotAWorkTree(_), _) => format!(
            "the working directory is not a git work tree, so it cannot be checked against \
             the head commit of PR #{} that --tools read needs",
            pr
        ),
        (WorktreeHead::NotWorkTreeRoot { .. }, _) => format!(
            "the working directory is not the root of its git work tree, so with --tools \
             read the voting models would read only part of the tree of PR #{} (the diff's \
             paths are relative to the root)",
            pr
        ),
        (WorktreeHead::Unavailable(_), _) | (WorktreeHead::Commit(_), Err(_)) => format!(
            "could not check the working directory against the head commit of PR #{}, \
             which --tools read needs",
            pr
        ),
    };
    let head = match worktree_head {
        WorktreeHead::Commit(commit) => commit.clone(),
        WorktreeHead::NotAWorkTree(message) => format!("(not a git work tree: {})", message),
        WorktreeHead::Unavailable(reason) => format!("(could not be read: {})", reason),
        WorktreeHead::NotWorkTreeRoot { toplevel, .. } => {
            format!("(not checked: the root of its work tree is {})", toplevel)
        }
    };
    let pr_head = match pr_head {
        Ok(commit) => commit.clone(),
        Err(reason) => format!("(could not be read: {})", reason),
    };
    let pr_label = format!("PR #{} head:", pr);
    anyhow::bail!(
        "{summary}\n\
         \x20 {:<19}{working_dir}\n\
         \x20 {:<19}{head}\n\
         \x20 {pr_label:<19}{pr_head}\n\
         To fix it, do one of these:\n\
         \x20 - pass a git work tree checked out at the PR's head commit as -w, e.g.\n\
         \x20     git fetch origin pull/{pr}/head && git worktree add --detach <dir> FETCH_HEAD\n\
         \x20     copilot-quorum -w <dir> review --pr {pr} --tools read\n\
         \x20 - pass the root of that work tree as -w (not a subdirectory of it)\n\
         \x20 - pass --tools none to review the diff without tools",
        "working directory:",
        "its HEAD:",
    )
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
            ReviewTools::None,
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
            ReviewTools::None,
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
            ReviewTools::None,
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
            ReviewTools::None,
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
    use quorum_presentation::ReviewToolsArg;

    const UNAVAILABLE: &str = "unavailable-model-339";
    /// A model that answers without a verdict line (#340).
    const NO_VERDICT: &str = "no-verdict-model-340";
    /// Models whose session never answers (#405): any name with this prefix.
    const SILENT: &str = "silent-model-405";
    const SILENT_2: &str = "silent-model-405-b";

    /// A session whose `send` never returns (#405).
    struct SilentSession {
        model: Model,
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
    /// `NO_VERDICT`, which answers with a preamble and no verdict line, and
    /// the `SILENT` models, which never answer (#405).
    struct ScriptedGateway;

    #[async_trait]
    impl LlmGateway for ScriptedGateway {
        async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
            let name = model.to_string();
            if name == UNAVAILABLE {
                return Err(GatewayError::Other(format!("model unavailable: {}", model)));
            }
            if name.starts_with(SILENT) {
                return Ok(Box::new(SilentSession {
                    model: model.clone(),
                }));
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
        run_review_exit_code_with(
            review_models,
            quorum,
            ReviewRunOptions::default(),
            test_name,
        )
        .await
    }

    /// What [`run_review_exit_code_with`] sets besides the models and the
    /// quorum (#405).
    #[derive(Default)]
    struct ReviewRunOptions {
        /// `models.moderator`; left at its default when `None`
        moderator: Option<&'static str>,
        /// `--vote-timeout`
        vote_timeout: Option<u64>,
        /// `--synthesis-timeout`
        synthesis_timeout: Option<u64>,
    }

    async fn run_review_exit_code_with(
        review_models: &[&str],
        quorum: &str,
        options: ReviewRunOptions,
        test_name: &str,
    ) -> i32 {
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
        if let Some(moderator) = options.moderator {
            config
                .config_set(
                    "models.moderator",
                    ConfigValue::String(moderator.to_string()),
                )
                .unwrap();
        }

        let args = ReviewArgs {
            pr: None,
            diff: Some(diff_path.clone()),
            focus: None,
            output: ReviewOutputFormat::Json,
            tools: None,
            max_tool_turns: None,
            vote_timeout: options.vote_timeout,
            synthesis_timeout: options.synthesis_timeout,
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

    // ---- #405: votes and moderator that never answer ----
    //
    // On a paused clock, each run is wrapped in a limit longer than any the
    // review sets itself; the elapsed time is on the paused clock.

    /// [`run_review_exit_code_with`] within a 3600-second outer limit, with
    /// the time it took on the (paused) clock.
    async fn run_review_within_outer_limit(
        review_models: &[&str],
        options: ReviewRunOptions,
        test_name: &str,
    ) -> (i32, std::time::Duration) {
        let start = tokio::time::Instant::now();
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            run_review_exit_code_with(review_models, "majority", options, test_name),
        )
        .await
        .expect("the review did not return within the test's outer limit");
        (exit, start.elapsed())
    }

    // One model of three never answers: the other two meet the quorum, and
    // the review exits 0 once the default vote timeout (300 s) has passed.
    #[tokio::test(start_paused = true)]
    async fn run_exits_0_when_one_of_three_models_never_answers() {
        let (exit, elapsed) = run_review_within_outer_limit(
            &["claude-sonnet-4.5", "gpt-5.3-codex", SILENT],
            ReviewRunOptions::default(),
            "one-silent",
        )
        .await;
        assert_eq!(exit, EXIT_APPROVED);
        assert!(
            elapsed >= std::time::Duration::from_secs(300),
            "{elapsed:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(305), "{elapsed:?}");
    }

    // No model answers: every vote times out, the quorum is not met, and the
    // review exits 2.
    #[tokio::test(start_paused = true)]
    async fn run_exits_2_when_no_model_answers() {
        let (exit, _) = run_review_within_outer_limit(
            &[SILENT, SILENT_2],
            ReviewRunOptions::default(),
            "all-silent",
        )
        .await;
        assert_eq!(exit, EXIT_ERROR);
    }

    // The votes meet the quorum but the moderator never answers: the review
    // still exits as the votes decide (0), after the synthesis timeout.
    #[tokio::test(start_paused = true)]
    async fn run_exits_as_the_votes_decide_when_the_moderator_never_answers() {
        let (exit, elapsed) = run_review_within_outer_limit(
            &["claude-sonnet-4.5", "gpt-5.3-codex"],
            ReviewRunOptions {
                moderator: Some(SILENT),
                ..Default::default()
            },
            "silent-moderator",
        )
        .await;
        assert_eq!(exit, EXIT_APPROVED);
        assert!(elapsed >= std::time::Duration::from_secs(90), "{elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(95), "{elapsed:?}");
    }

    // `--vote-timeout` and `--synthesis-timeout` override the two keys and
    // reach the review: 7 s for the votes, then 3 s for the moderator.
    #[tokio::test(start_paused = true)]
    async fn timeout_arguments_reach_the_review() {
        let (exit, elapsed) = run_review_within_outer_limit(
            &["claude-sonnet-4.5", "gpt-5.3-codex", SILENT],
            ReviewRunOptions {
                moderator: Some(SILENT_2),
                vote_timeout: Some(7),
                synthesis_timeout: Some(3),
            },
            "timeout-args",
        )
        .await;
        assert_eq!(exit, EXIT_APPROVED);
        assert!(elapsed >= std::time::Duration::from_secs(10), "{elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(15), "{elapsed:?}");
    }

    // #405: the JSON record keeps a timed-out vote as `verdict: "timed_out"`,
    // and a met quorum without a synthesis as `quorum_met: true` with no
    // `synthesis`; `approved` follows the cast votes.
    #[test]
    fn json_record_reports_timed_out_vote_and_no_synthesis() {
        let votes = vec![
            Vote::approve("claude-sonnet-4.5", "Looks safe."),
            Vote::approve("gpt-5.3-codex", "LGTM."),
            Vote::timed_out("grok-4.7", "did not answer in time"),
        ];
        let record = build_json_record(
            Some(404),
            None,
            votes,
            true,
            None,
            ReviewTools::None,
            "2027-01-01T00:00:00.000Z".to_string(),
        );
        assert_eq!(record["quorum_met"], true);
        assert_eq!(record["approved"], true);
        assert!(record.get("synthesis").is_none());
        let votes = record["votes"].as_array().unwrap();
        assert_eq!(votes[2]["model"], "grok-4.7");
        assert_eq!(votes[2]["verdict"], "timed_out");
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
            tools: None,
            max_tool_turns: None,
            vote_timeout: None,
            synthesis_timeout: None,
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

    // ---- `review_tools` in the JSON record (#388) ----

    #[test]
    fn json_record_reports_review_tools() {
        for (tools, expected) in [(ReviewTools::None, "none"), (ReviewTools::Read, "read")] {
            let record = build_json_record(
                Some(392),
                None,
                sample_votes(),
                true,
                Some(sample_synthesis()),
                tools,
                "2027-01-01T00:00:00.000Z".to_string(),
            );
            assert_eq!(record["review_tools"], expected);
            assert_eq!(record["api_version"], 1);
            // A vote without a tool report has no `tool_report` key (#396).
            assert!(record["votes"][0].get("tool_report").is_none());
        }
    }

    // ---- `tool_report` in the JSON record (#396) ----

    use quorum_domain::quorum::{ToolCallRecord, ToolCallStatus, VoteEnding, VoteToolReport};

    /// A tool report of `n` calls that all succeeded, cycling through the
    /// three read tools with arguments of realistic length.
    fn sample_tool_report(n: usize) -> VoteToolReport {
        let calls = (0..n)
            .map(|i| match i % 3 {
                0 => ToolCallRecord {
                    path: Some("application/src/use_cases/run_review/read_tools.rs".to_string()),
                    offset: Some(120),
                    limit: Some(80),
                    ..ToolCallRecord::new("read_file", ToolCallStatus::Ok)
                },
                1 => ToolCallRecord {
                    pattern: Some("fn query_model_for_review".to_string()),
                    path: Some("application/src".to_string()),
                    file_pattern: Some("*.rs".to_string()),
                    ..ToolCallRecord::new("grep_search", ToolCallStatus::Ok)
                },
                _ => ToolCallRecord {
                    pattern: Some("**/*.rs".to_string()),
                    base_dir: Some("domain/src/quorum".to_string()),
                    ..ToolCallRecord::new("glob_search", ToolCallStatus::Ok)
                },
            })
            .collect();
        VoteToolReport::new(VoteEnding::Final, calls)
    }

    // The record carries the tool report of each vote that has one, and no
    // `tool_report` key for a vote without one (here a vote whose task died);
    // `api_version` stays 1.
    #[test]
    fn json_record_reports_tool_report_of_votes_that_have_one() {
        let votes = vec![
            Vote::approve("claude-sonnet-4.5", "Looks safe\n\nVERDICT: APPROVE")
                .with_tool_report(sample_tool_report(2)),
            Vote::model_error("gpt-5.3-codex", "review task failed: panic"),
        ];
        let record = build_json_record(
            Some(396),
            None,
            votes,
            false,
            None,
            ReviewTools::Read,
            "2027-01-01T00:00:00.000Z".to_string(),
        );

        assert_eq!(record["api_version"], 1);
        let report = &record["votes"][0]["tool_report"];
        assert_eq!(report["ending"], "final");
        assert_eq!(report["executed"], 2);
        assert_eq!(report["after_limit"], 0);
        assert_eq!(report["not_available"], 0);
        assert_eq!(
            report["calls"],
            serde_json::json!([
                {"tool": "read_file",
                 "path": "application/src/use_cases/run_review/read_tools.rs",
                 "offset": 120, "limit": 80, "status": "ok"},
                {"tool": "grep_search", "pattern": "fn query_model_for_review",
                 "path": "application/src", "file_pattern": "*.rs", "status": "ok"}
            ])
        );
        assert!(record["votes"][1].get("tool_report").is_none());
    }

    // Issue #396 "確かめていないこと": how much a vote with 25 tool calls
    // adds to the JSON record, pretty-printed as `--output json` prints it
    // and compact as the JSONL log writes it.
    #[test]
    fn json_record_size_of_a_vote_with_25_tool_calls() {
        let record = |votes: Vec<Vote>| {
            build_json_record(
                None,
                None,
                votes,
                true,
                Some(sample_synthesis()),
                ReviewTools::Read,
                "2027-01-01T00:00:00.000Z".to_string(),
            )
        };
        let vote = Vote::approve("claude-sonnet-4.5", "Looks safe\n\nVERDICT: APPROVE");
        let without = record(vec![vote.clone()]);
        let with = record(vec![vote.with_tool_report(sample_tool_report(25))]);

        let pretty = |v: &serde_json::Value| serde_json::to_string_pretty(v).unwrap().len();
        let compact = |v: &serde_json::Value| serde_json::to_string(v).unwrap().len();
        let pretty_growth = pretty(&with) - pretty(&without);
        let compact_growth = compact(&with) - compact(&without);
        println!(
            "a vote with 25 tool calls adds {} bytes to the pretty record (stdout) and {} bytes to the compact record (JSONL)",
            pretty_growth, compact_growth
        );
        assert_eq!(
            with["votes"][0]["tool_report"]["calls"]
                .as_array()
                .unwrap()
                .len(),
            25
        );
        assert!(pretty_growth < 8 * 1024, "{} bytes", pretty_growth);
    }

    // ---- The commit check of `--pr` with read tools (#388) ----

    const PR_HEAD: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const OTHER_HEAD: &str = "2222222222222222222222222222222222222222";

    /// Assert that a commit check error names the working directory, both
    /// commits (or why they could not be read) and the two ways to fix it.
    fn assert_check_error(err: &anyhow::Error, parts: &[&str]) {
        let message = format!("{:#}", err);
        for part in parts.iter().chain(&[
            "/tmp/pr-head",
            "PR #392",
            "git worktree add",
            "-w",
            "--tools none",
        ]) {
            assert!(
                message.contains(part),
                "expected {:?} in the error, got:\n{}",
                part,
                message
            );
        }
    }

    #[test]
    fn one_line_joins_a_multi_line_message() {
        assert_eq!(
            one_line(b"fatal: not a git repository\nStopping at filesystem boundary.\n"),
            "fatal: not a git repository Stopping at filesystem boundary."
        );
        assert_eq!(one_line(b""), "");
    }

    #[test]
    fn check_passes_when_head_is_pr_head() {
        let head = WorktreeHead::Commit(PR_HEAD.to_string());
        assert!(
            check_working_dir_at_pr_head("/tmp/pr-head", 392, &Ok(PR_HEAD.into()), &head).is_ok()
        );
        // Hex case does not matter.
        let upper = WorktreeHead::Commit(PR_HEAD.to_uppercase());
        assert!(
            check_working_dir_at_pr_head("/tmp/pr-head", 392, &Ok(PR_HEAD.into()), &upper).is_ok()
        );
    }

    #[test]
    fn check_fails_when_head_differs() {
        let head = WorktreeHead::Commit(OTHER_HEAD.to_string());
        let err = check_working_dir_at_pr_head("/tmp/pr-head", 392, &Ok(PR_HEAD.into()), &head)
            .unwrap_err();
        assert_check_error(&err, &[PR_HEAD, OTHER_HEAD, "not the head commit"]);
    }

    #[test]
    fn check_fails_when_not_a_work_tree() {
        let head = WorktreeHead::NotAWorkTree("fatal: not a git repository".to_string());
        let err = check_working_dir_at_pr_head("/tmp/pr-head", 392, &Ok(PR_HEAD.into()), &head)
            .unwrap_err();
        assert_check_error(
            &err,
            &[
                PR_HEAD,
                "not a git work tree",
                "fatal: not a git repository",
            ],
        );
    }

    #[test]
    fn check_fails_when_a_commit_cannot_be_read() {
        // git failed
        let head = WorktreeHead::Unavailable("failed to run `git`: not found".to_string());
        let err = check_working_dir_at_pr_head("/tmp/pr-head", 392, &Ok(PR_HEAD.into()), &head)
            .unwrap_err();
        assert_check_error(&err, &[PR_HEAD, "could not be read", "failed to run `git`"]);

        // gh failed
        let head = WorktreeHead::Commit(PR_HEAD.to_string());
        let err = check_working_dir_at_pr_head(
            "/tmp/pr-head",
            392,
            &Err("`gh pr view 392 --json headRefOid` failed: no auth".to_string()),
            &head,
        )
        .unwrap_err();
        assert_check_error(&err, &[PR_HEAD, "could not be read", "no auth"]);
    }

    /// [`ReviewSources`] that returns fixed answers and records each lookup.
    struct StubSources {
        /// The answer of each `pr_head_commit` call in turn; the last one
        /// repeats.
        pr_heads: Vec<std::result::Result<String, String>>,
        worktree_head: WorktreeHead,
        calls: Mutex<Vec<String>>,
    }

    impl StubSources {
        fn new(pr_head: std::result::Result<String, String>, worktree_head: WorktreeHead) -> Self {
            Self::with_pr_heads(vec![pr_head], worktree_head)
        }

        fn with_pr_heads(
            pr_heads: Vec<std::result::Result<String, String>>,
            worktree_head: WorktreeHead,
        ) -> Self {
            Self {
                pr_heads,
                worktree_head,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn matching() -> Self {
            Self::new(Ok(PR_HEAD.into()), WorktreeHead::Commit(PR_HEAD.into()))
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ReviewSources for StubSources {
        async fn pr_diff(&self, pr: u64) -> Result<(String, Option<String>)> {
            self.calls.lock().unwrap().push(format!("pr_diff {}", pr));
            Ok((
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1,2 @@\n+// doc\n fn a() {}\n"
                    .to_string(),
                Some("Add a doc comment".to_string()),
            ))
        }

        async fn pr_head_commit(&self, pr: u64) -> std::result::Result<String, String> {
            let mut calls = self.calls.lock().unwrap();
            let n = calls
                .iter()
                .filter(|c| c.starts_with("pr_head_commit"))
                .count();
            calls.push(format!("pr_head_commit {}", pr));
            self.pr_heads[n.min(self.pr_heads.len() - 1)].clone()
        }

        async fn worktree_head(&self, dir: &str) -> WorktreeHead {
            self.calls
                .lock()
                .unwrap()
                .push(format!("worktree_head {}", dir));
            self.worktree_head.clone()
        }
    }

    /// A config with one review model (`gpt-5.3-codex`), `review.tools` set
    /// to `tools` when given, and `/tmp/pr-head` as the working directory.
    fn review_config(tools: Option<&str>) -> QuorumConfig {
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
        config.execution_mut().working_dir = Some("/tmp/pr-head".to_string());
        config
    }

    fn pr_args(tools: Option<ReviewToolsArg>) -> ReviewArgs {
        ReviewArgs {
            pr: Some(392),
            diff: None,
            focus: None,
            output: ReviewOutputFormat::Json,
            tools,
            max_tool_turns: None,
            vote_timeout: None,
            synthesis_timeout: None,
        }
    }

    /// Write a one-line diff to a temp file named after `test_name`.
    fn temp_diff(test_name: &str) -> std::path::PathBuf {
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
        diff_path
    }

    async fn run_stubbed(
        args: ReviewArgs,
        config: QuorumConfig,
        gateway: Arc<dyn LlmGateway>,
        tool_executor: Arc<dyn ToolExecutorPort>,
        sources: &StubSources,
    ) -> Result<i32> {
        run_with_sources(
            args,
            gateway,
            tool_executor,
            Arc::new(JsonSchemaToolConverter),
            Arc::new(LocalContextLoader::new()),
            Arc::new(Mutex::new(config)),
            Arc::new(NoConversationLogger),
            Arc::new(NoScriptingEngine),
            sources,
        )
        .await
    }

    // A `--pr` review with read tools whose working directory is not at the
    // PR's head — a different commit, not a work tree, or a commit that
    // cannot be read — fails before any session is created, and never falls
    // back to a review without tools.
    #[tokio::test]
    async fn pr_review_with_read_tools_fails_before_any_session_when_check_fails() {
        let cases = [
            StubSources::new(Ok(PR_HEAD.into()), WorktreeHead::Commit(OTHER_HEAD.into())),
            StubSources::new(
                Ok(PR_HEAD.into()),
                WorktreeHead::NotAWorkTree("fatal: not a git repository".into()),
            ),
            StubSources::new(
                Ok(PR_HEAD.into()),
                WorktreeHead::Unavailable("failed to run `git`".into()),
            ),
            StubSources::new(
                Err("`gh pr view` failed".into()),
                WorktreeHead::Commit(PR_HEAD.into()),
            ),
        ];
        for sources in cases {
            for (config_tools, arg_tools) in
                [(None, Some(ReviewToolsArg::Read)), (Some("read"), None)]
            {
                let gateway = Arc::new(KindRecordingGateway::default());
                let err = run_stubbed(
                    pr_args(arg_tools),
                    review_config(config_tools),
                    gateway.clone(),
                    Arc::new(LocalToolExecutor::new()),
                    &sources,
                )
                .await
                .unwrap_err();
                assert_check_error(&err, &[]);
                assert!(
                    gateway.kinds.lock().unwrap().is_empty(),
                    "no session may be created when the check fails"
                );
                assert!(
                    !sources.calls().iter().any(|c| c.starts_with("pr_diff")),
                    "the diff is not fetched when the check fails: {:?}",
                    sources.calls()
                );
            }
        }
    }

    #[tokio::test]
    async fn pr_review_with_read_tools_runs_when_head_is_pr_head() {
        let sources = StubSources::matching();
        let gateway = Arc::new(KindRecordingGateway::default());
        let exit = run_stubbed(
            pr_args(Some(ReviewToolsArg::Read)),
            review_config(None),
            gateway.clone(),
            Arc::new(LocalToolExecutor::new()),
            &sources,
        )
        .await
        .unwrap();
        assert_eq!(exit, EXIT_APPROVED);
        assert_eq!(
            sources.calls(),
            vec![
                "pr_head_commit 392".to_string(),
                "worktree_head /tmp/pr-head".to_string(),
                "pr_diff 392".to_string(),
                "pr_head_commit 392".to_string(),
            ]
        );
        let kinds: Vec<&str> = gateway
            .kinds
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(kinds, vec!["passed_tools_only", "text_only"]);
    }

    // `review.tools = none` — by default, or by `--tools none` over a config
    // that says `read` — runs no commit check, even with a working directory
    // that would fail it.
    #[tokio::test]
    async fn pr_review_without_read_tools_runs_no_check() {
        for (config_tools, arg_tools) in [
            (None, None),
            (Some("read"), Some(ReviewToolsArg::None)),
            (None, Some(ReviewToolsArg::None)),
        ] {
            let sources =
                StubSources::new(Ok(PR_HEAD.into()), WorktreeHead::Commit(OTHER_HEAD.into()));
            let gateway = Arc::new(KindRecordingGateway::default());
            let exit = run_stubbed(
                pr_args(arg_tools),
                review_config(config_tools),
                gateway.clone(),
                Arc::new(LocalToolExecutor::new()),
                &sources,
            )
            .await
            .unwrap();
            assert_eq!(exit, EXIT_APPROVED);
            assert_eq!(sources.calls(), vec!["pr_diff 392".to_string()]);
            let kinds: Vec<&str> = gateway
                .kinds
                .lock()
                .unwrap()
                .iter()
                .map(|(k, _)| *k)
                .collect();
            assert_eq!(kinds, vec!["text_only", "text_only"]);
        }
    }

    // A `--diff` review with `--tools read` runs no commit check (there is
    // no PR to compare with), and the override reaches the review: the vote
    // runs in a passed-tools-only session.
    #[tokio::test]
    async fn diff_review_with_tools_read_runs_no_check_and_votes_with_tools() {
        let diff_path = temp_diff("diff-tools-read");
        let sources = StubSources::new(
            Err("must not be called".into()),
            WorktreeHead::Unavailable("must not be called".into()),
        );
        let gateway = Arc::new(KindRecordingGateway::default());
        let args = ReviewArgs {
            pr: None,
            diff: Some(diff_path.clone()),
            focus: None,
            output: ReviewOutputFormat::Json,
            tools: Some(ReviewToolsArg::Read),
            max_tool_turns: None,
            vote_timeout: None,
            synthesis_timeout: None,
        };
        let exit = run_stubbed(
            args,
            review_config(None),
            gateway.clone(),
            Arc::new(LocalToolExecutor::new()),
            &sources,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&diff_path);
        assert_eq!(exit, EXIT_APPROVED);
        assert!(sources.calls().is_empty(), "{:?}", sources.calls());
        let kinds: Vec<&str> = gateway
            .kinds
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(kinds, vec!["passed_tools_only", "text_only"]);
    }

    // ---- `--max-tool-turns` reaches the vote's tool loop (#388) ----

    /// A [`LocalToolExecutor`] that counts the tool calls it executes.
    struct CountingToolExecutor {
        inner: LocalToolExecutor,
        executed: std::sync::atomic::AtomicUsize,
    }

    impl CountingToolExecutor {
        fn new() -> Self {
            Self {
                inner: LocalToolExecutor::new(),
                executed: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn executed(&self) -> usize {
            self.executed.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ToolExecutorPort for CountingToolExecutor {
        fn tool_spec(&self) -> &quorum_domain::ToolSpec {
            self.inner.tool_spec()
        }

        async fn execute(&self, call: &quorum_domain::ToolCall) -> quorum_domain::ToolResult {
            self.executed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.execute(call).await
        }

        fn execute_sync(&self, call: &quorum_domain::ToolCall) -> quorum_domain::ToolResult {
            self.executed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.execute_sync(call)
        }
    }

    /// A vote session that calls `glob_search` in every response and never
    /// writes its verdict, so the vote runs exactly as many tools as its
    /// tool turn limit allows before it is cut off.
    struct AlwaysCallsToolSession {
        model: Model,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl AlwaysCallsToolSession {
        fn tool_call(&self) -> quorum_domain::LlmResponse {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            quorum_domain::LlmResponse {
                content: vec![quorum_domain::ContentBlock::ToolUse {
                    id: format!("call-{}", n),
                    name: "glob_search".to_string(),
                    input: std::collections::HashMap::from([(
                        "pattern".to_string(),
                        serde_json::json!("*.no-such-extension-388"),
                    )]),
                }],
                stop_reason: Some(quorum_domain::StopReason::ToolUse),
                model: None,
            }
        }
    }

    #[async_trait]
    impl LlmSession for AlwaysCallsToolSession {
        fn model(&self) -> &Model {
            &self.model
        }

        async fn send(&self, _content: &str) -> Result<String, GatewayError> {
            Ok("Looks safe.\n\nVERDICT: APPROVE".to_string())
        }

        async fn send_with_tools(
            &self,
            _content: &str,
            _tools: &[serde_json::Value],
        ) -> Result<quorum_domain::LlmResponse, GatewayError> {
            Ok(self.tool_call())
        }

        async fn send_tool_results(
            &self,
            _results: &[quorum_application::ports::llm_gateway::ToolResultMessage],
        ) -> Result<quorum_domain::LlmResponse, GatewayError> {
            Ok(self.tool_call())
        }
    }

    /// Every passed-tools-only session is an [`AlwaysCallsToolSession`];
    /// the other sessions answer like [`ScriptedGateway`]'s.
    struct ToolLoopGateway;

    #[async_trait]
    impl LlmGateway for ToolLoopGateway {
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
            _system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.create_session(model).await
        }

        async fn create_passed_tools_only_session(
            &self,
            model: &Model,
            _system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(Box::new(AlwaysCallsToolSession {
                model: model.clone(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }))
        }

        async fn create_streaming_session(
            &self,
            model: &Model,
            _system_prompt: &str,
            _observer: StreamObserver,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.create_session(model).await
        }

        async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
            Ok(vec![Model::default()])
        }
    }

    /// Run a `--diff` review with read tools whose vote keeps calling a tool,
    /// with `review.max_tool_turns` set to `config_turns` and
    /// `--max-tool-turns` to `arg_turns` when given, and return how many
    /// tool calls the vote ran.
    async fn executed_tool_calls(
        config_turns: Option<i64>,
        arg_turns: Option<usize>,
        test_name: &str,
    ) -> usize {
        let diff_path = temp_diff(test_name);
        let mut config = review_config(Some("read"));
        if let Some(turns) = config_turns {
            config
                .config_set("review.max_tool_turns", ConfigValue::Integer(turns))
                .unwrap();
        }
        let executor = Arc::new(CountingToolExecutor::new());
        let args = ReviewArgs {
            pr: None,
            diff: Some(diff_path.clone()),
            focus: None,
            output: ReviewOutputFormat::Json,
            tools: None,
            max_tool_turns: arg_turns,
            vote_timeout: None,
            synthesis_timeout: None,
        };
        let exit = run_stubbed(
            args,
            config,
            Arc::new(ToolLoopGateway),
            executor.clone(),
            &StubSources::matching(),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&diff_path);
        // The vote is cut off (no verdict), so the 1-model quorum is not met.
        assert_eq!(exit, EXIT_ERROR);
        executor.executed()
    }

    #[tokio::test]
    async fn max_tool_turns_override_reaches_the_vote_tool_loop() {
        // Neither: the default limit, 10.
        assert_eq!(executed_tool_calls(None, None, "turns-default").await, 10);
        // Only the config: its value.
        assert_eq!(executed_tool_calls(Some(4), None, "turns-config").await, 4);
        // The argument wins over the config.
        assert_eq!(executed_tool_calls(Some(4), Some(3), "turns-arg").await, 3);
        assert_eq!(
            executed_tool_calls(None, Some(25), "turns-arg-25").await,
            25
        );
    }

    // ---- Review comments on #399 ----

    // The PR's head is read again after the diff: a head that moved (or
    // cannot be read again) stops the review before any session.
    #[tokio::test]
    async fn pr_review_with_read_tools_fails_when_pr_head_moves_during_diff() {
        for second in [
            Ok(OTHER_HEAD.to_string()),
            Err("`gh pr view` failed".to_string()),
        ] {
            let sources = StubSources::with_pr_heads(
                vec![Ok(PR_HEAD.into()), second],
                WorktreeHead::Commit(PR_HEAD.into()),
            );
            let gateway = Arc::new(KindRecordingGateway::default());
            let err = run_stubbed(
                pr_args(Some(ReviewToolsArg::Read)),
                review_config(None),
                gateway.clone(),
                Arc::new(LocalToolExecutor::new()),
                &sources,
            )
            .await
            .unwrap_err();
            let message = format!("{:#}", err);
            assert!(
                message.contains("moved while its diff was fetched"),
                "{}",
                message
            );
            assert!(message.contains(PR_HEAD), "{}", message);
            assert!(message.contains("--tools none"), "{}", message);
            assert!(gateway.kinds.lock().unwrap().is_empty());
            assert_eq!(
                sources.calls(),
                vec![
                    "pr_head_commit 392".to_string(),
                    "worktree_head /tmp/pr-head".to_string(),
                    "pr_diff 392".to_string(),
                    "pr_head_commit 392".to_string(),
                ]
            );
        }
    }

    #[test]
    fn check_pr_head_unchanged_names_both_commits() {
        assert!(check_pr_head_unchanged(392, PR_HEAD, &Ok(PR_HEAD.to_uppercase())).is_ok());
        let err = check_pr_head_unchanged(392, PR_HEAD, &Ok(OTHER_HEAD.into())).unwrap_err();
        let message = format!("{:#}", err);
        assert!(
            message.contains(PR_HEAD) && message.contains(OTHER_HEAD),
            "{}",
            message
        );
    }

    #[test]
    fn check_fails_when_not_the_work_tree_root() {
        let head = WorktreeHead::NotWorkTreeRoot {
            dir: "/tmp/pr-head".to_string(),
            toplevel: "/tmp/checkout-root".to_string(),
        };
        let err = check_working_dir_at_pr_head("/tmp/pr-head", 392, &Ok(PR_HEAD.into()), &head)
            .unwrap_err();
        assert_check_error(
            &err,
            &[
                "/tmp/checkout-root",
                "not the root of its git work tree",
                "root of that work tree",
            ],
        );
    }

    // Every `git` call of the commit check runs without the variables that
    // point git at another repository (e.g. `GIT_DIR` set by a git hook).
    #[test]
    fn git_command_removes_repository_env_vars() {
        let command = git_command("/tmp/pr-head", &["rev-parse", "HEAD"]);
        let std_command = command.as_std();
        let removed: Vec<String> = std_command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
        ]
        .iter()
        .chain(GIT_REPO_LOCAL_ENV.iter())
        {
            assert!(removed.iter().any(|r| r == var), "{} is not removed", var);
        }
        let args: Vec<String> = std_command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["-C", "/tmp/pr-head", "rev-parse", "HEAD"]);
    }

    // The real `GhGitSources::worktree_head`: the root of a work tree (or a
    // symlink to it) gives its commit; a subdirectory is not the root.
    #[tokio::test]
    async fn worktree_head_requires_the_work_tree_root() {
        let base =
            std::env::temp_dir().join(format!("copilot-quorum-wt-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        // A work tree root whose name ends with whitespace (#399 review).
        let spaced = base.join("spaced root ");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::create_dir_all(&spaced).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .status()
                .unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };
        for dir in [&repo, &spaced] {
            git(dir, &["init", "-q"]);
            git(
                dir,
                &[
                    "-c",
                    "user.name=quorum-test",
                    "-c",
                    "user.email=quorum-test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "init",
                ],
            );
        }
        let link = base.join("link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();

        let root = GhGitSources.worktree_head(repo.to_str().unwrap()).await;
        assert!(
            matches!(root, WorktreeHead::Commit(ref c) if c.len() >= 40),
            "{:?}",
            root
        );
        let via_link = GhGitSources.worktree_head(link.to_str().unwrap()).await;
        assert_eq!(via_link, root);
        let sub = GhGitSources
            .worktree_head(repo.join("sub").to_str().unwrap())
            .await;
        assert!(
            matches!(sub, WorktreeHead::NotWorkTreeRoot { .. }),
            "{:?}",
            sub
        );
        let spaced_root = GhGitSources.worktree_head(spaced.to_str().unwrap()).await;
        assert!(
            matches!(spaced_root, WorktreeHead::Commit(ref c) if c.len() >= 40),
            "{:?}",
            spaced_root
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
