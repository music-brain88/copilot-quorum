//! `quorum_result` event — the shared serialization contract
//!
//! This is the single vocabulary for quorum vote results consumed outside
//! the process: the JSONL conversation log, the future headless `review`
//! subcommand stdout (#300), and Remote Control API responses (#302).
//! See RFC Discussion #304.
//!
//! Contract notes (v1):
//! - Per-vote outcome is a `verdict` (`approve` / `reject` / `abstain` /
//!   `model_error` / `no_verdict` / `timed_out`), not a boolean. `abstain`,
//!   `model_error`, `no_verdict` and `timed_out` are recorded for visibility
//!   but excluded from the voting denominator. `no_verdict` (pr_review;
//!   additive to v1, #340) is a response that declared no readable verdict.
//!   `timed_out` (pr_review; additive to v1, #405) is a model that did not
//!   answer within the review's vote timeout.
//! - A full `quorum_result` **record** = [`QuorumResultPayload`] + `type` +
//!   `timestamp`. The JSONL sink injects those two fields when logging;
//!   every other sink (stdout, RPC) must produce the identical shape via
//!   [`QuorumResultPayload::to_record`] so the three surfaces never drift.

use super::review_tools::ReviewTools;
use super::rule::QuorumRule;
use super::vote::{Vote, VoteResult};
use crate::orchestration::value_objects::SynthesisResult;
use serde::{Deserialize, Serialize};

/// Schema version of the `quorum_result` contract
pub const QUORUM_RESULT_API_VERSION: u32 = 1;

/// The `type` field value of a `quorum_result` record
pub const QUORUM_RESULT_EVENT_TYPE: &str = "quorum_result";

/// What was being decided by the quorum
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuorumTopic {
    /// Review of a generated plan before execution
    PlanReview,
    /// Review of a high-risk tool call before execution
    ActionReview,
    /// Final review of the completed work
    FinalReview,
    /// Headless review of a PR/diff (#300)
    PrReview,
    /// Final ruling of the debate strategy (RFC #313)
    Debate,
}

impl QuorumTopic {
    /// The snake_case name used in serialized payloads
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PlanReview => "plan_review",
            Self::ActionReview => "action_review",
            Self::FinalReview => "final_review",
            Self::PrReview => "pr_review",
            Self::Debate => "debate",
        }
    }
}

/// Topic-dependent identification of the review subject
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuorumTarget {
    /// Task the reviewed action belongs to (action_review)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Tool being reviewed (action_review)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// PR number being reviewed (pr_review)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// PR title (pr_review)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl QuorumTarget {
    /// Target for an action review
    pub fn action(task_id: impl Into<String>, tool: Option<String>) -> Self {
        Self {
            task_id: Some(task_id.into()),
            tool,
            ..Default::default()
        }
    }

    /// Target for a PR/diff review (#300). Returns `None` when neither `pr`
    /// nor `title` is known (e.g. a bare `git diff | copilot-quorum review`
    /// via stdin) — the `quorum_result` contract omits `target` entirely in
    /// that case rather than serializing an empty object, so this returns
    /// `Option<Self>` instead of always producing a `QuorumTarget`.
    pub fn pr_review(pr: Option<u64>, title: Option<String>) -> Option<Self> {
        if pr.is_none() && title.is_none() {
            return None;
        }
        Some(Self {
            pr,
            title,
            ..Default::default()
        })
    }
}

