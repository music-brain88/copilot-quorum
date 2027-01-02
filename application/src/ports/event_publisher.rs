//! EventPublisher port — the seam for typed application events.
//!
//! This is deliberately a *seam*, not a bus: use cases publish typed
//! [`AppEvent`]s through a single point, and today's subscribers (the JSONL
//! conversation log, the Lua scripting engine) fan out behind it. A future
//! Application / Interaction Event Bus is introduced by swapping the
//! implementation and adding `AppEvent` variants — callers stay unchanged.
//! See RFC Discussion #304.

use std::sync::Arc;

use quorum_domain::AgentStatus;
use quorum_domain::quorum::{QUORUM_RESULT_EVENT_TYPE, QuorumResultPayload};
use quorum_domain::scripting::{ScriptEventData, ScriptEventType, ScriptValue};
use tracing::warn;

use super::conversation_logger::{ConversationEvent, ConversationLogger};
use super::scripting_engine::ScriptingEnginePort;

/// JSONL conversation-log event type for [`AppEvent::AgentStatusChanged`].
const AGENT_STATUS_EVENT_TYPE: &str = "agent_status_changed";

/// A typed application event.
///
/// Variants grow as more events adopt the seam (e.g. `InteractionCompleted`
/// for #303, supervisor reporting for Track B).
#[derive(Debug, Clone)]
pub enum AppEvent {
    /// A quorum review concluded (plan / action / final review). Boxed —
    /// `QuorumResultPayload` is ~280 bytes vs. `AgentStatusChanged`'s ~32,
    /// which clippy's `large_enum_variant` flags otherwise.
    QuorumResult(Box<QuorumResultPayload>),
    /// This quorum instance's coarse status changed (working/blocked/idle),
    /// aggregated across concurrent interactions by `StatusTracker` — the
    /// seam supervisor-reporting adapters (e.g. `HerdrReporterAdapter`)
    /// subscribe to (Issue #309 / RFC Discussion #313).
    AgentStatusChanged(AgentStatus),
}

/// Port for publishing typed application events.
///
/// Same contract as [`ConversationLogger`]: synchronous, non-fallible,
/// fire-and-forget — publishing must never disrupt the main execution flow.
pub trait EventPublisher: Send + Sync {
    /// Publish an event to all subscribers.
    fn publish(&self, event: AppEvent);
}

/// No-op implementation for tests and defaults.
pub struct NoEventPublisher;

impl EventPublisher for NoEventPublisher {
    fn publish(&self, _event: AppEvent) {}
}

/// Fans an event out to multiple subscribers.
pub struct CompositeEventPublisher {
    subscribers: Vec<Arc<dyn EventPublisher>>,
}

impl CompositeEventPublisher {
    pub fn new(subscribers: Vec<Arc<dyn EventPublisher>>) -> Self {
        Self { subscribers }
    }
}

impl EventPublisher for CompositeEventPublisher {
    fn publish(&self, event: AppEvent) {
        for subscriber in &self.subscribers {
            subscriber.publish(event.clone());
        }
    }
}

/// Subscriber: records events to the structured conversation log (JSONL).
pub struct ConversationLogEventPublisher {
    logger: Arc<dyn ConversationLogger>,
}

impl ConversationLogEventPublisher {
    pub fn new(logger: Arc<dyn ConversationLogger>) -> Self {
        Self { logger }
    }
}

impl EventPublisher for ConversationLogEventPublisher {
    fn publish(&self, event: AppEvent) {
        match event {
            AppEvent::QuorumResult(payload) => match serde_json::to_value(&payload) {
                Ok(json) => {
                    self.logger
                        .log(ConversationEvent::new(QUORUM_RESULT_EVENT_TYPE, json));
                }
                Err(e) => warn!("Failed to serialize quorum_result payload: {}", e),
            },
            AppEvent::AgentStatusChanged(status) => {
                let json = serde_json::json!({
                    "state": status.as_str(),
                    "detail": status.detail(),
                });
                self.logger
                    .log(ConversationEvent::new(AGENT_STATUS_EVENT_TYPE, json));
            }
        }
    }
}

