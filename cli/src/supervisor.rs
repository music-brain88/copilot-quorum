//! Whether to build the supervisor status reporter (Issue #309, #354).
//!
//! The decision is split out of `main()` as a pure function of the
//! subcommand and the `supervisor.reporter` setting, so it can be unit-tested
//! without touching environment variables. Detecting an actual herdr
//! environment (`HERDR_ENV` and friends) stays in
//! `HerdrReporterAdapter::from_env`, which `main()` calls only when this
//! function returns `true`.

use quorum_domain::SupervisorReporterMode;
use quorum_presentation::Command;

/// Returns `true` when `main()` should try to build the supervisor reporter
/// (`HerdrReporterAdapter::from_env`).
///
/// - Subcommands never report, regardless of `mode` (#354). `review` is a
///   one-shot headless process that is typically run *inside* a pane that
///   already belongs to another agent (e.g. Claude Code calling
///   `copilot-quorum review`); reporting would overwrite that agent's pane
///   state, and the closing `pane.release_agent` would release it. `rpc` is a
///   socket client that exits before the reporter is built, but it gets an
///   explicit arm too.
/// - Without a subcommand (TUI, `--headless`, one-shot question), `mode`
///   decides, as before.
///
/// `Command` is matched without a wildcard arm (same policy as the `rpc`
/// dispatch in `main()`): adding a variant fails to build until its
/// reporting policy is decided here.
pub(crate) fn should_build_supervisor_reporter(
    command: Option<&Command>,
    mode: SupervisorReporterMode,
) -> bool {
    match command {
        Some(Command::Review(_)) | Some(Command::Rpc(_)) => false,
        None => match mode {
            SupervisorReporterMode::Auto => true,
            SupervisorReporterMode::None => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quorum_presentation::{ReviewArgs, ReviewOutputFormat, RpcArgs};
    use std::path::PathBuf;

    fn review_command() -> Command {
        Command::Review(ReviewArgs {
            pr: None,
            diff: None,
            focus: None,
            output: ReviewOutputFormat::Synthesis,
            tools: None,
            max_tool_turns: None,
            vote_timeout: None,
            synthesis_timeout: None,
        })
    }

    fn rpc_command() -> Command {
        Command::Rpc(RpcArgs {
            socket: PathBuf::from("/nonexistent/quorum.sock"),
            method: "app.quit".to_string(),
            params: None,
        })
    }

    #[test]
    fn review_with_auto_does_not_build() {
        assert!(!should_build_supervisor_reporter(
            Some(&review_command()),
            SupervisorReporterMode::Auto
        ));
    }

    #[test]
    fn review_with_none_does_not_build() {
        assert!(!should_build_supervisor_reporter(
            Some(&review_command()),
            SupervisorReporterMode::None
        ));
    }

    #[test]
    fn no_subcommand_with_auto_builds() {
        assert!(should_build_supervisor_reporter(
            None,
            SupervisorReporterMode::Auto
        ));
    }

    #[test]
    fn no_subcommand_with_none_does_not_build() {
        assert!(!should_build_supervisor_reporter(
            None,
            SupervisorReporterMode::None
        ));
    }

    #[test]
    fn rpc_with_auto_does_not_build() {
        assert!(!should_build_supervisor_reporter(
            Some(&rpc_command()),
            SupervisorReporterMode::Auto
        ));
    }
}