/// The `quorum_result` payload (v1) — everything except `type` / `timestamp`
///
/// Sinks that don't inject those fields themselves (unlike the JSONL logger)
/// should emit [`Self::to_record`] instead of serializing this directly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuorumResultPayload {
    /// Schema version of this payload
    pub api_version: u32,
    /// What was being decided
    pub topic: QuorumTopic,
    /// Topic-dependent subject identification
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<QuorumTarget>,
    /// Aggregate outcome over cast votes
    pub approved: bool,
    /// The rule used to aggregate votes
    pub rule: QuorumRule,
    /// All individual votes (including abstain / model_error / no_verdict /
    /// timed_out)
    pub votes: Vec<Vote>,
    /// Aggregated rejection feedback, if the vote did not pass
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Moderator's synthesized review (pr_review; additive to v1, #300).
    /// Omitted when the quorum was not met, and also when it was met but the
    /// moderator gave no synthesis (timed out or failed — #405)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synthesis: Option<SynthesisResult>,
    /// Whether enough configured models cast a vote for the outcome to count
    /// (pr_review; additive to v1, #339). `Some(false)` forces `approved` to
    /// `false` — see [`Self::with_quorum_met`]. Omitted for topics that have
    /// no quorum floor (plan / action / final review, debate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quorum_met: Option<bool>,
    /// The tools the voting models were given (`"none"` or `"read"`, the
    /// value of `review.tools` the review ran with; pr_review only; additive
    /// to v1, #388). A headless `review` always sets it, `"none"` included.
    /// Omitted for the other topics (plan / action / final review, debate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_tools: Option<ReviewTools>,
    /// The names of the tools the voting models were given, in the order
    /// they were given (pr_review only; additive to v1, #402): the tools
    /// with the review-read mark for `"read"`, an empty array for `"none"`.
    /// Set together with `review_tools` by [`Self::with_review_tools`], so a
    /// payload has both or neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_tool_names: Option<Vec<String>>,
}

impl QuorumResultPayload {
    /// Build a v1 payload from an aggregated vote result
    pub fn new(topic: QuorumTopic, target: Option<QuorumTarget>, result: &VoteResult) -> Self {
        Self {
            api_version: QUORUM_RESULT_API_VERSION,
            topic,
            target,
            approved: result.passed,
            rule: QuorumRule::Majority,
            votes: result.votes.clone(),
            feedback: result.aggregated_feedback.clone(),
            synthesis: None,
            quorum_met: None,
            review_tools: None,
            review_tool_names: None,
        }
    }

    /// Attach the moderator's synthesized review (pr_review, #300).
    pub fn with_synthesis(mut self, synthesis: SynthesisResult) -> Self {
        self.synthesis = Some(synthesis);
        self
    }

    /// Record whether the review quorum floor was met (pr_review, #339).
    ///
    /// A review that falls short of its quorum is neither approved nor
    /// rejected, so `met == false` also forces `approved` to `false`: a
    /// consumer that reads only `approved` then fails closed instead of
    /// accepting a decision made by too few models.
    pub fn with_quorum_met(mut self, met: bool) -> Self {
        self.quorum_met = Some(met);
        if !met {
            self.approved = false;
        }
        self
    }

    /// Record the tools the voting models were given (pr_review, #388):
    /// `tools`, the value of `review.tools`, and `tool_names`, the names of
    /// the tools given, in their order (empty for [`ReviewTools::None`],
    /// #402).
    pub fn with_review_tools(mut self, tools: ReviewTools, tool_names: Vec<String>) -> Self {
        self.review_tools = Some(tools);
        self.review_tool_names = Some(tool_names);
        self
    }