/// Subscriber: forwards events to the Lua scripting engine.
///
/// `ScriptEventData` is a flat map, so the votes array is passed as a JSON
/// string (same precedent as `ToolCallBefore`'s `args`).
pub struct ScriptEventPublisher {
    engine: Arc<dyn ScriptingEnginePort>,
}

impl ScriptEventPublisher {
    pub fn new(engine: Arc<dyn ScriptingEnginePort>) -> Self {
        Self { engine }
    }
}

impl EventPublisher for ScriptEventPublisher {
    fn publish(&self, event: AppEvent) {
        if !self.engine.is_available() {
            return;
        }
        match event {
            AppEvent::QuorumResult(payload) => {
                let approve_count = payload.votes.iter().filter(|v| v.is_approve()).count();
                let reject_count = payload.votes.iter().filter(|v| v.is_reject()).count();
                let votes_json = serde_json::to_string(&payload.votes).unwrap_or_default();
                // Serde form ("majority"), matching the JSONL rule field
                let rule = match serde_json::to_value(payload.rule) {
                    Ok(serde_json::Value::String(s)) => s,
                    Ok(other) => other.to_string(),
                    Err(_) => String::new(),
                };
                let opt_string = |value: Option<String>| {
                    value.map(ScriptValue::String).unwrap_or(ScriptValue::Nil)
                };
                let (task_id, tool) = payload
                    .target
                    .map(|t| (t.task_id, t.tool))
                    .unwrap_or((None, None));
                let data = ScriptEventData::new()
                    .with_field(
                        "topic",
                        ScriptValue::String(payload.topic.as_str().to_string()),
                    )
                    .with_field("approved", ScriptValue::Boolean(payload.approved))
                    .with_field("approve_count", ScriptValue::Integer(approve_count as i64))
                    .with_field("reject_count", ScriptValue::Integer(reject_count as i64))
                    .with_field(
                        "api_version",
                        ScriptValue::Integer(payload.api_version as i64),
                    )
                    .with_field("rule", ScriptValue::String(rule))
                    .with_field("task_id", opt_string(task_id))
                    .with_field("tool", opt_string(tool))
                    .with_field("feedback", opt_string(payload.feedback))
                    // pr_review only (#339): lets a plugin tell a review that
                    // fell short of its quorum floor (approved = false,
                    // quorum_met = false) from a real rejection. Nil for
                    // topics that have no quorum floor.
                    .with_field(
                        "quorum_met",
                        payload
                            .quorum_met
                            .map(ScriptValue::Boolean)
                            .unwrap_or(ScriptValue::Nil),
                    )
                    // pr_review only (#388): "none" or "read", the tools the
                    // voting models were given. Nil for the other topics.
                    .with_field(
                        "review_tools",
                        payload
                            .review_tools
                            .map(|t| ScriptValue::String(t.to_string()))
                            .unwrap_or(ScriptValue::Nil),
                    )
                    // pr_review only (#402): the names of the tools the
                    // voting models were given, in their order, as a JSON
                    // array string (`ScriptValue` has no list, like
                    // `votes_json`). Nil for the other topics.
                    .with_field(
                        "review_tool_names_json",
                        payload
                            .review_tool_names
                            .as_ref()
                            .map(|names| {
                                ScriptValue::String(
                                    serde_json::to_string(names).unwrap_or_default(),
                                )
                            })
                            .unwrap_or(ScriptValue::Nil),
                    )
                    .with_field("votes_json", ScriptValue::String(votes_json));
                if let Err(e) = self.engine.emit_event(ScriptEventType::QuorumResult, data) {
                    warn!("QuorumResult script event failed: {}", e);
                }
            }
            // No Lua hook yet for status transitions — out of scope for #309
            // (Phase 1+2). A future `ScriptEventType::AgentStatusChanged`
            // can be added here without touching other subscribers.
            AppEvent::AgentStatusChanged(_) => {}
        }
    }
}

/// Test double that records every published event.
#[cfg(test)]
pub(crate) struct RecordingEventPublisher {
    pub events: std::sync::Mutex<Vec<AppEvent>>,
}

