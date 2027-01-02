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
//! A `--pr` review with `review.tools = read` first extracts the tree of the
//! PR's head commit, from the repository of the working directory (`-w`),
//! into a temp dir and roots the read tools there, so the voting models read
//! the tree the diff came from whatever happens to `-w` meanwhile (#400).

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
    tool_executor_at: &ToolExecutorAt,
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
        tool_executor_at,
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
///
/// A `--pr` review with read tools extracts the tree of the PR's head commit
/// into a temp dir (#400). This removes it after the review and its tools are
/// done, whichever way the review ended, before it returns: `main` calls
/// `std::process::exit` right after `run`, which runs no `Drop`.
#[allow(clippy::too_many_arguments)]
async fn run_with_sources<S: ReviewSources>(
    args: ReviewArgs,
    gateway: Arc<dyn LlmGateway>,
    tool_executor: Arc<dyn ToolExecutorPort>,
    tool_executor_at: &ToolExecutorAt,
    tool_schema: Arc<dyn ToolSchemaPort>,
    context_loader: Arc<dyn ContextLoaderPort>,
    shared_config: Arc<Mutex<QuorumConfig>>,
    conversation_logger: Arc<dyn ConversationLogger>,
    scripting_engine: Arc<dyn ScriptingEnginePort>,
    sources: &S,
) -> Result<i32> {
    let mut snapshot = None;
    let result = review_with_sources(
        args,
        gateway,
        tool_executor,
        tool_executor_at,
        tool_schema,
        context_loader,
        shared_config,
        conversation_logger,
        scripting_engine,
        sources,
        &mut snapshot,
    )
    .await;
    if let Some(snapshot) = snapshot {
        snapshot.remove();
    }
    result
}

/// The review of [`run_with_sources`]. A `--pr` review with read tools puts
/// the temp dir it extracts the PR's head commit into in `snapshot` as soon
/// as the directory exists, so the caller removes it whatever happens next.
#[allow(clippy::too_many_arguments)]
async fn review_with_sources<S: ReviewSources>(
    args: ReviewArgs,
    gateway: Arc<dyn LlmGateway>,
    tool_executor: Arc<dyn ToolExecutorPort>,
    tool_executor_at: &ToolExecutorAt,
    tool_schema: Arc<dyn ToolSchemaPort>,
    context_loader: Arc<dyn ContextLoaderPort>,
    shared_config: Arc<Mutex<QuorumConfig>>,
    conversation_logger: Arc<dyn ConversationLogger>,
    scripting_engine: Arc<dyn ScriptingEnginePort>,
    sources: &S,
    snapshot: &mut Option<PrTreeSnapshot>,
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
            // with read tools the models read the tree of the PR's head
            // commit, extracted from the working directory's repository into
            // a temp dir (#400).
            let extracted_head = if review_tools == ReviewTools::Read {
                Some(extract_pr_head(sources, pr, working_dir.as_deref(), snapshot).await?)
            } else {
                None
            };
            let (diff, title) = sources.pr_diff(pr).await?;
            // `gh pr diff` cannot be pinned to a commit, so read the head
            // again: a push between the two lookups would give the votes the
            // diff of a newer head than the tree they read.
            if let Some(before) = extracted_head {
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

    // With the tree of the PR's head commit extracted, the read tools read
    // it, not the working directory (#400).
    let tool_executor = match snapshot.as_ref() {
        Some(snapshot) => tool_executor_at(snapshot.root()),
        None => tool_executor,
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
            review_tool_names,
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
                review_tool_names,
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

#[allow(clippy::too_many_arguments)]
fn print_output(
    output: ReviewOutputFormat,
    pr: Option<u64>,
    title: Option<String>,
    votes: Vec<Vote>,
    quorum_met: bool,
    synthesis: Option<SynthesisResult>,
    review_tools: ReviewTools,
    review_tool_names: Vec<String>,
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
                review_tool_names,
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
/// tools the voting models were given; and with it `review_tool_names`
/// (#402), the names of those tools in the order they were given (`[]` for
/// `"none"`).
#[allow(clippy::too_many_arguments)]
fn build_json_record(
    pr: Option<u64>,
    title: Option<String>,
    votes: Vec<Vote>,
    quorum_met: bool,
    synthesis: Option<SynthesisResult>,
    review_tools: ReviewTools,
    review_tool_names: Vec<String>,
    timestamp: String,
) -> serde_json::Value {
    let vote_result = VoteResult::from_votes(votes);
    let target = QuorumTarget::pr_review(pr, title);
    let mut payload = QuorumResultPayload::new(QuorumTopic::PrReview, target, &vote_result)
        .with_quorum_met(quorum_met)
        .with_review_tools(review_tools, review_tool_names);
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

/// Where `review` gets a PR's diff, title and head commit, and the tree of
/// that commit. [`GhGitSources`] runs `gh` and `git`; tests stub it.
trait ReviewSources {
    /// The PR's diff and title ([`fetch_pr_diff`]).
    async fn pr_diff(&self, pr: u64) -> Result<(String, Option<String>)>;
    /// The PR's head commit, or why it could not be read.
    async fn pr_head_commit(&self, pr: u64) -> std::result::Result<String, String>;
    /// Whether `commit` is in the repository `dir` is in ([`find_commit`]).
    async fn find_commit(&self, dir: &str, commit: &str) -> CommitPresence;
    /// The work tree `dir` is in, if any ([`work_tree`]).
    async fn work_tree(&self, dir: &str) -> WorkTree;
    /// Write the tree of `commit`, from the repository `dir` is in, into the
    /// empty directory `dest` ([`extract_commit_tree`]).
    async fn extract_tree(
        &self,
        dir: &str,
        commit: &str,
        dest: &std::path::Path,
    ) -> std::result::Result<(), String>;
}

/// Builds the tool executor whose read tools are rooted at the given
/// directory (#400).
pub type ToolExecutorAt = dyn Fn(&str) -> Arc<dyn ToolExecutorPort> + Send + Sync;

/// Whether a commit is in the repository of a directory (#400).
#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitPresence {
    /// The commit is in the repository, with its full ID as git printed it.
    Present(String),
    /// git read the repository, and the commit is not in it.
    Missing,
    /// The repository could not be read, with the reason.
    Unavailable(String),
}

/// The work tree a directory is in (#409).
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkTree {
    /// The directory is in a work tree, with its root as git printed it.
    Root(std::path::PathBuf),
    /// The directory is in a repository with no work tree: a `.git`
    /// directory or a bare repository.
    None,
    /// git could not tell, with the reason.
    Unavailable(String),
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

    async fn find_commit(&self, dir: &str, commit: &str) -> CommitPresence {
        find_commit(dir, commit).await
    }

    async fn work_tree(&self, dir: &str) -> WorkTree {
        work_tree(dir).await
    }

    async fn extract_tree(
        &self,
        dir: &str,
        commit: &str,
        dest: &std::path::Path,
    ) -> std::result::Result<(), String> {
        extract_commit_tree(dir, commit, dest).await
    }
}

/// Steps 1 to 3 of a `--pr` review with read tools (#400): read the PR's head
/// commit, check that it is in the repository of the working directory, and
/// extract its tree into a new temp dir. The temp dir goes into `snapshot` as
/// soon as it exists, so the caller removes it even when the extraction fails
/// halfway. Returns the PR's head commit as `gh` gave it.
///
/// Every failure is an error (exit code 2) before any model is called: the
/// review never falls back to reading the working directory, or to
/// `review.tools = none`, on its own. The working directory's HEAD does not
/// matter, nor does which directory of the repository it is.
async fn extract_pr_head<S: ReviewSources>(
    sources: &S,
    pr: u64,
    working_dir: Option<&str>,
    snapshot: &mut Option<PrTreeSnapshot>,
) -> Result<String> {
    let pr_head = sources.pr_head_commit(pr).await.map_err(|reason| {
        anyhow::anyhow!(
            "could not read the head commit of PR #{pr}, whose tree --tools read needs: {reason}\n\
             To fix it, run the review again once `gh pr view {pr}` works, or pass --tools none \
             to review the diff without tools"
        )
    })?;
    // `main` falls back to the current directory, so this only happens when
    // that could not be read either.
    let Some(working_dir) = working_dir else {
        anyhow::bail!(
            "the working directory is not known, so the head commit of PR #{pr} cannot be \
             looked up for --tools read\n\
             To fix it, pass a directory of the repository as -w, or pass --tools none to review \
             the diff without tools"
        );
    };
    let pr_label = format!("PR #{} head:", pr);
    let commit = match sources.find_commit(working_dir, &pr_head).await {
        CommitPresence::Present(commit) => commit,
        CommitPresence::Missing => anyhow::bail!(
            "the head commit of PR #{pr} is not in the repository of the working directory, \
             so its tree cannot be extracted for --tools read\n\
             \x20 {:<19}{working_dir}\n\
             \x20 {pr_label:<19}{pr_head}\n\
             To fix it, do one of these:\n\
             \x20 - fetch the commit into that repository (copilot-quorum does not fetch), e.g. \
             in the working directory:\n\
             \x20     git fetch origin pull/{pr}/head\n\
             \x20 - pass --tools none to review the diff without tools",
            "working directory:",
        ),
        CommitPresence::Unavailable(reason) => anyhow::bail!(
            "could not look up the head commit of PR #{pr} in the repository of the working \
             directory, whose tree --tools read needs: {reason}\n\
             \x20 {:<19}{working_dir}\n\
             \x20 {pr_label:<19}{pr_head}\n\
             To fix it, pass a directory of a git repository that has the commit as -w, or pass \
             --tools none to review the diff without tools",
            "working directory:",
        ),
    };
    // The temp dir goes neither in the working directory nor in the work tree
    // it is in (#409). One that cannot be read could hold the temp dir, so
    // the review stops rather than check the working directory alone.
    let work_tree = match sources.work_tree(working_dir).await {
        WorkTree::Root(root) => Some(root),
        WorkTree::None => None,
        WorkTree::Unavailable(reason) => anyhow::bail!(
            "could not read the work tree of the working directory, which the temp dir for the \
             tree of the head commit of PR #{pr} must be outside of for --tools read: {reason}\n\
             \x20 {:<19}{working_dir}\n\
             To fix it, pass a directory of a git repository that has the commit as -w, or pass \
             --tools none to review the diff without tools",
            "working directory:",
        ),
    };
    let snapshot = snapshot.insert(PrTreeSnapshot::create(
        pr,
        working_dir,
        work_tree.as_deref(),
    )?);
    sources
        .extract_tree(working_dir, &commit, snapshot.path())
        .await
        .map_err(|reason| {
            anyhow::anyhow!(
                "could not extract the tree of the head commit of PR #{pr} ({commit}) into {}, \
                 which --tools read needs: {reason}\n\
                 To fix it, remove the cause and run the review again, or pass --tools none to \
                 review the diff without tools",
                snapshot.root()
            )
        })?;
    tracing::info!(
        "review: extracted the tree of the head commit {} of PR #{} into {}; the read tools read it",
        commit,
        pr,
        snapshot.root()
    );
    Ok(pr_head)
}

/// The temp dir a `--pr` review with read tools extracts the tree of the PR's
/// head commit into and roots the read tools at (#400):
/// `<system temp dir>/copilot-quorum-pr<N>-<6 random characters>`, made with
/// the permission bits `0700` (only its owner can read and write it). Only
/// the permission bits are set: ACLs are neither checked nor changed, as for
/// the log directory, so an ACL of the system temp dir that passes on access
/// to new directories can let other users read the tree (#409). It takes as
/// much disk as the tree, with no limit.
///
/// [`run_with_sources`] removes it with [`PrTreeSnapshot::remove`] before
/// `run` returns. A review killed by a signal can leave it behind.
struct PrTreeSnapshot {
    dir: tempfile::TempDir,
    /// `dir`'s path, as the read tools' root.
    root: String,
}

impl PrTreeSnapshot {
    fn create(pr: u64, working_dir: &str, work_tree: Option<&std::path::Path>) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let cannot = |reason: String| {
            anyhow::anyhow!(
                "could not create a temp dir for the tree of the head commit of PR #{pr}, which \
                 --tools read needs: {reason}\n\
                 To fix it, set TMPDIR to a writable directory outside the working directory and \
                 the work tree it is in, or pass --tools none to review the diff without tools"
            )
        };
        let parent =
            snapshot_parent(&std::env::temp_dir(), working_dir, work_tree).map_err(cannot)?;
        let prefix = format!("copilot-quorum-pr{}-", pr);
        let dir = tempfile::Builder::new()
            .prefix(&prefix)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&parent)
            .map_err(|e| cannot(format!("{}: {}", parent.display(), e)))?;
        let root = dir
            .path()
            .to_str()
            .ok_or_else(|| cannot(format!("{} is not valid UTF-8", dir.path().display())))?
            .to_string();
        Ok(Self { dir, root })
    }

    fn path(&self) -> &std::path::Path {
        self.dir.path()
    }

    fn root(&self) -> &str {
        &self.root
    }

    /// Remove the temp dir. A failure is reported on stderr in one line,
    /// with the path left behind; the exit code stays as the review decided,
    /// since the review's result is valid.
    fn remove(self) {
        let root = self.root;
        if let Err(e) = self.dir.close() {
            eprintln!(
                "Review could not remove the temp dir of the PR's tree, which is left at {}: {}",
                root, e
            );
        }
    }
}

/// The directory the temp dir of a PR's tree goes in (#400): the system's
/// temp dir (`temp_dir`, which is `TMPDIR` when set), made absolute and
/// canonical — a relative `TMPDIR` is resolved against the current directory
/// — and never inside the working directory or the work tree it is in
/// (`work_tree`, the root of that work tree), which the review must not
/// write to (#409). With no work tree (a `.git` directory, a bare
/// repository), the working directory alone is checked.
fn snapshot_parent(
    temp_dir: &std::path::Path,
    working_dir: &str,
    work_tree: Option<&std::path::Path>,
) -> std::result::Result<std::path::PathBuf, String> {
    let parent = std::fs::canonicalize(temp_dir)
        .map_err(|e| format!("the temp dir {} cannot be used: {}", temp_dir.display(), e))?;
    // `dir`, resolved, when it holds `parent`. A directory that does not
    // resolve contains nothing.
    let holding = |dir: &std::path::Path| {
        std::fs::canonicalize(dir)
            .or_else(|_| std::path::absolute(dir))
            .ok()
            .filter(|dir| parent.starts_with(dir))
    };
    if let Some(working_dir) = holding(std::path::Path::new(working_dir)) {
        return Err(format!(
            "the temp dir {} is inside the working directory {}; set TMPDIR to an absolute \
             path outside it",
            parent.display(),
            working_dir.display()
        ));
    }
    if let Some(root) = work_tree.and_then(holding) {
        return Err(format!(
            "the temp dir {} is inside the work tree {} of the working directory {}; set TMPDIR \
             to an absolute path outside that work tree",
            parent.display(),
            root.display(),
            working_dir
        ));
    }
    Ok(parent)
}

/// Keeps git from fetching an object a partial clone lacks from its promisor
/// remote, so the commit lookup and the extraction only read what the
/// repository has (#400: copilot-quorum does not fetch). It is set on those
/// git commands only, never in the process's environment.
const NO_LAZY_FETCH: &str = "GIT_NO_LAZY_FETCH";

/// Whether `commit`, a full commit ID, is in the repository `dir` is in
/// (#400). `dir` can be any directory of the repository, one with no work
/// tree (a `.git` directory, a bare repository) included. Reads only.
async fn find_commit(dir: &str, commit: &str) -> CommitPresence {
    // `gh` gives a full ID; anything else is never passed to git.
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return CommitPresence::Unavailable(format!("{:?} is not a full commit ID", commit));
    }
    let spec = format!("{}^{{commit}}", commit);
    let output = git_command(dir, &["rev-parse", "--verify", "--quiet", &spec])
        .env(NO_LAZY_FETCH, "1")
        .output()
        .await;
    match output {
        Err(e) => CommitPresence::Unavailable(format!("failed to run `git`: {}", e)),
        Ok(output) if output.status.success() => {
            let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if id.is_empty() {
                CommitPresence::Unavailable("`git rev-parse` printed nothing".to_string())
            } else {
                CommitPresence::Present(id)
            }
        }
        // With `--quiet`, a name that is not a commit of the repository fails
        // without a message; git writes one when it cannot read the
        // repository at all (not a repository, no such directory).
        Ok(output) if output.stderr.is_empty() => CommitPresence::Missing,
        Ok(output) => CommitPresence::Unavailable(one_line(&output.stderr)),
    }
}

/// The work tree `dir` is in (#409): its root when `dir` is in one, and
/// [`WorkTree::None`] when `dir` is in a repository with no work tree (a
/// `.git` directory, a bare repository). Reads only.
async fn work_tree(dir: &str) -> WorkTree {
    // `true` in a work tree, `false` in a `.git` directory or a bare
    // repository; git exits with 0 on both.
    let inside = match git_command(dir, &["rev-parse", "--is-inside-work-tree"])
        .output()
        .await
    {
        Err(e) => return WorkTree::Unavailable(format!("failed to run `git`: {}", e)),
        Ok(output) if !output.status.success() => {
            return WorkTree::Unavailable(format!(
                "`git rev-parse --is-inside-work-tree` failed: {}",
                one_line(&output.stderr)
            ));
        }
        Ok(output) => String::from_utf8_lossy(&output.stdout).trim().to_string(),
    };
    match inside.as_str() {
        "true" => {}
        "false" => return WorkTree::None,
        _ => {
            return WorkTree::Unavailable(format!(
                "`git rev-parse --is-inside-work-tree` printed {:?}",
                inside
            ));
        }
    }
    match git_command(dir, &["rev-parse", "--show-toplevel"])
        .output()
        .await
    {
        Err(e) => WorkTree::Unavailable(format!("failed to run `git`: {}", e)),
        Ok(output) if !output.status.success() => WorkTree::Unavailable(format!(
            "`git rev-parse --show-toplevel` failed: {}",
            one_line(&output.stderr)
        )),
        Ok(output) => {
            use std::os::unix::ffi::OsStrExt;
            let root = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
            if root.is_empty() {
                WorkTree::Unavailable("`git rev-parse --show-toplevel` printed nothing".to_string())
            } else {
                WorkTree::Root(std::ffi::OsStr::from_bytes(root).into())
            }
        }
    }
}

/// What a file of a commit's tree is, from its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeEntryKind {
    File,
    Executable,
    Symlink,
    Submodule,
}