    /// Build the complete `quorum_result` record: payload + `type` + `timestamp`
    ///
    /// Produces the exact shape the JSONL sink writes, for use by other
    /// sinks (headless `review` stdout, RPC). `timestamp` is RFC 3339 UTC.
    pub fn to_record(&self, timestamp: impl Into<String>) -> serde_json::Value {
        let mut record = serde_json::to_value(self).unwrap_or_default();
        if let Some(map) = record.as_object_mut() {
            map.insert(
                "type".to_string(),
                serde_json::Value::String(QUORUM_RESULT_EVENT_TYPE.to_string()),
            );
            map.insert(
                "timestamp".to_string(),
                serde_json::Value::String(timestamp.into()),
            );
        }
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Golden test: pins the v1 JSON contract. If this test needs changing,
    // the api_version must be bumped and consumers notified.
    #[test]
    fn test_payload_v1_json_shape() {
        let votes = vec![
            Vote::approve("claude-opus-4.5", "Safe command"),
            Vote::reject("gpt-5.3-codex", "Risky flag"),
            Vote::model_error("gemini-3.1-pro-preview", "gateway timeout"),
        ];
        let result = VoteResult::from_votes(votes);
        let payload = QuorumResultPayload::new(
            QuorumTopic::ActionReview,
            Some(QuorumTarget::action("task-1", Some("run_command".into()))),
            &result,
        );

        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "api_version": 1,
                "topic": "action_review",
                "target": {"task_id": "task-1", "tool": "run_command"},
                "approved": false,
                "rule": "majority",
                "votes": [
                    {"model": "claude-opus-4.5", "verdict": "approve",
                     "reasoning": "Safe command", "confidence": null},
                    {"model": "gpt-5.3-codex", "verdict": "reject",
                     "reasoning": "Risky flag", "confidence": null},
                    {"model": "gemini-3.1-pro-preview", "verdict": "model_error",
                     "reasoning": "gateway timeout", "confidence": null}
                ],
                "feedback": "gpt-5.3-codex: Risky flag"
            })
        );
    }

    #[test]
    fn test_payload_omits_empty_optionals() {
        let result = VoteResult::from_votes(vec![Vote::approve("m", "ok")]);
        let payload = QuorumResultPayload::new(QuorumTopic::PlanReview, None, &result);
        let json = serde_json::to_value(&payload).unwrap();

        assert_eq!(json["topic"], "plan_review");
        assert!(json.get("target").is_none());
        assert!(json.get("feedback").is_none());
        assert!(json.get("synthesis").is_none());
        assert!(json.get("quorum_met").is_none());
        assert!(json.get("review_tools").is_none());
        assert!(json.get("review_tool_names").is_none());
    }

    // #388: a pr_review payload records the tools its voting models were
    // given, as `"none"` or `"read"`, without touching `api_version`; #402:
    // with the names of those tools in the order they were given, an empty
    // array for `"none"`.
    #[test]
    fn test_with_review_tools_serializes_both_values() {
        let result = VoteResult::from_votes(vec![Vote::approve("m", "ok")]);
        for (tools, names, expected, expected_names) in [
            (ReviewTools::None, vec![], "none", serde_json::json!([])),
            (
                ReviewTools::Read,
                vec![
                    "read_file".to_string(),
                    "glob_search".to_string(),
                    "grep_search".to_string(),
                ],
                "read",
                serde_json::json!(["read_file", "glob_search", "grep_search"]),
            ),
        ] {
            let payload = QuorumResultPayload::new(QuorumTopic::PrReview, None, &result)
                .with_quorum_met(true)
                .with_review_tools(tools, names);
            let json = serde_json::to_value(&payload).unwrap();
            assert_eq!(json["review_tools"], expected);
            assert_eq!(json["review_tool_names"], expected_names);
            assert_eq!(json["api_version"], 1);

            let record = payload.to_record("2027-01-01T00:00:00.000Z");
            assert_eq!(record["review_tools"], expected);
            assert_eq!(record["review_tool_names"], expected_names);
        }
    }

    #[test]
    fn test_with_quorum_met_true_keeps_vote_outcome() {
        let result = VoteResult::from_votes(vec![
            Vote::approve("a", "ok"),
            Vote::approve("b", "ok"),
            Vote::model_error("c", "timeout"),
        ]);
        let payload =
            QuorumResultPayload::new(QuorumTopic::PrReview, None, &result).with_quorum_met(true);
        let json = serde_json::to_value(&payload).unwrap();

        assert_eq!(json["quorum_met"], true);
        assert_eq!(json["approved"], true);
    }

    #[test]
    fn test_with_quorum_met_false_forces_not_approved() {
        // One approve out of three configured models: the cast-vote majority
        // says "passed", but the quorum floor was not met, so `approved`
        // must not report a decision.
        let result = VoteResult::from_votes(vec![
            Vote::approve("a", "ok"),
            Vote::model_error("b", "timeout"),
            Vote::model_error("c", "timeout"),
        ]);
        assert!(result.passed);
        let payload =
            QuorumResultPayload::new(QuorumTopic::PrReview, None, &result).with_quorum_met(false);
        let json = serde_json::to_value(&payload).unwrap();

        assert_eq!(json["quorum_met"], false);
        assert_eq!(json["approved"], false);
        assert_eq!(json["votes"].as_array().unwrap().len(), 3);
        assert!(json.get("synthesis").is_none());
    }

    #[test]
    fn test_payload_without_quorum_met_still_deserializes() {
        // Records written before #339 have no `quorum_met` key (and records
        // written before #388 have no `review_tools` key).
        let json = serde_json::json!({
            "api_version": 1,
            "topic": "pr_review",
            "approved": true,
            "rule": "majority",
            "votes": []
        });
        let payload: QuorumResultPayload = serde_json::from_value(json).unwrap();
        assert_eq!(payload.quorum_met, None);
        assert_eq!(payload.review_tools, None);
        // Nor do records written before #402 have `review_tool_names`.
        assert_eq!(payload.review_tool_names, None);
    }

    #[test]
    fn test_payload_with_review_tools_deserializes() {
        let json = serde_json::json!({
            "api_version": 1,
            "topic": "pr_review",
            "approved": true,
            "rule": "majority",
            "votes": [],
            "quorum_met": true,
            "review_tools": "read",
            "review_tool_names": ["read_file", "glob_search", "grep_search"]
        });
        let payload: QuorumResultPayload = serde_json::from_value(json).unwrap();
        assert_eq!(payload.review_tools, Some(ReviewTools::Read));
        assert_eq!(
            payload.review_tool_names,
            Some(vec![
                "read_file".to_string(),
                "glob_search".to_string(),
                "grep_search".to_string()
            ])
        );
    }

    #[test]
    fn test_pr_review_topic_and_target() {
        assert_eq!(QuorumTopic::PrReview.as_str(), "pr_review");

        let target =
            QuorumTarget::pr_review(Some(123), Some("Fix the bug".into())).expect("has pr/title");
        let json = serde_json::to_value(&target).unwrap();
        assert_eq!(json, serde_json::json!({"pr": 123, "title": "Fix the bug"}));

        // A bare stdin diff has neither — no target at all, not an empty object
        assert_eq!(QuorumTarget::pr_review(None, None), None);
    }

    #[test]
    fn test_debate_topic_as_str() {
        // Debate has no dedicated QuorumTarget field — it's operated with target: None
        assert_eq!(QuorumTopic::Debate.as_str(), "debate");
    }

    // Regression test: a bare `git diff | copilot-quorum review` (no --pr,
    // no title) must omit `target` from the record entirely, per the
    // `quorum_result` contract ("target: object? — omitted when absent").
    // An earlier version of the `review` CLI handler always wrapped
    // `QuorumTarget::pr_review(..)` in `Some(..)`, producing `"target": {}`
    // instead of omitting the key.
    #[test]
    fn test_payload_omits_target_when_pr_review_has_neither_pr_nor_title() {
        let result = VoteResult::from_votes(vec![Vote::approve("m", "ok")]);
        let payload = QuorumResultPayload::new(
            QuorumTopic::PrReview,
            QuorumTarget::pr_review(None, None),
            &result,
        );
        let json = serde_json::to_value(&payload).unwrap();

        assert!(json.get("target").is_none());
    }

    #[test]
    fn test_with_synthesis_populates_and_serializes() {
        let result = VoteResult::from_votes(vec![
            Vote::approve("claude-opus-4.5", "Safe"),
            Vote::reject("gpt-5.3-codex", "Missing tests"),
        ]);
        let synthesis =
            SynthesisResult::new("claude-opus-4.5", "Overall solid, but add test coverage.");
        let payload = QuorumResultPayload::new(
            QuorumTopic::PrReview,
            QuorumTarget::pr_review(Some(123), Some("Fix login".into())),
            &result,
        )
        .with_synthesis(synthesis);

        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["topic"], "pr_review");
        assert_eq!(json["target"]["pr"], 123);
        assert_eq!(json["target"]["title"], "Fix login");
        assert_eq!(json["synthesis"]["moderator"], "claude-opus-4.5");
        assert_eq!(
            json["synthesis"]["conclusion"],
            "Overall solid, but add test coverage."
        );
    }

    // Golden test: the full record = payload + type + timestamp, matching
    // what the JSONL sink writes. Other sinks must use to_record().
    #[test]
    fn test_to_record_matches_jsonl_shape() {
        let result = VoteResult::from_votes(vec![Vote::approve("m", "ok")]);
        let payload = QuorumResultPayload::new(QuorumTopic::PlanReview, None, &result);
        let record = payload.to_record("2026-07-04T10:30:00.123Z");

        assert_eq!(record["type"], "quorum_result");
        assert_eq!(record["timestamp"], "2026-07-04T10:30:00.123Z");
        assert_eq!(record["api_version"], 1);
        assert_eq!(record["topic"], "plan_review");
        assert_eq!(record["votes"][0]["verdict"], "approve");
    }
}
