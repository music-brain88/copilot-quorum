//! Tool report of a review vote (#396)
//!
//! What a vote of a headless `review` with read tools (`review.tools = read`)
//! did with its tools: every call in the order the model made it, the counts
//! of the calls by what became of them, and how the vote's tool loop ended.
//! The report holds only values the tool loop has; it never reads the model's
//! text.
//!
//! The report is an optional field of [`Vote`](super::Vote), so it reaches
//! every sink of the `quorum_result` contract (headless `review` stdout, the
//! JSONL log, Lua `votes_json`) in the same shape. A vote without tools has
//! no report, and the field is omitted (additive to v1, like `quorum_met`).
//!
//! headless の `review` を道具あり(`review.tools = read`)で流したときの、
//! 票ごとの道具の呼び出しの記録。呼び出しの一覧(モデルが呼んだ順)、
//! 呼び出しの行き先ごとの数、票のループの終わり方を持つ。記録は票のループが
//! 持つ値だけから作り、モデルの文は読まない。道具なしの票には記録が無く、
//! 欄ごと省かれる。

use crate::tool::entities::{RecordedToolArg, ToolCall};
use serde::{Deserialize, Serialize};

/// How the tool loop of a vote with read tools ended
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoteEnding {
    /// The loop ended with a response without a tool call, and that
    /// response was read for the verdict line.
    Final,
    /// The loop was cut off: the model kept calling tools after the tool
    /// turn limit. The vote is `no_verdict`.
    CutOff,
    /// After calling tools, the model ended its turn with a response that
    /// has no text. The vote is `no_verdict`.
    NoFinalAnswer,
    /// The loop stopped on a gateway error. The vote is `model_error`, and
    /// the report holds the calls made before the error.
    Error,
    /// The loop did not finish within the review's vote timeout
    /// (`review.vote_timeout_secs`, #405). The vote is `timed_out`, and the
    /// report holds the calls whose tools returned before the vote stopped.
    /// The vote stops at the loop's first wait after the timeout, so a call
    /// whose synchronous tool was still running at the timeout is in it too,
    /// once that tool returns.
    TimedOut,
}

/// What became of one tool call of a vote
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    /// The tool ran and succeeded.
    Ok,
    /// The tool ran and failed.
    Error,
    /// The tool was not run: the model was not given a tool of that name.
    NotAvailable,
    /// The tool was not run: the call came after the tool turn limit
    /// (whatever its name).
    AfterLimit,
}

impl ToolCallStatus {
    /// Whether the tool ran (`ok` or `error`).
    pub fn is_executed(self) -> bool {
        matches!(self, ToolCallStatus::Ok | ToolCallStatus::Error)
    }
}

/// One tool call of a vote, with the arguments that say what it read
///
/// Each argument is the value the model passed, unchanged; it is omitted when
/// the model did not pass it, or passed a value of another type than the one
/// the tool reads it as. Which arguments a call keeps depends only on the
/// tool's name (the arguments the review-read mark of the tool with that
/// name names, #402), not on its status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    /// The tool name the model called
    pub tool: String,
    /// `read_file` / `grep_search`: the file or directory
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `glob_search` / `grep_search`: the glob or regex pattern
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// `glob_search`: the directory to search from
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_dir: Option<String>,
    /// `grep_search`: the glob that filters the files searched
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_pattern: Option<String>,
    /// `read_file`: the line to start reading from, as the model passed it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
    /// `read_file`: the most lines to read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    /// What became of the call
    pub status: ToolCallStatus,
}

impl ToolCallRecord {
    /// A record of a call to `tool` with no argument
    pub fn new(tool: impl Into<String>, status: ToolCallStatus) -> Self {
        Self {
            tool: tool.into(),
            path: None,
            pattern: None,
            base_dir: None,
            file_pattern: None,
            offset: None,
            limit: None,
            status,
        }
    }

    /// Copy the argument `arg` of `call` into its field of this record, in
    /// the type the read tools read it with: `path`, `pattern`, `base_dir`
    /// and `file_pattern` as strings, `offset` and `limit` as integers. A
    /// value of another type is left out. Each [`RecordedToolArg`] has its
    /// field, and an argument without a field cannot be named (#402).
    pub fn with_arg_of(mut self, call: &ToolCall, arg: RecordedToolArg) -> Self {
        let name = arg.name();
        let string = || call.get_string(name).map(str::to_string);
        match arg {
            RecordedToolArg::Path => self.path = string(),
            RecordedToolArg::Pattern => self.pattern = string(),
            RecordedToolArg::BaseDir => self.base_dir = string(),
            RecordedToolArg::FilePattern => self.file_pattern = string(),
            RecordedToolArg::Offset => self.offset = call.get_i64(name),
            RecordedToolArg::Limit => self.limit = call.get_i64(name),
        }
        self
    }
}