#[cfg(test)]
impl RecordingEventPublisher {
    pub fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[cfg(test)]
impl EventPublisher for RecordingEventPublisher {
    fn publish(&self, event: AppEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quorum_domain::quorum::{QuorumResultPayload, QuorumTarget, QuorumTopic, Vote, VoteResult};
    use std::sync::Mutex;

    fn sample_payload() -> QuorumResultPayload {
        let result = VoteResult::from_votes(vec![
            Vote::approve("model-a", "OK"),
            Vote::reject("model-b", "Risky"),
            Vote::model_error("model-c", "timeout"),
        ]);
        QuorumResultPayload::new(
            QuorumTopic::ActionReview,
            Some(QuorumTarget::action("task-1", Some("run_command".into()))),
            &result,
        )
    }

    struct RecordingLogger {
        events: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl ConversationLogger for RecordingLogger {
        fn log(&self, event: ConversationEvent) {
            self.events
                .lock()
                .unwrap()
                .push((event.event_type.to_string(), event.payload));
        }
    }

    #[test]
    fn test_conversation_log_publisher_emits_quorum_result() {
        let logger = Arc::new(RecordingLogger {
            events: Mutex::new(Vec::new()),
        });
        let publisher = ConversationLogEventPublisher::new(logger.clone());

        publisher.publish(AppEvent::QuorumResult(Box::new(sample_payload())));

        let events = logger.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let (event_type, payload) = &events[0];
        assert_eq!(event_type, "quorum_result");
        assert_eq!(payload["api_version"], 1);
        assert_eq!(payload["topic"], "action_review");
        assert_eq!(payload["target"]["task_id"], "task-1");
        assert_eq!(payload["votes"][0]["verdict"], "approve");
        assert_eq!(payload["votes"][2]["verdict"], "model_error");
    }

    #[test]
    fn test_conversation_log_publisher_emits_agent_status_changed() {
        let logger = Arc::new(RecordingLogger {
            events: Mutex::new(Vec::new()),
        });
        let publisher = ConversationLogEventPublisher::new(logger.clone());

        publisher.publish(AppEvent::AgentStatusChanged(AgentStatus::blocked(
            "HiL: プラン承認待ち",
        )));

        let events = logger.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let (event_type, payload) = &events[0];
        assert_eq!(event_type, "agent_status_changed");
        assert_eq!(payload["state"], "blocked");
        assert_eq!(payload["detail"], "HiL: プラン承認待ち");
    }

    struct RecordingScriptEngine {
        events: Mutex<Vec<(ScriptEventType, ScriptEventData)>>,
        available: bool,
    }

    impl ScriptingEnginePort for RecordingScriptEngine {
        fn emit_event(
            &self,
            event: ScriptEventType,
            data: ScriptEventData,
        ) -> Result<
            super::super::scripting_engine::EventOutcome,
            super::super::scripting_engine::ScriptError,
        > {
            self.events.lock().unwrap().push((event, data));
            Ok(super::super::scripting_engine::EventOutcome::Continue)
        }

        fn load_script(
            &self,
            _path: &std::path::Path,
        ) -> Result<(), super::super::scripting_engine::ScriptError> {
            Ok(())
        }

        fn is_available(&self) -> bool {
            self.available
        }

        fn registered_keymaps(
            &self,
        ) -> Vec<(String, String, super::super::scripting_engine::KeymapAction)> {
            Vec::new()
        }

        fn execute_callback(
            &self,
            _callback_id: u64,
        ) -> Result<(), super::super::scripting_engine::ScriptError> {
            Ok(())
        }
    }

    #[test]
    fn test_script_publisher_emits_quorum_result() {
        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        let publisher = ScriptEventPublisher::new(engine.clone());

        publisher.publish(AppEvent::QuorumResult(Box::new(sample_payload())));

        let events = engine.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let (event_type, data) = &events[0];
        assert_eq!(*event_type, ScriptEventType::QuorumResult);
        assert_eq!(
            data.fields().get("topic"),
            Some(&ScriptValue::String("action_review".into()))
        );
        assert_eq!(
            data.fields().get("approved"),
            Some(&ScriptValue::Boolean(false))
        );
        assert_eq!(
            data.fields().get("approve_count"),
            Some(&ScriptValue::Integer(1))
        );
        // Correlation fields: a plugin must be able to tell which
        // task / tool this verdict belongs to
        assert_eq!(
            data.fields().get("api_version"),
            Some(&ScriptValue::Integer(1))
        );
        assert_eq!(
            data.fields().get("rule"),
            Some(&ScriptValue::String("majority".into()))
        );
        assert_eq!(
            data.fields().get("task_id"),
            Some(&ScriptValue::String("task-1".into()))
        );
        assert_eq!(
            data.fields().get("tool"),
            Some(&ScriptValue::String("run_command".into()))
        );
        assert_eq!(
            data.fields().get("feedback"),
            Some(&ScriptValue::String("model-b: Risky".into()))
        );
        let votes_json = match data.fields().get("votes_json") {
            Some(ScriptValue::String(s)) => s,
            other => panic!("votes_json missing: {:?}", other),
        };
        let votes: serde_json::Value = serde_json::from_str(votes_json).unwrap();
        assert_eq!(votes[2]["verdict"], "model_error");
    }

    #[test]
    fn test_script_publisher_nil_target_fields_without_target() {
        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        let publisher = ScriptEventPublisher::new(engine.clone());

        let result = VoteResult::from_votes(vec![Vote::approve("m", "ok")]);
        let payload = QuorumResultPayload::new(QuorumTopic::PlanReview, None, &result);
        publisher.publish(AppEvent::QuorumResult(Box::new(payload)));

        let events = engine.events.lock().unwrap();
        let (_, data) = &events[0];
        assert_eq!(data.fields().get("task_id"), Some(&ScriptValue::Nil));
        assert_eq!(data.fields().get("tool"), Some(&ScriptValue::Nil));
        assert_eq!(data.fields().get("feedback"), Some(&ScriptValue::Nil));
        // No quorum floor outside pr_review (#339)
        assert_eq!(data.fields().get("quorum_met"), Some(&ScriptValue::Nil));
        // No review tools outside pr_review (#388), nor their names (#402)
        assert_eq!(data.fields().get("review_tools"), Some(&ScriptValue::Nil));
        assert_eq!(
            data.fields().get("review_tool_names_json"),
            Some(&ScriptValue::Nil)
        );
    }

    // #388: a pr_review reaches Lua and the JSONL log with `review_tools`
    // set to the tools its voting models were given, for both values; #402:
    // with the names of those tools, in their order (Lua gets them as the
    // JSON string `review_tool_names_json`, as it gets `votes_json`).
    #[test]
    fn test_publishers_emit_review_tools_for_pr_review() {
        use quorum_domain::quorum::ReviewTools;

        for (tools, names, expected, expected_names) in [
            (ReviewTools::None, vec![], "none", "[]"),
            (
                ReviewTools::Read,
                vec![
                    "read_file".to_string(),
                    "list_dir".to_string(),
                    "glob_search".to_string(),
                    "grep_search".to_string(),
                ],
                "read",
                r#"["read_file","list_dir","glob_search","grep_search"]"#,
            ),
        ] {
            let engine = Arc::new(RecordingScriptEngine {
                events: Mutex::new(Vec::new()),
                available: true,
            });
            let logger = Arc::new(RecordingLogger {
                events: Mutex::new(Vec::new()),
            });
            let result = VoteResult::from_votes(vec![Vote::approve("model-a", "OK")]);
            let payload = QuorumResultPayload::new(QuorumTopic::PrReview, None, &result)
                .with_quorum_met(true)
                .with_review_tools(tools, names);

            ScriptEventPublisher::new(engine.clone())
                .publish(AppEvent::QuorumResult(Box::new(payload.clone())));
            ConversationLogEventPublisher::new(logger.clone())
                .publish(AppEvent::QuorumResult(Box::new(payload)));

            let events = engine.events.lock().unwrap();
            let (_, data) = &events[0];
            assert_eq!(
                data.fields().get("review_tools"),
                Some(&ScriptValue::String(expected.into()))
            );
            assert_eq!(
                data.fields().get("review_tool_names_json"),
                Some(&ScriptValue::String(expected_names.into()))
            );
            let logged = logger.events.lock().unwrap();
            assert_eq!(logged[0].1["review_tools"], expected);
            assert_eq!(
                logged[0].1["review_tool_names"],
                serde_json::from_str::<serde_json::Value>(expected_names).unwrap()
            );
        }
    }

    // #339: a pr_review where only 1 of 3 configured models cast a vote —
    // and that vote approves — must reach Lua as `quorum_met = false`, so a
    // plugin can tell it apart from a rejection (both have approved = false).
    #[test]
    fn test_script_publisher_emits_quorum_met_false_for_pr_review_below_floor() {
        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        let publisher = ScriptEventPublisher::new(engine.clone());

        let result = VoteResult::from_votes(vec![
            Vote::approve("model-a", "OK"),
            Vote::model_error("model-b", "unavailable"),
            Vote::model_error("model-c", "unavailable"),
        ]);
        let payload =
            QuorumResultPayload::new(QuorumTopic::PrReview, None, &result).with_quorum_met(false);
        publisher.publish(AppEvent::QuorumResult(Box::new(payload)));

        let events = engine.events.lock().unwrap();
        let (_, data) = &events[0];
        assert_eq!(
            data.fields().get("topic"),
            Some(&ScriptValue::String("pr_review".into()))
        );
        assert_eq!(
            data.fields().get("approved"),
            Some(&ScriptValue::Boolean(false))
        );
        assert_eq!(
            data.fields().get("approve_count"),
            Some(&ScriptValue::Integer(1))
        );
        assert_eq!(
            data.fields().get("quorum_met"),
            Some(&ScriptValue::Boolean(false))
        );
    }

    // #340: a `review` response without a verdict line reaches Lua as a
    // `no_verdict` vote in `votes_json`, counted in neither approve_count
    // nor reject_count, and reaches the JSONL log with the same verdict.
    #[test]
    fn test_publishers_emit_no_verdict_vote_outside_counts() {
        let result = VoteResult::from_votes(vec![
            Vote::approve("model-a", "OK"),
            Vote::reject("model-b", "Risky"),
            Vote::no_verdict("model-c", "Let me check the repo first."),
        ]);
        let payload =
            QuorumResultPayload::new(QuorumTopic::PrReview, None, &result).with_quorum_met(true);

        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        ScriptEventPublisher::new(engine.clone())
            .publish(AppEvent::QuorumResult(Box::new(payload.clone())));
        let events = engine.events.lock().unwrap();
        let (_, data) = &events[0];
        assert_eq!(
            data.fields().get("approve_count"),
            Some(&ScriptValue::Integer(1))
        );
        assert_eq!(
            data.fields().get("reject_count"),
            Some(&ScriptValue::Integer(1))
        );
        let votes_json = match data.fields().get("votes_json") {
            Some(ScriptValue::String(s)) => s.clone(),
            other => panic!("votes_json missing: {:?}", other),
        };
        let votes: serde_json::Value = serde_json::from_str(&votes_json).unwrap();
        assert_eq!(votes[2]["verdict"], "no_verdict");
        assert_eq!(votes[2]["reasoning"], "Let me check the repo first.");

        let logger = Arc::new(RecordingLogger {
            events: Mutex::new(Vec::new()),
        });
        ConversationLogEventPublisher::new(logger.clone())
            .publish(AppEvent::QuorumResult(Box::new(payload)));
        let logged = logger.events.lock().unwrap();
        let (event_type, logged_payload) = &logged[0];
        assert_eq!(event_type, "quorum_result");
        assert_eq!(logged_payload["votes"][2]["verdict"], "no_verdict");
    }

    // #396: the tool report of a vote with read tools reaches Lua
    // `votes_json` and the JSONL log in the shape of the stdout JSON, and a
    // vote without tools has no `tool_report` key in either.
    #[test]
    fn test_publishers_emit_tool_report_of_a_vote_with_read_tools() {
        use quorum_domain::quorum::{ToolCallRecord, ToolCallStatus, VoteEnding, VoteToolReport};

        let report = VoteToolReport::new(
            VoteEnding::Final,
            vec![ToolCallRecord {
                path: Some("src/lib.rs".to_string()),
                ..ToolCallRecord::new("read_file", ToolCallStatus::Ok)
            }],
        );
        let result = VoteResult::from_votes(vec![
            Vote::approve("model-a", "OK").with_tool_report(report),
            Vote::approve("model-b", "OK"),
        ]);
        let payload =
            QuorumResultPayload::new(QuorumTopic::PrReview, None, &result).with_quorum_met(true);
        let expected = serde_json::json!({
            "ending": "final",
            "executed": 1,
            "after_limit": 0,
            "not_available": 0,
            "calls": [{"tool": "read_file", "path": "src/lib.rs", "status": "ok"}]
        });

        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        ScriptEventPublisher::new(engine.clone())
            .publish(AppEvent::QuorumResult(Box::new(payload.clone())));
        let events = engine.events.lock().unwrap();
        let (_, data) = &events[0];
        let votes_json = match data.fields().get("votes_json") {
            Some(ScriptValue::String(s)) => s.clone(),
            other => panic!("votes_json missing: {:?}", other),
        };
        let votes: serde_json::Value = serde_json::from_str(&votes_json).unwrap();
        assert_eq!(votes[0]["tool_report"], expected);
        assert!(votes[1].get("tool_report").is_none());

        let logger = Arc::new(RecordingLogger {
            events: Mutex::new(Vec::new()),
        });
        ConversationLogEventPublisher::new(logger.clone())
            .publish(AppEvent::QuorumResult(Box::new(payload)));
        let logged = logger.events.lock().unwrap();
        assert_eq!(logged[0].1["votes"][0]["tool_report"], expected);
        assert!(logged[0].1["votes"][1].get("tool_report").is_none());
    }

    #[test]
    fn test_script_publisher_emits_quorum_met_true_for_pr_review_with_quorum() {
        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        let publisher = ScriptEventPublisher::new(engine.clone());

        let result = VoteResult::from_votes(vec![
            Vote::reject("model-a", "Missing tests"),
            Vote::reject("model-b", "Risky"),
            Vote::model_error("model-c", "unavailable"),
        ]);
        let payload =
            QuorumResultPayload::new(QuorumTopic::PrReview, None, &result).with_quorum_met(true);
        publisher.publish(AppEvent::QuorumResult(Box::new(payload)));

        let events = engine.events.lock().unwrap();
        let (_, data) = &events[0];
        assert_eq!(
            data.fields().get("approved"),
            Some(&ScriptValue::Boolean(false))
        );
        assert_eq!(
            data.fields().get("quorum_met"),
            Some(&ScriptValue::Boolean(true))
        );
    }

    #[test]
    fn test_script_publisher_is_noop_for_agent_status_changed() {
        // No Lua hook yet (#309 Phase 1+2 scope) — must not emit or panic.
        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: true,
        });
        let publisher = ScriptEventPublisher::new(engine.clone());

        publisher.publish(AppEvent::AgentStatusChanged(AgentStatus::Working(None)));

        assert!(engine.events.lock().unwrap().is_empty());
    }

    #[test]
    fn test_script_publisher_skips_unavailable_engine() {
        let engine = Arc::new(RecordingScriptEngine {
            events: Mutex::new(Vec::new()),
            available: false,
        });
        let publisher = ScriptEventPublisher::new(engine.clone());

        publisher.publish(AppEvent::QuorumResult(Box::new(sample_payload())));

        assert!(engine.events.lock().unwrap().is_empty());
    }

    #[test]
    fn test_composite_fans_out() {
        let a = Arc::new(RecordingEventPublisher::new());
        let b = Arc::new(RecordingEventPublisher::new());
        let composite =
            CompositeEventPublisher::new(vec![a.clone() as Arc<dyn EventPublisher>, b.clone()]);

        composite.publish(AppEvent::QuorumResult(Box::new(sample_payload())));

        assert_eq!(a.events.lock().unwrap().len(), 1);
        assert_eq!(b.events.lock().unwrap().len(), 1);
    }
}
