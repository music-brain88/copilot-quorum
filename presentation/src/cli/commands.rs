//! CLI command definitions

use clap::{Parser, Subcommand, ValueEnum};
use quorum_domain::OutputFormat;
use quorum_domain::quorum::ReviewTools;
use std::path::PathBuf;

/// Subcommands (#300 `review` / #302 `rpc`, RFC Discussion #304 D4).
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Headless multi-model Quorum review of a PR or diff (#300)
    Review(ReviewArgs),
    /// Built-in JSON-RPC client for the Remote Control API socket (`--listen`) (#302)
    Rpc(RpcArgs),
}

/// Output format for the `review` subcommand.
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum ReviewOutputFormat {
    /// The moderator's synthesized review, as Markdown (default)
    #[default]
    Synthesis,
    /// Structured `quorum_result` JSON (votes + synthesis + target)
    Json,
}

/// Tools the voting models of `review` may use (`--tools`, overrides
/// `review.tools`, #388).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReviewToolsArg {
    /// No tools: each vote sees only the diff and the PR title
    None,
    /// The read-only tools marked for review votes (by default read_file,
    /// glob_search and grep_search): on the PR's head commit with --pr, on
    /// the working directory (-w) otherwise
    Read,
}

impl From<ReviewToolsArg> for ReviewTools {
    fn from(arg: ReviewToolsArg) -> Self {
        match arg {
            ReviewToolsArg::None => ReviewTools::None,
            ReviewToolsArg::Read => ReviewTools::Read,
        }
    }
}

/// Arguments for `copilot-quorum review`.
#[derive(clap::Args, Debug)]
pub struct ReviewArgs {
    /// PR number to review (diff + title fetched via `gh pr diff`/`gh pr view`)
    #[arg(long, value_name = "NUMBER", conflicts_with = "diff")]
    pub pr: Option<u64>,

    /// Path to a diff/patch file to review (omit both --pr and --diff to read
    /// the diff from stdin, e.g. `git diff main...feature | copilot-quorum review`)
    #[arg(long, value_name = "PATH")]
    pub diff: Option<PathBuf>,

    /// Review focus / instruction for the models (e.g. "concurrency safety")
    #[arg(long, value_name = "TEXT")]
    pub focus: Option<String>,

    /// Output format
    #[arg(long, value_enum, default_value = "synthesis")]
    pub output: ReviewOutputFormat,

    /// Tools the voting models may use; overrides `review.tools`. With
    /// `read` and `--pr`, the PR's head commit must be in the repository of
    /// the working directory (-w); its tree is extracted to a temporary
    /// directory and the tools read that tree
    #[arg(long, value_enum, value_name = "TOOLS")]
    pub tools: Option<ReviewToolsArg>,

    /// Tool turn limit of each vote with `--tools read` (at least 1);
    /// overrides `review.max_tool_turns`
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub max_tool_turns: Option<usize>,

    /// Seconds to wait for the votes (at least 1); a vote that has not
    /// answered by then is recorded as timed_out and not counted. Overrides
    /// `review.vote_timeout_secs`
    #[arg(
        long,
        value_name = "SECS",
        value_parser = clap::builder::RangedU64ValueParser::<u64>::new().range(1..)
    )]
    pub vote_timeout: Option<u64>,

    /// Seconds to wait for the moderator (at least 1); without a synthesis
    /// by then, the result has the votes and the tally only. Overrides
    /// `review.synthesis_timeout_secs`
    #[arg(
        long,
        value_name = "SECS",
        value_parser = clap::builder::RangedU64ValueParser::<u64>::new().range(1..)
    )]
    pub synthesis_timeout: Option<u64>,
}

/// Arguments for `copilot-quorum rpc` — talks the same wire protocol as
/// `scripts/tui-rpc.py` (LSP-style `Content-Length` framing + JSON-RPC 2.0)
/// to a running `--listen` (or `--headless --listen`) instance.
#[derive(Parser, Debug)]
pub struct RpcArgs {
    /// Unix socket path opened by a running `--listen` instance
    #[arg(long, value_name = "PATH")]
    pub socket: PathBuf,