/// The tool report of a vote with read tools
///
/// The three counts are taken from the statuses of `calls`, so the length of
/// `calls` is always their sum:
///
/// - `executed`: calls with status `ok` or `error`
/// - `after_limit`: calls with status `after_limit`
/// - `not_available`: calls with status `not_available`
///
/// The calls of the response that made the loop cut the vote off are not in
/// `calls`: the loop neither ran nor answered them, and `ending` is
/// [`VoteEnding::CutOff`]. A call whose tool was still running at the vote
/// timeout ([`VoteEnding::TimedOut`], #405) is in `calls` once its tool
/// returns: a synchronous tool cannot be stopped while it runs, and the
/// vote stops only at the loop's next wait, after the call is recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteToolReport {
    ending: VoteEnding,
    executed: usize,
    after_limit: usize,
    not_available: usize,
    calls: Vec<ToolCallRecord>,
}

impl VoteToolReport {
    /// Build the report of a tool loop that ended with `ending`, from its
    /// calls in the order the model made them.
    pub fn new(ending: VoteEnding, calls: Vec<ToolCallRecord>) -> Self {
        let count = |status: ToolCallStatus| calls.iter().filter(|c| c.status == status).count();
        Self {
            ending,
            executed: calls.iter().filter(|c| c.status.is_executed()).count(),
            after_limit: count(ToolCallStatus::AfterLimit),
            not_available: count(ToolCallStatus::NotAvailable),
            calls,
        }
    }

    /// How the tool loop ended
    pub fn ending(&self) -> VoteEnding {
        self.ending
    }

    /// Calls the tool ran (`ok` or `error`)
    pub fn executed(&self) -> usize {
        self.executed
    }

    /// Calls answered without running because they came after the limit
    pub fn after_limit(&self) -> usize {
        self.after_limit
    }

    /// Calls answered without running because the model was not given the tool
    pub fn not_available(&self) -> usize {
        self.not_available
    }