/// One file of a commit's tree, from `git ls-tree`.
struct TreeEntry {
    kind: TreeEntryKind,
    object: String,
    path: std::path::PathBuf,
}

/// Write the tree of `commit`, from the repository `dir` is in, into the
/// empty directory `dest` (#400).
///
/// git only reads: `git ls-tree` lists the files, `git cat-file --batch`
/// gives each blob's bytes, and this function writes the files. So the
/// repository's work tree, index, HEAD, refs and config stay as they were, a
/// repository with no work tree works too, and each file is its blob as
/// committed: no line-ending conversion, no filter (no filter program runs,
/// and a Git LFS file stays its pointer), and `export-ignore` leaves nothing
/// out. An executable file keeps its executable bit, a symbolic link is made
/// as a link, a submodule is an empty directory, and there is no `.git`.
async fn extract_commit_tree(
    dir: &str,
    commit: &str,
    dest: &std::path::Path,
) -> std::result::Result<(), String> {
    let entries = list_tree(dir, commit).await?;
    // Like git's checkout, refuse a path under a symbolic link of the tree,
    // which would lead out of `dest`.
    let links: std::collections::HashSet<&std::path::Path> = entries
        .iter()
        .filter(|e| e.kind == TreeEntryKind::Symlink)
        .map(|e| e.path.as_path())
        .collect();
    for entry in &entries {
        if let Some(link) = entry.path.ancestors().skip(1).find(|a| links.contains(a)) {
            return Err(format!(
                "the tree has {} under the symbolic link {}",
                entry.path.display(),
                link.display()
            ));
        }
    }
    // Every directory before the first link (#409): a directory made after a
    // link could go through it — on a file system that ignores letter case,
    // a link `A` is also the directory `a` of a path `a/b`, which passes the
    // check above.
    create_tree_dirs(dest, &entries).await?;
    // Symbolic links last: no link exists while the files are written.
    let blobs: Vec<&TreeEntry> = entries
        .iter()
        .filter(|e| matches!(e.kind, TreeEntryKind::File | TreeEntryKind::Executable))
        .chain(entries.iter().filter(|e| e.kind == TreeEntryKind::Symlink))
        .collect();
    write_blobs(dir, dest, &blobs).await
}