    /// RPC method name (run `rpc.discover` with no params for the full list)
    pub method: String,

    /// JSON params object (default: `{}`)
    pub params: Option<String>,
}

/// CLI-specific output format (newtype for clap ValueEnum)
///
/// This wrapper exists because Rust's orphan rules prevent implementing
/// an external trait (ValueEnum) for an external type (domain::OutputFormat).
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliOutputFormat {
    /// Full formatted output with all phases
    Full,
    /// Only the final synthesis
    Synthesis,
    /// JSON output
    Json,
}

impl From<CliOutputFormat> for OutputFormat {
    fn from(format: CliOutputFormat) -> Self {
        match format {
            CliOutputFormat::Full => OutputFormat::Full,
            CliOutputFormat::Synthesis => OutputFormat::Synthesis,
            CliOutputFormat::Json => OutputFormat::Json,
        }
    }
}

/// CLI arguments for copilot-quorum
#[derive(Parser, Debug)]
#[command(name = "copilot-quorum")]
#[command(author, version, about = "AI Agent with Quorum-based safety reviews")]
#[command(long_about = r#"
Copilot Quorum is an AI Agent that executes tasks with quorum-based safety reviews.

By default, it starts in Solo mode (single model, quick execution).
Use --ensemble for multi-model Ensemble mode.

MODES:
  Solo (default)     Single model driven, quick execution
                     Use /discuss for ad-hoc multi-model consultation
  Ensemble           Multi-model driven, for complex decisions
                     All queries go through Quorum Discussion

The agent will:
1. Gather context about your project
2. Create a plan (reviewed by quorum)
3. Execute tasks (high-risk operations reviewed by quorum)

Use /discuss in the REPL to consult multiple models on a question.