    /// Every recorded call, in the order the model made them
    pub fn calls(&self) -> &[ToolCallRecord] {
        &self.calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quorum::vote::Vote;
    use crate::tool::entities::RecordedToolArg as Arg;

    fn record(tool: &str, status: ToolCallStatus) -> ToolCallRecord {
        ToolCallRecord::new(tool, status)
    }

    // Pins the JSON shape of the report, which dotfiles' `quorum_review.sh`
    // reads: the field names and the strings of `ending` and `status`.
    #[test]
    fn test_report_json_shape() {
        let grep = ToolCall::new("grep_search")
            .with_arg("pattern", "fn collect_files")
            .with_arg("path", "infrastructure")
            .with_arg("file_pattern", "**/*.rs")
            .with_arg("case_insensitive", true);
        let read = ToolCall::new("read_file")
            .with_arg("path", "infrastructure/src/tools/search.rs")
            .with_arg("offset", 360i64)
            .with_arg("limit", 50i64);
        let calls = vec![
            record("grep_search", ToolCallStatus::Ok)
                .with_arg_of(&grep, Arg::Pattern)
                .with_arg_of(&grep, Arg::Path)
                .with_arg_of(&grep, Arg::FilePattern),
            record("read_file", ToolCallStatus::Ok)
                .with_arg_of(&read, Arg::Path)
                .with_arg_of(&read, Arg::Offset)
                .with_arg_of(&read, Arg::Limit),
            record("read_file", ToolCallStatus::Error),
            record("run_command", ToolCallStatus::NotAvailable),
            record("glob_search", ToolCallStatus::AfterLimit),
        ];
        let report = VoteToolReport::new(VoteEnding::Final, calls);

        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "ending": "final",
                "executed": 3,
                "after_limit": 1,
                "not_available": 1,
                "calls": [
                    {"tool": "grep_search", "pattern": "fn collect_files",
                     "path": "infrastructure", "file_pattern": "**/*.rs", "status": "ok"},
                    {"tool": "read_file", "path": "infrastructure/src/tools/search.rs",
                     "offset": 360, "limit": 50, "status": "ok"},
                    {"tool": "read_file", "status": "error"},
                    {"tool": "run_command", "status": "not_available"},
                    {"tool": "glob_search", "status": "after_limit"}
                ]
            })
        );
    }

    #[test]
    fn test_ending_strings() {
        for (ending, expected) in [
            (VoteEnding::Final, "final"),
            (VoteEnding::CutOff, "cut_off"),
            (VoteEnding::NoFinalAnswer, "no_final_answer"),
            (VoteEnding::Error, "error"),
            (VoteEnding::TimedOut, "timed_out"),
        ] {
            assert_eq!(serde_json::to_value(ending).unwrap(), expected);
        }
    }

    // The length of `calls` is the sum of the three counts.
    #[test]
    fn test_counts_follow_the_statuses() {
        let calls = vec![
            record("read_file", ToolCallStatus::Ok),
            record("read_file", ToolCallStatus::Error),
            record("grep_search", ToolCallStatus::Ok),
            record("write_file", ToolCallStatus::NotAvailable),
            record("read_file", ToolCallStatus::AfterLimit),
            record("run_command", ToolCallStatus::AfterLimit),
        ];
        let report = VoteToolReport::new(VoteEnding::Final, calls);
        assert_eq!(report.executed(), 3);
        assert_eq!(report.after_limit(), 2);
        assert_eq!(report.not_available(), 1);
        assert_eq!(
            report.calls().len(),
            report.executed() + report.after_limit() + report.not_available()
        );

        let empty = VoteToolReport::new(VoteEnding::Final, Vec::new());
        let json = serde_json::to_value(&empty).unwrap();
        assert_eq!(json["executed"], 0);
        assert_eq!(json["after_limit"], 0);
        assert_eq!(json["not_available"], 0);
        assert_eq!(json["calls"], serde_json::json!([]));
    }

    // An argument of another type than the one the tool reads it as, or one
    // the model did not pass, is left out. An argument the record has no
    // field for (`max_results` here) cannot be named at all: `RecordedToolArg`
    // has no variant for it (#402).
    #[test]
    fn test_with_arg_of_keeps_only_values_of_the_tool_type() {
        let call = ToolCall::new("read_file")
            .with_arg("path", 42i64)
            .with_arg("offset", "10")
            .with_arg("limit", 2.5)
            .with_arg("max_results", 5i64);
        let record = record("read_file", ToolCallStatus::Ok)
            .with_arg_of(&call, Arg::Path)
            .with_arg_of(&call, Arg::Offset)
            .with_arg_of(&call, Arg::Limit)
            .with_arg_of(&call, Arg::Pattern);
        assert_eq!(record, ToolCallRecord::new("read_file", ToolCallStatus::Ok));
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({"tool": "read_file", "status": "ok"})
        );
    }

    // A vote without a report has no `tool_report` key; a vote with one
    // carries it as is.
    #[test]
    fn test_vote_carries_the_report_only_when_it_has_one() {
        let plain = serde_json::to_value(Vote::approve("m", "ok")).unwrap();
        assert!(plain.get("tool_report").is_none());

        let report = VoteToolReport::new(VoteEnding::CutOff, Vec::new());
        let vote = Vote::no_verdict("m", "cut off").with_tool_report(report.clone());
        let json = serde_json::to_value(&vote).unwrap();
        assert_eq!(json["tool_report"]["ending"], "cut_off");

        let back: Vote = serde_json::from_value(json).unwrap();
        assert_eq!(back.tool_report, Some(report));
    }

    // Issue #396 "確かめていないこと": how large the JSON of a vote gets
    // with 25 tool calls. The calls have arguments of realistic length.
    #[test]
    fn test_json_size_of_a_vote_with_25_calls() {
        let mut calls = Vec::new();
        for i in 0..25 {
            let record = match i % 3 {
                0 => {
                    let call = ToolCall::new("read_file")
                        .with_arg("path", "application/src/use_cases/run_review/read_tools.rs")
                        .with_arg("offset", 120i64)
                        .with_arg("limit", 80i64);
                    record("read_file", ToolCallStatus::Ok)
                        .with_arg_of(&call, Arg::Path)
                        .with_arg_of(&call, Arg::Offset)
                        .with_arg_of(&call, Arg::Limit)
                }
                1 => {
                    let call = ToolCall::new("grep_search")
                        .with_arg("pattern", "fn query_model_for_review")
                        .with_arg("path", "application/src")
                        .with_arg("file_pattern", "*.rs");
                    record("grep_search", ToolCallStatus::Ok)
                        .with_arg_of(&call, Arg::Pattern)
                        .with_arg_of(&call, Arg::Path)
                        .with_arg_of(&call, Arg::FilePattern)
                }
                _ => {
                    let call = ToolCall::new("glob_search")
                        .with_arg("pattern", "**/*.rs")
                        .with_arg("base_dir", "domain/src/quorum");
                    record("glob_search", ToolCallStatus::Ok)
                        .with_arg_of(&call, Arg::Pattern)
                        .with_arg_of(&call, Arg::BaseDir)
                }
            };
            calls.push(record);
        }
        let report = VoteToolReport::new(VoteEnding::Final, calls);
        let report_bytes = serde_json::to_string(&report).unwrap().len();
        let report_pretty_bytes = serde_json::to_string_pretty(&report).unwrap().len();

        println!(
            "tool_report with 25 calls: {} bytes compact, {} bytes pretty",
            report_bytes, report_pretty_bytes
        );
        assert_eq!(report.calls().len(), 25);
        assert!(report_bytes < 4 * 1024, "{} bytes", report_bytes);
    }
}