/// Create every directory of `entries` under `dest`: each submodule's, and
/// the parent of each file and symbolic link. [`read_blobs`] makes no
/// directory, so this runs before it, while no link exists yet (#409).
async fn create_tree_dirs(
    dest: &std::path::Path,
    entries: &[TreeEntry],
) -> std::result::Result<(), String> {
    let dirs: std::collections::BTreeSet<&std::path::Path> = entries
        .iter()
        .filter_map(|e| match e.kind {
            TreeEntryKind::Submodule => Some(e.path.as_path()),
            _ => e.path.parent(),
        })
        .collect();
    for dir in dirs {
        let path = dest.join(dir);
        tokio::fs::create_dir_all(&path)
            .await
            .map_err(|e| format!("failed to create {}: {}", path.display(), e))?;
    }
    Ok(())
}

/// The files of the tree of `commit`, with paths from the tree's root.
async fn list_tree(dir: &str, commit: &str) -> std::result::Result<Vec<TreeEntry>, String> {
    // `--full-tree`: the whole tree, also when `dir` is a subdirectory.
    let output = git_command(dir, &["ls-tree", "-r", "-z", "--full-tree", commit])
        .env(NO_LAZY_FETCH, "1")
        .output()
        .await
        .map_err(|e| format!("failed to run `git ls-tree`: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "`git ls-tree {}` failed: {}",
            commit,
            one_line(&output.stderr)
        ));
    }
    output
        .stdout
        .split(|&b| b == 0)
        .filter(|record| !record.is_empty())
        .map(parse_tree_entry)
        .collect()
}

/// One record of `git ls-tree -z`: `<mode> SP <type> SP <object> TAB <path>`.
fn parse_tree_entry(record: &[u8]) -> std::result::Result<TreeEntry, String> {
    let unexpected = || {
        format!(
            "unexpected output of `git ls-tree`: {:?}",
            String::from_utf8_lossy(record)
        )
    };
    let tab = record
        .iter()
        .position(|&b| b == b'\t')
        .ok_or_else(unexpected)?;
    let (meta, path) = (&record[..tab], &record[tab + 1..]);
    let meta = std::str::from_utf8(meta).map_err(|_| unexpected())?;
    let mut fields = meta.split(' ');
    let (Some(mode), Some(_), Some(object), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(unexpected());
    };
    if object.is_empty() || !object.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unexpected());
    }
    let kind = match mode {
        "100644" | "100664" => TreeEntryKind::File,
        "100755" => TreeEntryKind::Executable,
        "120000" => TreeEntryKind::Symlink,
        "160000" => TreeEntryKind::Submodule,
        _ => {
            return Err(format!(
                "the tree has {:?} with a mode the extraction does not know: {}",
                String::from_utf8_lossy(path),
                mode
            ));
        }
    };
    Ok(TreeEntry {
        kind,
        object: object.to_string(),
        path: checked_tree_path(path)?,
    })
}

/// A path of `git ls-tree`, as a relative path under the extracted tree's
/// root, or why it cannot be one. Like git's checkout, this refuses a path
/// that would leave the root (an empty, `.` or `..` component, a leading
/// `/`) or go into `.git` (in any letter case, as the read tools match it).
fn checked_tree_path(path: &[u8]) -> std::result::Result<std::path::PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    let refused = path.is_empty()
        || path.split(|&b| b == b'/').any(|component| {
            component.is_empty()
                || component == b"."
                || component == b".."
                || component.eq_ignore_ascii_case(b".git")
        });
    if refused {
        return Err(format!(
            "the tree has a path git would not check out: {:?}",
            String::from_utf8_lossy(path)
        ));
    }
    Ok(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

/// Write the blob of each of `entries` (files and symbolic links) to its
/// path under `dest`, reading the blobs from one `git cat-file --batch`.
async fn write_blobs(
    dir: &str,
    dest: &std::path::Path,
    entries: &[&TreeEntry],
) -> std::result::Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut command = git_command(dir, &["cat-file", "--batch"]);
    command.env(NO_LAZY_FETCH, "1");
    run_cat_file(command, dest, entries).await
}

/// How much of the stderr of `git cat-file --batch` the extraction keeps for
/// its error message (#409): the first 64 KiB. The rest is read and dropped,
/// so a flood of stderr takes no memory.
const CAT_FILE_STDERR_LIMIT: usize = 64 * 1024;

/// Run `command`, a `git cat-file --batch`, with the objects of `entries`
/// on its stdin, and write each blob it answers to its entry's path under
/// `dest`. Any command that answers like it works, so tests pass a shell.
async fn run_cat_file(
    mut command: tokio::process::Command,
    dest: &std::path::Path,
    entries: &[&TreeEntry],
) -> std::result::Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to run `git cat-file`: {}", e))?;
    let mut request = Vec::new();
    for entry in entries {
        request.extend_from_slice(entry.object.as_bytes());
        request.push(b'\n');
    }
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // Written from another task, since git answers while it reads.
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&request).await;
    });
    // Read from another task too, while stdout is read (#409): a git that
    // filled the pipe of stderr would stop answering on stdout.
    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr = tokio::spawn(read_capped(stderr, CAT_FILE_STDERR_LIMIT));
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("stdout is piped"));
    let written = read_blobs(&mut stdout, dest, entries).await;
    if written.is_err() {
        // Stopped before it is waited for: git may be waiting to write an
        // answer that is no longer read.
        let _ = child.start_kill();
    }
    drop(stdout);
    let status = child.wait().await;
    let _ = writer.await;
    let stderr = stderr
        .await
        .map(|bytes| one_line(&bytes))
        .unwrap_or_default();
    match (written, status) {
        (Ok(()), Ok(status)) if status.success() => Ok(()),
        (Ok(()), Ok(_)) => Err(format!("`git cat-file --batch` failed: {}", stderr)),
        (Ok(()), Err(e)) => Err(format!("failed to wait for `git cat-file`: {}", e)),
        (Err(reason), _) if stderr.is_empty() => Err(reason),
        (Err(reason), _) => Err(format!("{} (git: {})", reason, stderr)),
    }
}

/// Read `reader` to its end, keeping its first `limit` bytes and dropping
/// the rest.
async fn read_capped<R>(mut reader: R, limit: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return kept,
            Ok(n) => {
                let room = limit.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

/// The largest blob of a symbolic link the extraction reads (#409): 4096
/// bytes, Linux's `PATH_MAX`, the most Linux takes as a link's target. The
/// target is read into memory to make the link, so a larger blob fails
/// before it is read; making the link would fail anyway.
const SYMLINK_TARGET_LIMIT: u64 = 4096;

/// Read the answers of `git cat-file --batch` to the objects of `entries`,
/// in order, and write each blob to its entry's path under `dest`. It makes
/// no directory: [`create_tree_dirs`] has made them, and a file or link
/// whose parent is missing fails (#409).
async fn read_blobs<R>(
    stdout: &mut R,
    dest: &std::path::Path,
    entries: &[&TreeEntry],
) -> std::result::Result<(), String>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use std::os::unix::ffi::OsStrExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let read_error = |e: std::io::Error| format!("failed to read from `git cat-file`: {}", e);
    let mut header = Vec::new();
    for entry in entries {
        header.clear();
        stdout
            .read_until(b'\n', &mut header)
            .await
            .map_err(read_error)?;
        let line = String::from_utf8_lossy(&header);
        let line = line.strip_suffix('\n').unwrap_or(&line);
        // `<object> SP blob SP <size>`, or `<object> SP missing`.
        let size = match line.split(' ').collect::<Vec<_>>()[..] {
            [object, "blob", size] if object.eq_ignore_ascii_case(&entry.object) => {
                size.parse::<u64>().ok()
            }
            _ => None,
        };
        let Some(size) = size else {
            return Err(format!(
                "could not read the blob {} of {}: `git cat-file --batch` answered {:?}",
                entry.object,
                entry.path.display(),
                line
            ));
        };
        let path = dest.join(&entry.path);
        let write_error = |e: std::io::Error| format!("failed to write {}: {}", path.display(), e);
        let mut content = (&mut *stdout).take(size);
        let read = match entry.kind {
            TreeEntryKind::Symlink => {
                if size > SYMLINK_TARGET_LIMIT {
                    return Err(format!(
                        "the symbolic link {} has a target of {} bytes, over the limit of {} bytes",
                        entry.path.display(),
                        size,
                        SYMLINK_TARGET_LIMIT
                    ));
                }
                let mut target = Vec::new();
                let read = content.read_to_end(&mut target).await.map_err(read_error)?;
                tokio::fs::symlink(std::ffi::OsStr::from_bytes(&target), &path)
                    .await
                    .map_err(write_error)?;
                read as u64
            }
            kind => {
                let mode = if kind == TreeEntryKind::Executable {
                    0o755
                } else {
                    0o644
                };
                let mut file = tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&path)
                    .await
                    .map_err(write_error)?;
                let read = tokio::io::copy(&mut content, &mut file)
                    .await
                    .map_err(write_error)?;
                file.flush().await.map_err(write_error)?;
                read
            }
        };
        // Each blob is followed by a newline.
        let mut newline = [0u8; 1];
        if read != size || stdout.read_exact(&mut newline).await.is_err() || newline != *b"\n" {
            return Err(format!(
                "`git cat-file --batch` ended in the middle of the blob of {}",
                entry.path.display()
            ));
        }
    }
    Ok(())
}

/// The environment variables git treats as local to one repository (the list
/// `git rev-parse --local-env-vars` prints, and what git itself clears before
/// it runs a command in another repository). [`git_command`] removes them all,
/// not just `GIT_DIR`/`GIT_WORK_TREE`/`GIT_COMMON_DIR`/`GIT_INDEX_FILE`: any of
/// them set by a caller such as a git hook or `git rebase --exec` would make
/// git read a repository, object store or index other than the one at `-C
/// <dir>`, and none of them is needed to read `<dir>`'s own repository.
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

/// `git --no-replace-objects -C <dir> <args>` without [`GIT_REPO_LOCAL_ENV`],
/// so `-C <dir>` alone decides which repository and work tree git reads.
/// Every `git` call of `review` goes through here. `--no-replace-objects`
/// keeps the repository's replace refs (`git replace`) from putting other
/// objects in the place of the commit's (#409): the extracted tree is the
/// commit's own, the one the PR's diff on GitHub is of.
fn git_command(dir: &str, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(dir)
        .args(args);
    for var in GIT_REPO_LOCAL_ENV {
        command.env_remove(var);
    }
    command
}