Configuration is done via Lua:
  ~/.config/copilot-quorum/init.lua        Main config file
  ~/.config/copilot-quorum/plugins/*.lua   Plugin scripts (alphabetical)

Example:
  copilot-quorum                           # Start Solo mode REPL (default)
  copilot-quorum --ensemble                # Start Ensemble mode REPL
  copilot-quorum "Fix the bug in login.rs" # Run single task (Solo)
  copilot-quorum --ensemble "Design the auth system"  # Multi-model discussion
  copilot-quorum --no-quorum "Show README" # Skip quorum review (faster)
  copilot-quorum -m claude-haiku-4.5 "Add tests"  # Use specific model
  copilot-quorum review --pr 123           # Headless multi-model PR review (#300)
  copilot-quorum rpc --socket /tmp/q.sock state.get  # Remote Control API client (#302)
"#)]
pub struct Cli {
    /// Subcommand (e.g. `review`, `rpc`). Global flags (`-v`, `--log-dir`, etc.)
    /// may precede the subcommand name (`copilot-quorum -v review --pr 123`);
    /// subcommand-specific flags go after it. Deliberately *not* annotated
    /// with clap's `args_conflicts_with_subcommands` — that attribute makes
    /// clap stop recognizing the subcommand name entirely once any other
    /// top-level flag/value is already present on the command line, so
    /// `copilot-quorum --log-dir X review --pr 123` would silently run
    /// `review` as the literal REPL/one-shot QUESTION text instead of
    /// dispatching to the subcommand (verified empirically — see
    /// `global_flag_before_subcommand_still_dispatches` /
    /// `global_flag_before_rpc_subcommand_still_dispatches` below).
    #[command(subcommand)]
    pub command: Option<Command>,

    /// The task/question to process (if not provided, starts Agent REPL)
    pub question: Option<String>,

    // ==================== Mode Selection ====================
    /// Start in Solo mode (default, single model driven)
    ///
    /// Solo mode uses a single model for quick execution.
    /// Use /discuss for ad-hoc multi-model consultation.
    #[arg(long, conflicts_with = "ensemble")]
    pub solo: bool,

    /// Start in Ensemble mode (multi-model driven)
    ///
    /// Ensemble mode uses multiple models for all decisions.
    /// Inspired by ML ensemble learning - combines perspectives
    /// for improved accuracy and reliability.
    #[arg(long, conflicts_with = "solo")]
    pub ensemble: bool,

    // ==================== Quorum Settings ====================
    /// Skip quorum review (plan review will be auto-approved)
    #[arg(long)]
    pub no_quorum: bool,

    /// Models to use (first = primary, rest = quorum reviewers)
    #[arg(short, long, value_name = "MODEL")]
    pub model: Vec<String>,

    /// Enable final review in agent mode
    #[arg(long)]
    pub final_review: bool,

    /// Working directory for agent mode
    #[arg(short, long, value_name = "PATH")]
    pub working_dir: Option<PathBuf>,

    /// Output format (default: synthesis, or from config file)
    #[arg(short, long, value_enum)]
    pub output: Option<CliOutputFormat>,

    /// Verbosity level (-v = info, -vv = debug, -vvv = trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Show detailed quorum vote information
    #[arg(long)]
    pub show_votes: bool,

    /// Suppress progress indicators
    #[arg(short, long)]
    pub quiet: bool,

    /// Override log file directory (default: ~/.local/share/copilot-quorum/logs/)
    #[arg(long, value_name = "PATH")]
    pub log_dir: Option<PathBuf>,

    /// Disable file logging entirely
    #[arg(long)]
    pub no_log_file: bool,

    /// Show init.lua and plugin paths and exit
    #[arg(long)]
    pub show_config: bool,

    /// Expose a JSON-RPC remote control socket at PATH (TUI mode only)
    ///
    /// External processes (e.g. coding agents) can inspect panes and
    /// inject input over this Unix socket. See docs/reference/tui-remote-control.md.
    #[arg(long, value_name = "PATH")]
    pub listen: Option<PathBuf>,

    /// Run the TUI event loop without a terminal (no raw mode / alternate
    /// screen / keyboard input). State and rendering are still available
    /// through the `--listen` socket — same state, same `screen.capture`,
    /// just no TTY. Requires `--listen`, since without it the process would
    /// be unoperable. See docs/reference/tui-remote-control.md.
    #[arg(long, requires = "listen")]
    pub headless: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_requires_listen() {
        let err = Cli::try_parse_from(["copilot-quorum", "--headless"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn headless_with_listen_parses() {
        let cli = Cli::try_parse_from(["copilot-quorum", "--headless", "--listen", "/tmp/q.sock"])
            .unwrap();
        assert!(cli.headless);
        assert_eq!(cli.listen, Some(PathBuf::from("/tmp/q.sock")));
    }

    #[test]
    fn plain_question_has_no_subcommand() {
        let cli = Cli::try_parse_from(["copilot-quorum", "Fix the bug"]).unwrap();
        assert_eq!(cli.question, Some("Fix the bug".to_string()));
        assert!(cli.command.is_none());
    }

    #[test]
    fn no_args_starts_repl() {
        let cli = Cli::try_parse_from(["copilot-quorum"]).unwrap();
        assert_eq!(cli.question, None);
        assert!(cli.command.is_none());
    }

    // -- review subcommand tests (#300) --

    #[test]
    fn review_pr_parses() {
        let cli = Cli::try_parse_from(["copilot-quorum", "review", "--pr", "123"]).unwrap();
        assert_eq!(cli.question, None);
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.pr, Some(123));
                assert_eq!(args.diff, None);
                assert_eq!(args.focus, None);
                assert!(matches!(args.output, ReviewOutputFormat::Synthesis));
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }
    }

    #[test]
    fn review_diff_and_focus_and_json_output_parse() {
        let cli = Cli::try_parse_from([
            "copilot-quorum",
            "review",
            "--diff",
            "changes.patch",
            "--focus",
            "concurrency safety",
            "--output",
            "json",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.diff, Some(PathBuf::from("changes.patch")));
                assert_eq!(args.focus.as_deref(), Some("concurrency safety"));
                assert!(matches!(args.output, ReviewOutputFormat::Json));
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }
    }

    #[test]
    fn review_bare_defaults_to_stdin_and_synthesis_output() {
        let cli = Cli::try_parse_from(["copilot-quorum", "review"]).unwrap();
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.pr, None);
                assert_eq!(args.diff, None);
                assert!(matches!(args.output, ReviewOutputFormat::Synthesis));
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }
    }

    // #388: `--tools` and `--max-tool-turns` are optional and default to
    // "not given", so `review.tools` / `review.max_tool_turns` stay as the
    // config sets them.
    #[test]
    fn review_tools_and_max_tool_turns_default_to_none() {
        let cli = Cli::try_parse_from(["copilot-quorum", "review", "--pr", "123"]).unwrap();
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.tools, None);
                assert_eq!(args.max_tool_turns, None);
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }
    }

    #[test]
    fn review_tools_and_max_tool_turns_parse() {
        let cli = Cli::try_parse_from([
            "copilot-quorum",
            "-w",
            "/tmp/pr-head",
            "review",
            "--pr",
            "392",
            "--tools",
            "read",
            "--max-tool-turns",
            "25",
        ])
        .unwrap();
        assert_eq!(cli.working_dir, Some(PathBuf::from("/tmp/pr-head")));
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.tools, Some(ReviewToolsArg::Read));
                assert_eq!(ReviewTools::from(ReviewToolsArg::Read), ReviewTools::Read);
                assert_eq!(args.max_tool_turns, Some(25));
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }

        let cli = Cli::try_parse_from(["copilot-quorum", "review", "--tools", "none"]).unwrap();
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.tools, Some(ReviewToolsArg::None));
                assert_eq!(ReviewTools::from(ReviewToolsArg::None), ReviewTools::None);
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }
    }

    // #405: `--vote-timeout` and `--synthesis-timeout` are optional (the
    // config keys stay as they are) and take whole seconds.
    #[test]
    fn review_timeouts_default_to_none_and_parse() {
        let cli = Cli::try_parse_from(["copilot-quorum", "review", "--pr", "405"]).unwrap();
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.vote_timeout, None);
                assert_eq!(args.synthesis_timeout, None);
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }

        let cli = Cli::try_parse_from([
            "copilot-quorum",
            "review",
            "--pr",
            "405",
            "--vote-timeout",
            "240",
            "--synthesis-timeout",
            "120",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Review(args)) => {
                assert_eq!(args.vote_timeout, Some(240));
                assert_eq!(args.synthesis_timeout, Some(120));
            }
            other => panic!("Expected Command::Review, got {:?}", other),
        }
    }

    // #405: a review always has a finite time limit, so 0 ("unlimited") is
    // rejected, like negative and non-integer values.
    #[test]
    fn review_timeouts_reject_zero_negative_and_non_integer() {
        for flag in ["--vote-timeout", "--synthesis-timeout"] {
            for value in ["0", "-1", "2.5", "ten", ""] {
                let err =
                    Cli::try_parse_from(["copilot-quorum", "review", flag, value]).unwrap_err();
                assert!(
                    matches!(
                        err.kind(),
                        clap::error::ErrorKind::InvalidValue
                            | clap::error::ErrorKind::ValueValidation
                            | clap::error::ErrorKind::UnknownArgument
                    ),
                    "{flag} {:?}: unexpected error kind {:?}",
                    value,
                    err.kind()
                );
            }
        }
    }

    #[test]
    fn review_tools_rejects_unknown_value() {
        let err =
            Cli::try_parse_from(["copilot-quorum", "review", "--tools", "write"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }

    // #388: 0 would stop every vote before its first tool call runs, so the
    // limit must be an integer of at least 1, as for `review.max_tool_turns`.
    #[test]
    fn review_max_tool_turns_rejects_zero_negative_and_non_integer() {
        for value in ["0", "-1", "2.5", "ten", ""] {
            let err = Cli::try_parse_from(["copilot-quorum", "review", "--max-tool-turns", value])
                .unwrap_err();
            assert!(
                matches!(
                    err.kind(),
                    clap::error::ErrorKind::InvalidValue
                        | clap::error::ErrorKind::ValueValidation
                        | clap::error::ErrorKind::UnknownArgument
                ),
                "--max-tool-turns {:?}: unexpected error kind {:?}",
                value,
                err.kind()
            );
        }
    }

    #[test]
    fn review_pr_and_diff_conflict() {
        let err = Cli::try_parse_from([
            "copilot-quorum",
            "review",
            "--pr",
            "123",
            "--diff",
            "changes.patch",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    // Regression test: an earlier version of this struct had
    // `#[command(args_conflicts_with_subcommands = true)]`, which made clap
    // stop recognizing `review` as a subcommand once ANY other top-level
    // flag/value preceded it on the command line — `--log-dir X review --pr
    // 123` silently ran `review` as the literal one-shot QUESTION text
    // instead of dispatching to the subcommand (caught via manual testing,
    // not by the parse-only tests above, since the parse itself "succeeded").
    #[test]
    fn global_flag_before_subcommand_still_dispatches() {
        for prefix in [
            vec!["-v"],
            vec!["--log-dir", "/tmp/x"],
            vec!["--quiet"],
            vec!["--no-log-file"],
        ] {
            let mut argv = vec!["copilot-quorum"];
            argv.extend(prefix.iter().copied());
            argv.extend(["review", "--pr", "123"]);

            let cli = Cli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("failed to parse {:?}: {}", argv, e));
            assert_eq!(
                cli.question, None,
                "argv {:?} should have no question",
                argv
            );
            match cli.command {
                Some(Command::Review(args)) => assert_eq!(args.pr, Some(123)),
                other => panic!("argv {:?}: expected Command::Review, got {:?}", argv, other),
            }
        }
    }

    // -- rpc subcommand tests (#302) --

    #[test]
    fn rpc_subcommand_parses() {
        let cli = Cli::try_parse_from([
            "copilot-quorum",
            "rpc",
            "--socket",
            "/tmp/q.sock",
            "state.get",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Rpc(args)) => {
                assert_eq!(args.socket, PathBuf::from("/tmp/q.sock"));
                assert_eq!(args.method, "state.get");
                assert_eq!(args.params, None);
            }
            other => panic!("expected Command::Rpc, got {other:?}"),
        }
    }

    #[test]
    fn rpc_subcommand_parses_params() {
        let cli = Cli::try_parse_from([
            "copilot-quorum",
            "rpc",
            "--socket",
            "/tmp/q.sock",
            "config.get",
            r#"{"key": "agent.strategy"}"#,
        ])
        .unwrap();
        match cli.command {
            Some(Command::Rpc(args)) => {
                assert_eq!(
                    args.params,
                    Some(r#"{"key": "agent.strategy"}"#.to_string())
                );
            }
            other => panic!("expected Command::Rpc, got {other:?}"),
        }
    }

    // Same regression `global_flag_before_subcommand_still_dispatches` guards
    // for `review` (see that test's comment for the `args_conflicts_with_subcommands`
    // history) — `rpc` needs its own coverage since it's a distinct `Command` variant.
    #[test]
    fn global_flag_before_rpc_subcommand_still_dispatches() {
        for prefix in [
            vec!["-v"],
            vec!["--log-dir", "/tmp/x"],
            vec!["--quiet"],
            vec!["--no-log-file"],
        ] {
            let mut argv = vec!["copilot-quorum"];
            argv.extend(prefix.iter().copied());
            argv.extend(["rpc", "--socket", "/tmp/q.sock", "state.get"]);

            let cli = Cli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("failed to parse {:?}: {}", argv, e));
            assert_eq!(
                cli.question, None,
                "argv {:?} should have no question",
                argv
            );
            match cli.command {
                Some(Command::Rpc(args)) => assert_eq!(args.method, "state.get"),
                other => panic!("argv {:?}: expected Command::Rpc, got {:?}", argv, other),
            }
        }
    }
}