/// After the diff is fetched, check that the PR's head commit read again is
/// still the one whose tree was extracted (#388, #400).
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
         To fix it, fetch the new head commit into the repository of the working directory \
         (git fetch origin pull/{pr}/head) and run the review again, or pass --tools none to \
         review the diff without tools"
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

    /// The names of the three read tools, in the order the default spec
    /// gives them to a review vote (#402).
    fn three_read_tool_names() -> Vec<String> {
        vec![
            "read_file".to_string(),
            "glob_search".to_string(),
            "grep_search".to_string(),
        ]
    }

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
            Vec::new(),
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
            Vec::new(),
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
            Vec::new(),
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
            Vec::new(),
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
    use std::os::unix::fs::PermissionsExt;

    const UNAVAILABLE: &str = "unavailable-model-339";
    /// A model that answers without a verdict line (#340).
    const NO_VERDICT: &str = "no-verdict-model-340";
    /// Models whose session never answers (#405): any name with this prefix.
    const SILENT: &str = "silent-model-405";
    const SILENT_2: &str = "silent-model-405-b";
    /// A model that rejects (#400).
    const REJECTS: &str = "rejecting-model-400";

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
    /// `NO_VERDICT`, which answers with a preamble and no verdict line,
    /// `REJECTS`, which rejects (#400), and the `SILENT` models, which never
    /// answer (#405).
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
            } else if name == REJECTS {
                "This breaks the build.\n\nVERDICT: REJECT"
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
            &tools_at,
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
            Vec::new(),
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

    /// Records the payload of every `quorum_result` event the JSONL log gets.
    #[derive(Default)]
    struct QuorumResultLogger {
        payloads: Mutex<Vec<serde_json::Value>>,
    }

    impl quorum_application::ConversationLogger for QuorumResultLogger {
        fn log(&self, event: quorum_application::ConversationEvent) {
            if event.event_type == "quorum_result" {
                self.payloads.lock().unwrap().push(event.payload);
            }
        }
    }

    /// Run `review` on one review model with `review.tools` set to `tools`
    /// (left at its default when `None`), and return the exit code and the
    /// session kinds it created, votes first and the moderator last.
    async fn run_review_session_kinds(
        tools: Option<&str>,
        test_name: &str,
    ) -> (i32, Vec<(&'static str, String)>) {
        let (exit, kinds, _logged) = run_review_logged(tools, test_name).await;
        (exit, kinds)
    }

    /// [`run_review_session_kinds`], also returning the `quorum_result`
    /// payloads the JSONL log got (#402).
    async fn run_review_logged(
        tools: Option<&str>,
        test_name: &str,
    ) -> (i32, Vec<(&'static str, String)>, Vec<serde_json::Value>) {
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
        let logger = Arc::new(QuorumResultLogger::default());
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
            &tools_at,
            Arc::new(JsonSchemaToolConverter),
            Arc::new(LocalContextLoader::new()),
            Arc::new(Mutex::new(config)),
            logger.clone(),
            Arc::new(NoScriptingEngine),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&diff_path);

        let kinds = gateway.kinds.lock().unwrap().clone();
        assert_eq!(kinds.last().map(|(_, m)| m.clone()), Some(moderator));
        let logged = logger.payloads.lock().unwrap().clone();
        (exit, kinds, logged)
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

    // #402: through the real tool executor and its default spec, the JSONL
    // log of a review with read tools names the three read tools in order,
    // and that of a review without tools names none.
    #[tokio::test]
    async fn run_logs_the_review_tool_names_of_the_real_tool_executor() {
        for (tools, test_name, expected_tools, expected_names) in [
            (
                Some("read"),
                "tool-names-read",
                "read",
                serde_json::json!(["read_file", "glob_search", "grep_search"]),
            ),
            (None, "tool-names-none", "none", serde_json::json!([])),
        ] {
            let (exit, _kinds, logged) = run_review_logged(tools, test_name).await;
            assert_eq!(exit, EXIT_APPROVED);
            assert_eq!(logged.len(), 1, "{:?}", logged);
            assert_eq!(logged[0]["review_tools"], expected_tools);
            assert_eq!(logged[0]["review_tool_names"], expected_names);
        }
    }

    // ---- `review_tools` in the JSON record (#388) ----

    // #402: with the names of the tools, in the order they were given, an
    // empty array for `none`.
    #[test]
    fn json_record_reports_review_tools() {
        for (tools, names, expected, expected_names) in [
            (ReviewTools::None, vec![], "none", serde_json::json!([])),
            (
                ReviewTools::Read,
                vec![
                    "read_file".to_string(),
                    "list_dir".to_string(),
                    "glob_search".to_string(),
                    "grep_search".to_string(),
                ],
                "read",
                serde_json::json!(["read_file", "list_dir", "glob_search", "grep_search"]),
            ),
        ] {
            for quorum_met in [true, false] {
                let record = build_json_record(
                    Some(392),
                    None,
                    sample_votes(),
                    quorum_met,
                    quorum_met.then(sample_synthesis),
                    tools,
                    names.clone(),
                    "2027-01-01T00:00:00.000Z".to_string(),
                );
                assert_eq!(record["review_tools"], expected);
                assert_eq!(record["review_tool_names"], expected_names);
                assert_eq!(record["quorum_met"], quorum_met);
                assert_eq!(record["api_version"], 1);
                // A vote without a tool report has no `tool_report` key (#396).
                assert!(record["votes"][0].get("tool_report").is_none());
            }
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
            three_read_tool_names(),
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
                three_read_tool_names(),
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

    // ---- `--pr` with read tools: the tree of the PR's head commit (#388, #400) ----

    const PR_HEAD: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const OTHER_HEAD: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn one_line_joins_a_multi_line_message() {
        assert_eq!(
            one_line(b"fatal: not a git repository\nStopping at filesystem boundary.\n"),
            "fatal: not a git repository Stopping at filesystem boundary."
        );
        assert_eq!(one_line(b""), "");
    }

    /// What [`StubSources`] answers for the git lookups (#400, #409).
    enum StubGit {
        /// The real lookups ([`find_commit`], [`work_tree`] and
        /// [`extract_commit_tree`]) on the working directory.
        Real,
        /// Fixed answers. The extraction writes one file before it returns
        /// `extract`, so a failed one leaves a partial tree behind.
        Fixed {
            commit: CommitPresence,
            work_tree: WorkTree,
            extract: std::result::Result<(), String>,
        },
    }

    /// [`ReviewSources`] that returns fixed answers (or, with
    /// [`StubGit::Real`], runs the real git lookups) and records each lookup.
    struct StubSources {
        /// The answer of each `pr_head_commit` call in turn; the last one
        /// repeats.
        pr_heads: Vec<std::result::Result<String, String>>,
        /// What `pr_diff` fails with, when it fails.
        diff_error: Option<String>,
        git: StubGit,
        calls: Mutex<Vec<String>>,
        /// The `dest` of each `extract_tree` call, with its permission bits
        /// at the time of the call.
        extracted_to: Mutex<Vec<(std::path::PathBuf, u32)>>,
    }

    impl StubSources {
        /// PR #392 with its head at [`PR_HEAD`], which is in the repository
        /// and extracts.
        fn matching() -> Self {
            Self::with_pr_heads(vec![Ok(PR_HEAD.into())])
        }

        fn with_pr_heads(pr_heads: Vec<std::result::Result<String, String>>) -> Self {
            Self {
                pr_heads,
                diff_error: None,
                git: StubGit::Fixed {
                    commit: CommitPresence::Present(PR_HEAD.into()),
                    work_tree: WorkTree::Root("/tmp/pr-head".into()),
                    extract: Ok(()),
                },
                calls: Mutex::new(Vec::new()),
                extracted_to: Mutex::new(Vec::new()),
            }
        }

        /// PR #392 with its head at `pr_head`, and the real git lookups.
        fn real_git(pr_head: &str) -> Self {
            Self {
                git: StubGit::Real,
                ..Self::with_pr_heads(vec![Ok(pr_head.to_string())])
            }
        }

        fn with_commit(mut self, presence: CommitPresence) -> Self {
            if let StubGit::Fixed { commit, .. } = &mut self.git {
                *commit = presence;
            }
            self
        }

        fn with_work_tree(mut self, answer: WorkTree) -> Self {
            if let StubGit::Fixed { work_tree, .. } = &mut self.git {
                *work_tree = answer;
            }
            self
        }

        fn with_extract(mut self, result: std::result::Result<(), String>) -> Self {
            if let StubGit::Fixed { extract, .. } = &mut self.git {
                *extract = result;
            }
            self
        }

        fn with_diff_error(mut self, reason: &str) -> Self {
            self.diff_error = Some(reason.to_string());
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn extracted_to(&self) -> Vec<(std::path::PathBuf, u32)> {
            self.extracted_to.lock().unwrap().clone()
        }
    }

    impl ReviewSources for StubSources {
        async fn pr_diff(&self, pr: u64) -> Result<(String, Option<String>)> {
            self.calls.lock().unwrap().push(format!("pr_diff {}", pr));
            if let Some(reason) = &self.diff_error {
                anyhow::bail!("{}", reason);
            }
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

        async fn find_commit(&self, dir: &str, commit_id: &str) -> CommitPresence {
            self.calls
                .lock()
                .unwrap()
                .push(format!("find_commit {} {}", dir, commit_id));
            match &self.git {
                StubGit::Real => find_commit(dir, commit_id).await,
                StubGit::Fixed { commit, .. } => commit.clone(),
            }
        }

        async fn work_tree(&self, dir: &str) -> WorkTree {
            self.calls
                .lock()
                .unwrap()
                .push(format!("work_tree {}", dir));
            match &self.git {
                StubGit::Real => work_tree(dir).await,
                StubGit::Fixed { work_tree, .. } => work_tree.clone(),
            }
        }

        async fn extract_tree(
            &self,
            dir: &str,
            commit_id: &str,
            dest: &std::path::Path,
        ) -> std::result::Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("extract_tree {} {}", dir, commit_id));
            let mode = std::fs::metadata(dest)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            self.extracted_to
                .lock()
                .unwrap()
                .push((dest.to_path_buf(), mode));
            match &self.git {
                StubGit::Real => extract_commit_tree(dir, commit_id, dest).await,
                StubGit::Fixed { extract, .. } => {
                    std::fs::write(dest.join("a.rs"), "fn a() {}\n").map_err(|e| e.to_string())?;
                    extract.clone()
                }
            }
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

    /// [`ToolExecutorAt`] for the tests: a [`LocalToolExecutor`] rooted at
    /// the directory, as `main` builds it.
    fn tools_at(root: &str) -> Arc<dyn ToolExecutorPort> {
        Arc::new(LocalToolExecutor::new().with_working_dir(root))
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
            &tools_at,
            Arc::new(JsonSchemaToolConverter),
            Arc::new(LocalContextLoader::new()),
            Arc::new(Mutex::new(config)),
            Arc::new(NoConversationLogger),
            Arc::new(NoScriptingEngine),
            sources,
        )
        .await
    }

    fn session_kinds(gateway: &KindRecordingGateway) -> Vec<&'static str> {
        gateway
            .kinds
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| *k)
            .collect()
    }

    // #400 (K6): a `--pr` review with read tools reads the PR's head, checks
    // that the commit is in the repository of the working directory,
    // extracts its tree, fetches the diff and reads the head again, in this
    // order, and then votes with the read tools.
    #[tokio::test]
    async fn pr_review_with_read_tools_checks_extracts_and_fetches_in_order() {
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
                format!("find_commit /tmp/pr-head {}", PR_HEAD),
                "work_tree /tmp/pr-head".to_string(),
                format!("extract_tree /tmp/pr-head {}", PR_HEAD),
                "pr_diff 392".to_string(),
                "pr_head_commit 392".to_string(),
            ]
        );
        assert_eq!(
            session_kinds(&gateway),
            vec!["passed_tools_only", "text_only"]
        );
    }

    /// Assert that `err` says why a `--pr` review with read tools could not
    /// run, with each of `parts` and the way out without tools.
    fn assert_pr_tools_error(err: &anyhow::Error, parts: &[&str]) {
        let message = format!("{:#}", err);
        for part in parts.iter().chain(&["PR #392", "--tools none"]) {
            assert!(
                message.contains(part),
                "expected {:?} in the error, got:\n{}",
                part,
                message
            );
        }
    }

    // #400 (K5, K7): when the PR's head cannot be read, is not in the
    // repository of the working directory (or that repository cannot be
    // read), or its tree cannot be extracted, the review fails before the
    // diff is fetched and before any session is created. It never falls back
    // to the working directory or to a review without tools.
    #[tokio::test]
    async fn pr_review_with_read_tools_fails_before_any_session_when_the_commit_is_missing_or_extraction_fails()
     {
        type Make = fn() -> StubSources;
        let cases: Vec<(Make, Vec<&str>)> = vec![
            (
                || StubSources::matching().with_commit(CommitPresence::Missing),
                vec![
                    PR_HEAD,
                    "/tmp/pr-head",
                    "not in the repository",
                    "git fetch origin pull/392/head",
                ],
            ),
            (
                || {
                    StubSources::matching().with_commit(CommitPresence::Unavailable(
                        "fatal: not a git repository".into(),
                    ))
                },
                vec![PR_HEAD, "/tmp/pr-head", "fatal: not a git repository"],
            ),
            (
                || StubSources::matching().with_extract(Err("No space left on device".into())),
                vec![PR_HEAD, "No space left on device"],
            ),
            (
                || StubSources::with_pr_heads(vec![Err("`gh pr view` failed: no auth".into())]),
                vec!["no auth"],
            ),
        ];
        for (make, parts) in cases {
            for (config_tools, arg_tools) in
                [(None, Some(ReviewToolsArg::Read)), (Some("read"), None)]
            {
                let sources = make();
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
                assert_pr_tools_error(&err, &parts);
                assert!(
                    gateway.kinds.lock().unwrap().is_empty(),
                    "no session may be created: {:#}",
                    err
                );
                assert!(
                    !sources.calls().iter().any(|c| c.starts_with("pr_diff")),
                    "the diff is not fetched: {:?}",
                    sources.calls()
                );
                for (dest, _) in sources.extracted_to() {
                    assert!(!dest.exists(), "{} is left", dest.display());
                }
            }
        }
    }

    // `review.tools = none` — by default, or by `--tools none` over a config
    // that says `read` — only fetches the diff: it extracts no tree and
    // passes when the PR's head commit is not in the repository (#400).
    #[tokio::test]
    async fn pr_review_without_read_tools_runs_no_check() {
        for (config_tools, arg_tools) in [
            (None, None),
            (Some("read"), Some(ReviewToolsArg::None)),
            (None, Some(ReviewToolsArg::None)),
        ] {
            let sources = StubSources::matching()
                .with_commit(CommitPresence::Missing)
                .with_extract(Err("must not be called".into()));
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
            assert!(sources.extracted_to().is_empty());
            assert_eq!(session_kinds(&gateway), vec!["text_only", "text_only"]);
        }
    }

    // A `--diff` review with `--tools read` runs no commit check and extracts
    // no tree (there is no PR to compare with), and the override reaches the
    // review: the vote runs in a passed-tools-only session.
    #[tokio::test]
    async fn diff_review_with_tools_read_runs_no_check_and_votes_with_tools() {
        let diff_path = temp_diff("diff-tools-read");
        let sources = StubSources::with_pr_heads(vec![Err("must not be called".into())])
            .with_commit(CommitPresence::Unavailable("must not be called".into()))
            .with_extract(Err("must not be called".into()));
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
        assert_eq!(
            session_kinds(&gateway),
            vec!["passed_tools_only", "text_only"]
        );
    }

    // #400 (K3, K4): the temp dir the tree was extracted into is gone when
    // the review returns, however it ends: approved, rejected, quorum not
    // met, the interaction failed, the diff could not be fetched, the PR's
    // head moved, or the extraction failed halfway. It is created in the
    // system's temp dir, closed to other users.
    #[tokio::test]
    async fn temporary_tree_is_removed_whichever_way_the_review_ends() {
        let temp_dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        type Make = fn() -> StubSources;
        let cases: Vec<(&str, Vec<&str>, Make, std::result::Result<i32, &str>)> = vec![
            (
                "approved",
                vec!["gpt-5.3-codex"],
                StubSources::matching,
                Ok(EXIT_APPROVED),
            ),
            (
                "rejected",
                vec![REJECTS],
                StubSources::matching,
                Ok(EXIT_REJECTED),
            ),
            (
                "quorum not met",
                vec![UNAVAILABLE],
                StubSources::matching,
                Ok(EXIT_ERROR),
            ),
            (
                "interaction failed",
                vec![],
                StubSources::matching,
                Ok(EXIT_ERROR),
            ),
            (
                "diff failed",
                vec!["gpt-5.3-codex"],
                || StubSources::matching().with_diff_error("`gh pr diff 392` failed: HTTP 502"),
                Err("HTTP 502"),
            ),
            (
                "head moved",
                vec!["gpt-5.3-codex"],
                || StubSources::with_pr_heads(vec![Ok(PR_HEAD.into()), Ok(OTHER_HEAD.into())]),
                Err("moved while its diff was fetched"),
            ),
            (
                "extraction failed",
                vec!["gpt-5.3-codex"],
                || StubSources::matching().with_extract(Err("No space left on device".into())),
                Err("No space left on device"),
            ),
        ];
        for (name, models, make, expected) in cases {
            let sources = make();
            let mut config = review_config(Some("read"));
            config
                .config_set(
                    "models.review",
                    ConfigValue::StringList(models.iter().map(|m| m.to_string()).collect()),
                )
                .unwrap();
            let result = run_stubbed(
                pr_args(None),
                config,
                Arc::new(KindRecordingGateway::default()),
                Arc::new(LocalToolExecutor::new()),
                &sources,
            )
            .await;
            match (&result, expected) {
                (Ok(exit), Ok(want)) => assert_eq!(*exit, want, "{}", name),
                (Err(err), Err(part)) => {
                    assert!(format!("{:#}", err).contains(part), "{}: {:#}", name, err)
                }
                _ => panic!(
                    "{}: unexpected result {:?}",
                    name,
                    result.map_err(|e| format!("{:#}", e))
                ),
            }
            let extracted = sources.extracted_to();
            assert_eq!(extracted.len(), 1, "{}: {:?}", name, sources.calls());
            let (dest, mode) = &extracted[0];
            assert!(!dest.exists(), "{}: {} is left", name, dest.display());
            assert_eq!(dest.parent(), Some(temp_dir.as_path()), "{}", name);
            assert!(
                dest.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("copilot-quorum-pr392-"),
                "{}: {}",
                name,
                dest.display()
            );
            assert_eq!(mode & 0o077, 0, "{}: mode {:o}", name, mode);
        }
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
            let sources = StubSources::with_pr_heads(vec![Ok(PR_HEAD.into()), second]);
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
                    format!("find_commit /tmp/pr-head {}", PR_HEAD),
                    "work_tree /tmp/pr-head".to_string(),
                    format!("extract_tree /tmp/pr-head {}", PR_HEAD),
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

    // Every `git` call of the review runs without the variables that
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
        assert_eq!(
            args,
            vec![
                "--no-replace-objects",
                "-C",
                "/tmp/pr-head",
                "rev-parse",
                "HEAD"
            ]
        );
    }

    // ---- #400: the real git lookups and the extracted tree ----

    /// `git -C <dir> <args>` for the #400 tests, without the variables that
    /// point git at another repository (a git hook running the tests may set
    /// them); panics when git fails, and returns its stdout.
    fn test_git(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(dir).args(args);
        for var in GIT_REPO_LOCAL_ENV {
            command.env_remove(var);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Commit what is staged in the repository at `dir`, unsigned and
    /// without hooks whatever the user's git config says; returns the new
    /// commit.
    fn commit_staged(dir: &std::path::Path, message: &str) -> String {
        test_git(
            dir,
            &[
                "-c",
                "user.name=quorum-test",
                "-c",
                "user.email=quorum-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
        String::from_utf8(test_git(dir, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_string()
    }

    /// Stage everything in the repository at `dir` and commit it.
    fn test_commit(dir: &std::path::Path, message: &str) -> String {
        test_git(dir, &["add", "-A"]);
        commit_staged(dir, message)
    }

    /// A new git repository in a temp dir, removed when dropped.
    fn test_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        test_git(repo.path(), &["init", "-q"]);
        // The user's line-ending settings must not change (or stop) what the
        // tests commit.
        test_git(repo.path(), &["config", "core.autocrlf", "false"]);
        test_git(repo.path(), &["config", "core.safecrlf", "false"]);
        repo
    }

    /// Extract the tree of `commit` from the repository `dir` is in into a
    /// new temp dir, as the review does.
    async fn extract_for_test(dir: &std::path::Path, commit: &str) -> tempfile::TempDir {
        let dest = tempfile::tempdir().unwrap();
        extract_commit_tree(dir.to_str().unwrap(), commit, dest.path())
            .await
            .unwrap();
        dest
    }

    fn blob(repo: &std::path::Path, commit: &str, path: &str) -> Vec<u8> {
        test_git(repo, &["cat-file", "blob", &format!("{}:{}", commit, path)])
    }

    /// Every path under `root`, relative to it and sorted; a directory ends
    /// with `/`. Symbolic links are listed, not followed.
    fn tree_paths(root: &std::path::Path) -> Vec<String> {
        fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                    out.push(format!("{}/", rel));
                    walk(root, &path, out);
                } else {
                    out.push(rel);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    fn mode_of(path: &std::path::Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
    }

    fn sorted(paths: &[&str]) -> Vec<String> {
        let mut paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        paths.sort();
        paths
    }

    // K1: the extracted tree has every file the commit tracks, with the
    // blob's bytes — a path `git archive` leaves out (`export-ignore`)
    // included — keeps the executable bit and symbolic links, leaves a
    // submodule empty, and has no `.git`, no uncommitted change and no
    // untracked or ignored file.
    #[tokio::test]
    async fn extracted_tree_has_every_tracked_file_and_nothing_else() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::create_dir_all(r.join("src/nested")).unwrap();
        std::fs::write(r.join("README.md"), "committed readme\n").unwrap();
        std::fs::write(r.join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
        std::fs::write(r.join("src/nested/deep.txt"), "deep\n").unwrap();
        std::fs::write(r.join("left-out.export"), "left out by git archive\n").unwrap();
        std::fs::write(r.join(".gitattributes"), "*.export export-ignore\n").unwrap();
        std::fs::write(r.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(r.join("run.sh"), "#!/bin/sh\necho run\n").unwrap();
        std::fs::set_permissions(r.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("src/lib.rs", r.join("lib-link")).unwrap();
        test_git(r, &["add", "-A"]);
        // A submodule entry (a gitlink), without the submodule's repository.
        test_git(
            r,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},vendor/sub", OTHER_HEAD),
            ],
        );
        let commit = commit_staged(r, "tracked files");
        // After the commit: an uncommitted change, an untracked file and an
        // ignored one.
        std::fs::write(r.join("README.md"), "uncommitted change\n").unwrap();
        std::fs::write(r.join("untracked.txt"), "untracked\n").unwrap();
        std::fs::write(r.join("build.log"), "ignored\n").unwrap();

        let dest = extract_for_test(r, &commit).await;
        let d = dest.path();
        assert_eq!(
            tree_paths(d),
            sorted(&[
                ".gitattributes",
                ".gitignore",
                "README.md",
                "left-out.export",
                "lib-link",
                "run.sh",
                "src/",
                "src/lib.rs",
                "src/nested/",
                "src/nested/deep.txt",
                "vendor/",
                "vendor/sub/",
            ])
        );
        for path in [
            ".gitattributes",
            ".gitignore",
            "README.md",
            "left-out.export",
            "run.sh",
            "src/lib.rs",
            "src/nested/deep.txt",
        ] {
            assert_eq!(
                std::fs::read(d.join(path)).unwrap(),
                blob(r, &commit, path),
                "{}",
                path
            );
        }
        assert_eq!(
            std::fs::read(d.join("README.md")).unwrap(),
            b"committed readme\n"
        );
        assert_ne!(
            mode_of(&d.join("run.sh")) & 0o100,
            0,
            "run.sh lost its executable bit"
        );
        assert_eq!(mode_of(&d.join("README.md")) & 0o111, 0);
        assert!(
            std::fs::symlink_metadata(d.join("lib-link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(d.join("lib-link")).unwrap(),
            std::path::PathBuf::from("src/lib.rs")
        );
        // The attribute is live: `git archive` leaves the path out.
        let archive = test_git(r, &["archive", "--format=tar", &commit]);
        let archive = String::from_utf8_lossy(&archive);
        assert!(archive.contains("README.md"));
        assert!(!archive.contains("left-out.export"));
    }

    // K2: extracting a commit (here not HEAD) changes nothing in the
    // repository: HEAD, `git status`, the index, the refs and the config stay
    // as they were.
    #[tokio::test]
    async fn extraction_leaves_the_repository_unchanged() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::write(r.join("a.txt"), "first\n").unwrap();
        let first = test_commit(r, "first");
        std::fs::write(r.join("a.txt"), "second\n").unwrap();
        test_commit(r, "second");
        std::fs::write(r.join("a.txt"), "uncommitted\n").unwrap();
        std::fs::write(r.join("new.txt"), "untracked\n").unwrap();
        let state = || {
            (
                test_git(r, &["rev-parse", "HEAD"]),
                test_git(
                    r,
                    &["--no-optional-locks", "status", "--porcelain", "--ignored"],
                ),
                std::fs::read(r.join(".git/index")).unwrap(),
                test_git(r, &["for-each-ref"]),
                std::fs::read(r.join(".git/config")).unwrap(),
            )
        };
        let before = state();
        assert!(!before.1.is_empty(), "the work tree should have changes");

        let dest = extract_for_test(r, &first).await;
        assert_eq!(
            std::fs::read(dest.path().join("a.txt")).unwrap(),
            b"first\n"
        );
        assert_eq!(state(), before);
    }

    // K1: with line-ending conversion and filters configured (`text
    // eol=crlf`, `core.autocrlf`, a smudge filter, and Git LFS's), the
    // extracted files still have the blob's bytes, an LFS file stays its
    // pointer, and no filter program runs.
    #[tokio::test]
    async fn extraction_writes_blobs_without_conversion_or_filters() {
        let repo = test_repo();
        let r = repo.path();
        let outside = tempfile::tempdir().unwrap();
        let marker = outside.path().join("smudge-ran");
        std::fs::write(
            r.join(".gitattributes"),
            "*.txt text eol=crlf\n*.dat filter=marker\n*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(r.join("text.txt"), "line one\nline two\n").unwrap();
        std::fs::write(r.join("data.dat"), "raw data\n").unwrap();
        let pointer = "version https://git-lfs.github.com/spec/v1\n\
                       oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
                       size 12345\n";
        std::fs::write(r.join("asset.bin"), pointer).unwrap();
        let commit = test_commit(r, "attributes");
        // Configured after the commit, so only a checkout-like read could run
        // them.
        let smudge = format!("touch '{}'; cat", marker.display());
        for (key, value) in [
            ("core.autocrlf", "true"),
            ("filter.marker.smudge", smudge.as_str()),
            ("filter.marker.required", "true"),
            ("filter.lfs.smudge", smudge.as_str()),
            ("filter.lfs.required", "true"),
        ] {
            test_git(r, &["config", key, value]);
        }

        let dest = extract_for_test(r, &commit).await;
        for path in [".gitattributes", "text.txt", "data.dat", "asset.bin"] {
            assert_eq!(
                std::fs::read(dest.path().join(path)).unwrap(),
                blob(r, &commit, path),
                "{}",
                path
            );
        }
        assert_eq!(
            std::fs::read(dest.path().join("text.txt")).unwrap(),
            b"line one\nline two\n"
        );
        assert_eq!(
            std::fs::read_to_string(dest.path().join("asset.bin")).unwrap(),
            pointer
        );
        assert!(
            !marker.exists(),
            "a filter program ran during the extraction"
        );

        // The setup is live: git's own filtered read converts the line
        // endings and runs the smudge filter.
        assert_eq!(
            test_git(
                r,
                &["cat-file", "--filters", &format!("{}:text.txt", commit)]
            ),
            b"line one\r\nline two\r\n"
        );
        test_git(
            r,
            &["cat-file", "--filters", &format!("{}:data.dat", commit)],
        );
        assert!(marker.exists());
    }

    // K2: the tree is extracted from any directory of the repository — a
    // subdirectory (the whole tree, not only that subdirectory), the `.git`
    // directory and a bare repository, which have no work tree.
    #[tokio::test]
    async fn extraction_reads_the_whole_tree_from_any_directory_of_the_repository() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::create_dir_all(r.join("sub")).unwrap();
        std::fs::write(r.join("root.txt"), "root\n").unwrap();
        std::fs::write(r.join("sub/inner.txt"), "inner\n").unwrap();
        let commit = test_commit(r, "two files");
        let bare = tempfile::tempdir().unwrap();
        let bare_repo = bare.path().join("repo.git");
        test_git(
            bare.path(),
            &[
                "clone",
                "-q",
                "--bare",
                r.to_str().unwrap(),
                bare_repo.to_str().unwrap(),
            ],
        );
        for dir in [r.join("sub"), r.join(".git"), bare_repo] {
            let dest = extract_for_test(&dir, &commit).await;
            assert_eq!(
                tree_paths(dest.path()),
                sorted(&["root.txt", "sub/", "sub/inner.txt"]),
                "{}",
                dir.display()
            );
        }
    }

    // A path git would not check out (outside the tree, or into `.git`)
    // stops the extraction.
    #[test]
    fn tree_paths_git_would_not_check_out_are_refused() {
        for good in [
            "src/lib.rs",
            ".gitignore",
            ".github/workflows/ci.yml",
            "a/.gitx",
        ] {
            assert_eq!(
                checked_tree_path(good.as_bytes()),
                Ok(std::path::PathBuf::from(good))
            );
        }
        for bad in [
            "",
            "/abs",
            "a//b",
            "a/",
            ".",
            "..",
            "a/../b",
            "./a",
            ".git",
            ".git/config",
            "a/.GIT/x",
            "a/.Git",
        ] {
            assert!(checked_tree_path(bad.as_bytes()).is_err(), "{:?}", bad);
        }
    }

    // K3: the tree goes under the system's temp dir, resolved to an absolute
    // path, and never inside the working directory — also when TMPDIR is
    // relative and the current directory is the working directory.
    #[test]
    fn snapshot_parent_is_absolute_and_outside_the_working_directory() {
        let temp = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let work_dir = work.path().to_str().unwrap();
        let canonical_temp = std::fs::canonicalize(temp.path()).unwrap();
        assert_eq!(
            snapshot_parent(temp.path(), work_dir, None),
            Ok(canonical_temp.clone())
        );
        // A temp dir inside the working directory (or the directory itself)
        // is refused.
        let inner = work.path().join("tmp");
        std::fs::create_dir(&inner).unwrap();
        let err = snapshot_parent(&inner, work_dir, None).unwrap_err();
        assert!(err.contains("TMPDIR"), "{}", err);
        assert!(snapshot_parent(work.path(), work_dir, None).is_err());
        // A relative temp dir is resolved against the current directory:
        // with the current directory as the working directory, it is inside.
        let cwd = std::env::current_dir().unwrap();
        assert!(snapshot_parent(std::path::Path::new("."), cwd.to_str().unwrap(), None).is_err());
        let parent = snapshot_parent(std::path::Path::new("."), work_dir, None).unwrap();
        assert!(parent.is_absolute(), "{}", parent.display());
        // A working directory that does not exist contains nothing.
        assert_eq!(
            snapshot_parent(temp.path(), "/nonexistent-400/pr-head", None),
            Ok(canonical_temp)
        );
    }

    // K2, K7: `find_commit` finds a commit from any directory of its
    // repository — the root, a subdirectory, and the `.git` directory, which
    // has no work tree — and tells a missing commit from a directory that is
    // not in a repository and from a value that is not a commit ID.
    #[tokio::test]
    async fn find_commit_reads_the_repository_of_the_directory() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::create_dir_all(r.join("sub")).unwrap();
        std::fs::write(r.join("sub/a.txt"), "a\n").unwrap();
        let commit = test_commit(r, "a");
        for dir in [r.to_path_buf(), r.join("sub"), r.join(".git")] {
            let dir = dir.to_str().unwrap();
            assert_eq!(
                find_commit(dir, &commit).await,
                CommitPresence::Present(commit.clone()),
                "{}",
                dir
            );
        }
        assert_eq!(
            find_commit(r.to_str().unwrap(), OTHER_HEAD).await,
            CommitPresence::Missing
        );
        let plain = tempfile::tempdir().unwrap();
        let not_a_repo = find_commit(plain.path().to_str().unwrap(), &commit).await;
        assert!(
            matches!(not_a_repo, CommitPresence::Unavailable(_)),
            "{:?}",
            not_a_repo
        );
        for not_an_id in ["HEAD", "--output=x", "abc"] {
            let result = find_commit(r.to_str().unwrap(), not_an_id).await;
            assert!(
                matches!(result, CommitPresence::Unavailable(_)),
                "{}: {:?}",
                not_an_id,
                result
            );
        }
    }

    // A symbolic link in the extracted tree that points outside it is not
    // followed by `read_file`, `glob_search` or `grep_search`, while a file
    // inside the tree is read.
    #[tokio::test]
    async fn read_tools_do_not_follow_links_out_of_the_extracted_tree() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "TOKEN-400-OUTSIDE\n").unwrap();
        let repo = test_repo();
        let r = repo.path();
        std::fs::write(r.join("inside.txt"), "TOKEN-400-INSIDE\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), r.join("outside-dir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), r.join("outside-file"))
            .unwrap();
        let commit = test_commit(r, "links out of the tree");
        let dest = extract_for_test(r, &commit).await;
        for link in ["outside-dir", "outside-file"] {
            assert!(
                std::fs::symlink_metadata(dest.path().join(link))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{}",
                link
            );
        }

        let tools = LocalToolExecutor::new().with_working_dir(dest.path().to_str().unwrap());
        let read = |path: &str| quorum_domain::ToolCall::new("read_file").with_arg("path", path);
        let inside = tools.execute(&read("inside.txt")).await;
        assert!(
            inside.output().unwrap_or("").contains("TOKEN-400-INSIDE"),
            "{:?}",
            inside
        );
        for path in ["outside-file", "outside-dir/secret.txt"] {
            let result = format!("{:?}", tools.execute(&read(path)).await);
            assert!(
                !result.contains("TOKEN-400-OUTSIDE"),
                "read_file {}: {}",
                path,
                result
            );
        }
        let glob = format!(
            "{:?}",
            tools
                .execute(&quorum_domain::ToolCall::new("glob_search").with_arg("pattern", "**/*"))
                .await
        );
        assert!(glob.contains("inside.txt"), "{}", glob);
        assert!(!glob.contains("secret.txt"), "{}", glob);
        let grep = format!(
            "{:?}",
            tools
                .execute(
                    &quorum_domain::ToolCall::new("grep_search")
                        .with_arg("pattern", "TOKEN-400")
                        .with_arg("path", ".")
                )
                .await
        );
        assert!(grep.contains("TOKEN-400-INSIDE"), "{}", grep);
        assert!(!grep.contains("TOKEN-400-OUTSIDE"), "{}", grep);
    }

    /// A change a test makes to the working directory.
    type BeforeRead = Arc<dyn Fn() + Send + Sync>;

    /// A vote session that calls `read_file` on `path` once, keeps what the
    /// tool returned, and then approves. Before the call it runs
    /// `before_read`, which can change the working directory the way another
    /// process switching its checkout would (#400).
    struct ReadingSession {
        model: Model,
        path: String,
        before_read: Option<BeforeRead>,
        outputs: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl LlmSession for ReadingSession {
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
            if let Some(before_read) = &self.before_read {
                before_read();
            }
            Ok(quorum_domain::LlmResponse {
                content: vec![quorum_domain::ContentBlock::ToolUse {
                    id: "read-400".to_string(),
                    name: "read_file".to_string(),
                    input: std::collections::HashMap::from([(
                        "path".to_string(),
                        serde_json::json!(self.path),
                    )]),
                }],
                stop_reason: Some(quorum_domain::StopReason::ToolUse),
                model: None,
            })
        }

        async fn send_tool_results(
            &self,
            results: &[quorum_application::ports::llm_gateway::ToolResultMessage],
        ) -> Result<quorum_domain::LlmResponse, GatewayError> {
            self.outputs
                .lock()
                .unwrap()
                .extend(results.iter().map(|r| r.output.clone()));
            Ok(quorum_domain::LlmResponse {
                content: vec![quorum_domain::ContentBlock::Text(
                    "Looks safe.\n\nVERDICT: APPROVE".to_string(),
                )],
                stop_reason: Some(quorum_domain::StopReason::EndTurn),
                model: None,
            })
        }
    }

    /// Every passed-tools-only session is a [`ReadingSession`]; the other
    /// sessions answer like [`ScriptedGateway`]'s.
    struct ReadingGateway {
        path: String,
        before_read: Option<BeforeRead>,
        outputs: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl LlmGateway for ReadingGateway {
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
            Ok(Box::new(ReadingSession {
                model: model.clone(),
                path: self.path.clone(),
                before_read: self.before_read.clone(),
                outputs: self.outputs.clone(),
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

    /// Run `review --pr 392 --tools read` with `working_dir` as `-w` (the
    /// tool executor `main` would build for it included), the real git
    /// lookups on it, the PR's head at `pr_head`, and a vote that reads
    /// `read_path`. Returns the result, what `read_file` returned, and the
    /// stub.
    async fn run_pr_review_reading(
        working_dir: &std::path::Path,
        pr_head: &str,
        read_path: &str,
        before_read: Option<BeforeRead>,
    ) -> (Result<i32>, Vec<String>, StubSources) {
        let sources = StubSources::real_git(pr_head);
        let outputs = Arc::new(Mutex::new(Vec::new()));
        let gateway = Arc::new(ReadingGateway {
            path: read_path.to_string(),
            before_read,
            outputs: outputs.clone(),
        });
        let working_dir = working_dir.to_str().unwrap().to_string();
        let mut config = review_config(Some("read"));
        config.execution_mut().working_dir = Some(working_dir.clone());
        let result = run_stubbed(
            pr_args(None),
            config,
            gateway,
            tools_at(&working_dir),
            &sources,
        )
        .await;
        let outputs = outputs.lock().unwrap().clone();
        (result, outputs, sources)
    }

    /// Assert that every temp dir the tree was extracted into is gone.
    fn assert_trees_removed(sources: &StubSources) {
        for (dest, _) in sources.extracted_to() {
            assert!(!dest.exists(), "{} is left", dest.display());
        }
    }

    // #400 (the race of the issue): the read tools read the tree extracted
    // from the PR's head commit, so a change to the working directory during
    // the review — here, right before the vote's `read_file` — does not reach
    // them.
    #[tokio::test]
    async fn pr_review_tools_read_the_extracted_tree_not_the_working_directory() {
        let repo = test_repo();
        let r = repo.path().to_path_buf();
        std::fs::write(r.join("a.txt"), "COMMITTED-400\n").unwrap();
        let commit = test_commit(&r, "a");
        let moved = r.join("a.txt");
        let before_read: BeforeRead =
            Arc::new(move || std::fs::write(&moved, "MOVED-400\n").unwrap());

        let (result, outputs, sources) =
            run_pr_review_reading(&r, &commit, "a.txt", Some(before_read)).await;
        assert_eq!(result.unwrap(), EXIT_APPROVED);
        assert_eq!(
            std::fs::read_to_string(r.join("a.txt")).unwrap(),
            "MOVED-400\n"
        );
        assert_eq!(outputs.len(), 1, "{:?}", outputs);
        assert!(outputs[0].contains("COMMITTED-400"), "{}", outputs[0]);
        assert!(!outputs[0].contains("MOVED-400"), "{}", outputs[0]);
        assert_eq!(sources.extracted_to().len(), 1);
        assert_trees_removed(&sources);
    }

    // D2 (#400): the working directory's HEAD no longer has to be the PR's
    // head commit; the commit only has to be in its repository.
    #[tokio::test]
    async fn pr_review_with_read_tools_runs_when_head_differs_from_the_pr_head() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::write(r.join("a.txt"), "PR-HEAD-400\n").unwrap();
        let pr_head = test_commit(r, "the PR's head");
        std::fs::write(r.join("a.txt"), "LATER-400\n").unwrap();
        test_commit(r, "a later commit, checked out");

        let (result, outputs, sources) = run_pr_review_reading(r, &pr_head, "a.txt", None).await;
        assert_eq!(result.unwrap(), EXIT_APPROVED);
        assert_eq!(outputs.len(), 1, "{:?}", outputs);
        assert!(outputs[0].contains("PR-HEAD-400"), "{}", outputs[0]);
        assert!(!outputs[0].contains("LATER-400"), "{}", outputs[0]);
        assert_trees_removed(&sources);
    }

    // #400: `-w` no longer has to be the root of its work tree: the extracted
    // tree's root is the repository's root, where the diff's paths start.
    #[tokio::test]
    async fn pr_review_with_read_tools_runs_from_a_subdirectory_of_the_repository() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::create_dir_all(r.join("sub")).unwrap();
        std::fs::write(r.join("root.txt"), "ROOT-400\n").unwrap();
        std::fs::write(r.join("sub/inner.txt"), "inner\n").unwrap();
        let commit = test_commit(r, "two files");

        let (result, outputs, sources) =
            run_pr_review_reading(&r.join("sub"), &commit, "root.txt", None).await;
        assert_eq!(result.unwrap(), EXIT_APPROVED);
        assert_eq!(outputs.len(), 1, "{:?}", outputs);
        assert!(outputs[0].contains("ROOT-400"), "{}", outputs[0]);
        assert_trees_removed(&sources);
    }

    // K7 (#400): a PR head commit that is not in the repository of `-w`
    // stops the review before the diff is fetched, with the command that
    // fetches it; the review does not fetch it itself.
    #[tokio::test]
    async fn pr_review_with_read_tools_fails_when_the_pr_head_is_not_in_the_repository() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::write(r.join("a.txt"), "a\n").unwrap();
        test_commit(r, "a");

        let (result, outputs, sources) = run_pr_review_reading(r, OTHER_HEAD, "a.txt", None).await;
        let err = result.unwrap_err();
        assert_pr_tools_error(&err, &[OTHER_HEAD, "git fetch origin pull/392/head"]);
        assert!(outputs.is_empty(), "{:?}", outputs);
        assert_eq!(
            sources.calls(),
            vec![
                "pr_head_commit 392".to_string(),
                format!("find_commit {} {}", r.display(), OTHER_HEAD),
            ]
        );
        assert!(sources.extracted_to().is_empty());
    }

    // ---- #409: the review of PR #409 ----

    const BLOB_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BLOB_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn test_entry(kind: TreeEntryKind, object: &str, path: &str) -> TreeEntry {
        TreeEntry {
            kind,
            object: object.to_string(),
            path: std::path::PathBuf::from(path),
        }
    }

    /// The answer of `git cat-file --batch` for a blob with `content`.
    fn cat_file_answer(object: &str, content: &[u8]) -> Vec<u8> {
        let mut answer = format!("{} blob {}\n", object, content.len()).into_bytes();
        answer.extend_from_slice(content);
        answer.push(b'\n');
        answer
    }

    // #409 (T1): every directory is made before the first symbolic link, and
    // making a link makes no directory. On a file system that ignores letter
    // case, a link `A` to a directory outside the tree and a link
    // `a/payload` pass the check of paths under a link, and making `a/`
    // after `A` would go through `A` and put `payload` outside the tree.
    // Linux tells the cases apart, so the same name `A` stands for both here,
    // and the write stage is called without that check, which refuses them.
    #[tokio::test]
    async fn no_directory_is_made_through_a_link_so_nothing_is_written_outside_the_tree() {
        use std::os::unix::ffi::OsStrExt;
        let dest = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let entries = vec![
            test_entry(TreeEntryKind::Symlink, BLOB_A, "A"),
            test_entry(TreeEntryKind::Symlink, BLOB_B, "A/payload"),
        ];
        let mut answers = cat_file_answer(BLOB_A, outside.path().as_os_str().as_bytes());
        answers.extend(cat_file_answer(BLOB_B, b"anything"));
        let mut reader = std::io::Cursor::new(answers);
        let blobs: Vec<&TreeEntry> = entries.iter().collect();
        let written = async {
            create_tree_dirs(dest.path(), &entries).await?;
            read_blobs(&mut reader, dest.path(), &blobs).await
        }
        .await;
        assert!(written.is_err(), "the write stage succeeded");
        let outside_paths = tree_paths(outside.path());
        assert!(
            outside_paths.is_empty(),
            "written outside the tree: {:?}",
            outside_paths
        );
    }

    // #409 (T2): the extraction reads the commit's own blobs, not what a
    // replace ref of the repository (`git replace`) puts in their place.
    #[tokio::test]
    async fn extraction_does_not_apply_a_replace_ref_of_a_blob() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::write(r.join("a.txt"), "original\n").unwrap();
        std::fs::write(r.join("b.txt"), "replacement\n").unwrap();
        let commit = test_commit(r, "a and b");
        let object = |path: &str| {
            String::from_utf8(test_git(r, &["rev-parse", &format!("{}:{}", commit, path)]))
                .unwrap()
                .trim()
                .to_string()
        };
        let (a, b) = (object("a.txt"), object("b.txt"));
        test_git(r, &["replace", &a, &b]);
        // git itself applies the replace ref.
        assert_eq!(test_git(r, &["cat-file", "blob", &a]), b"replacement\n");

        let dest = extract_for_test(r, &commit).await;
        assert_eq!(
            std::fs::read(dest.path().join("a.txt")).unwrap(),
            b"original\n"
        );
    }

    // #409 (T2): the extraction reads the commit's own tree, not the tree of
    // the commit a replace ref puts in its place.
    #[tokio::test]
    async fn extraction_does_not_apply_a_replace_ref_of_a_commit() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::write(r.join("b.txt"), "b\n").unwrap();
        let other = test_commit(r, "b");
        std::fs::remove_file(r.join("b.txt")).unwrap();
        std::fs::write(r.join("a.txt"), "a\n").unwrap();
        let commit = test_commit(r, "a instead of b");
        test_git(r, &["replace", &commit, &other]);
        // git itself applies the replace ref.
        assert_eq!(
            test_git(r, &["ls-tree", "-r", "--name-only", &commit]),
            b"b.txt\n"
        );

        let dest = extract_for_test(r, &commit).await;
        assert_eq!(tree_paths(dest.path()), sorted(&["a.txt"]));
    }

    // #409 (T3): a symbolic link whose blob is over SYMLINK_TARGET_LIMIT
    // fails before its bytes are read, so the blob never goes into memory.
    #[tokio::test]
    async fn a_symbolic_link_over_the_limit_fails_before_its_blob_is_read() {
        let dest = tempfile::tempdir().unwrap();
        let entry = test_entry(TreeEntryKind::Symlink, BLOB_A, "link");
        let size = SYMLINK_TARGET_LIMIT + 1;
        let header = format!("{} blob {}\n", BLOB_A, size);
        let answer = cat_file_answer(BLOB_A, &vec![b'x'; size as usize]);
        let mut reader = std::io::Cursor::new(answer);
        let err = read_blobs(&mut reader, dest.path(), &[&entry])
            .await
            .unwrap_err();
        for part in ["link", &size.to_string(), &SYMLINK_TARGET_LIMIT.to_string()] {
            assert!(err.contains(part), "expected {:?} in: {}", part, err);
        }
        assert_eq!(
            reader.position(),
            header.len() as u64,
            "the blob was read: {}",
            err
        );
        assert!(std::fs::symlink_metadata(dest.path().join("link")).is_err());
    }

    // #409 (T4): the stderr of `git cat-file --batch` is read while its
    // stdout is, so a git that writes more to stderr than a pipe holds
    // (e.g. with an inherited GIT_TRACE_PACK_ACCESS) does not stop the
    // extraction. A shell stands in for git.
    #[tokio::test]
    async fn cat_file_stderr_over_a_pipe_does_not_stop_the_extraction() {
        let dest = tempfile::tempdir().unwrap();
        let entry = test_entry(TreeEntryKind::File, BLOB_A, "a.txt");
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(format!(
            "head -c 204800 /dev/zero >&2; printf '%s blob 3\\nabc\\n' {}",
            BLOB_A
        ));
        let written = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_cat_file(command, dest.path(), &[&entry]),
        )
        .await
        .expect("the extraction stopped while the child wrote to stderr");
        assert_eq!(written, Ok(()));
        assert_eq!(std::fs::read(dest.path().join("a.txt")).unwrap(), b"abc");
    }

    // #409 (T4): when an answer cannot be read, the child is stopped before
    // it is waited for, so a child that keeps running does not stop the
    // extraction either.
    #[tokio::test]
    async fn a_failed_read_stops_the_cat_file_child_before_waiting_for_it() {
        let dest = tempfile::tempdir().unwrap();
        let entry = test_entry(TreeEntryKind::File, BLOB_A, "a.txt");
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(format!("printf '%s missing\\n' {}; exec sleep 600", BLOB_A));
        let written = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_cat_file(command, dest.path(), &[&entry]),
        )
        .await
        .expect("the extraction waited for a child that kept running");
        let err = written.unwrap_err();
        assert!(err.contains("missing"), "{}", err);
        assert!(!dest.path().join("a.txt").exists());
    }

    // #409 (T9): the temp dir is refused inside the work tree the working
    // directory is in, not only inside the working directory: with `-w` a
    // subdirectory, the root of the work tree and another subdirectory are
    // refused. With `-w` the `.git` directory, which has no work tree, only
    // `-w` counts, and a temp dir outside the repository is used.
    #[tokio::test]
    async fn snapshot_parent_refuses_the_work_tree_of_the_working_directory() {
        let repo = test_repo();
        let r = repo.path();
        std::fs::create_dir(r.join("src")).unwrap();
        std::fs::create_dir(r.join("other")).unwrap();
        std::fs::write(r.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(r.join("other/b.rs"), "fn b() {}\n").unwrap();
        test_commit(r, "a and b");

        let src = r.join("src");
        let src = src.to_str().unwrap();
        let root = match work_tree(src).await {
            WorkTree::Root(root) => root,
            other => panic!("{} is in a work tree: {:?}", src, other),
        };
        for temp in [r.to_path_buf(), r.join("other")] {
            let err = snapshot_parent(&temp, src, Some(&root)).unwrap_err();
            assert!(err.contains("work tree"), "{}: {}", temp.display(), err);
            assert!(err.contains("TMPDIR"), "{}: {}", temp.display(), err);
        }

        let git_dir = r.join(".git");
        let git_dir = git_dir.to_str().unwrap();
        assert_eq!(work_tree(git_dir).await, WorkTree::None);
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(
            snapshot_parent(outside.path(), git_dir, None),
            Ok(std::fs::canonicalize(outside.path()).unwrap())
        );
    }

    // #409 (T9, K5): when the work tree of the working directory cannot be
    // read, or the temp dir is inside it, the review fails before the tree
    // is extracted, before the diff is fetched and before any session is
    // created.
    #[tokio::test]
    async fn pr_review_with_read_tools_fails_before_any_session_when_the_work_tree_is_unreadable_or_holds_the_temp_dir()
     {
        let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let cases = [
            (
                WorkTree::Unavailable("fatal: cannot read the work tree".into()),
                vec!["/tmp/pr-head", "fatal: cannot read the work tree"],
            ),
            (WorkTree::Root(temp.clone()), vec!["work tree", "TMPDIR"]),
        ];
        for (answer, parts) in cases {
            let sources = StubSources::matching().with_work_tree(answer.clone());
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
            assert_pr_tools_error(&err, &parts);
            assert!(
                gateway.kinds.lock().unwrap().is_empty(),
                "{:?}: no session may be created: {:#}",
                answer,
                err
            );
            assert_eq!(
                sources.calls(),
                vec![
                    "pr_head_commit 392".to_string(),
                    format!("find_commit /tmp/pr-head {}", PR_HEAD),
                    "work_tree /tmp/pr-head".to_string(),
                ],
                "{:?}",
                answer
            );
        }
    }
}
