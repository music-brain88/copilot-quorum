//! Domain layer for copilot-quorum
//!
//! This crate contains the core business logic, entities, and value objects.
//! It has no dependencies on infrastructure or presentation concerns.
//!
//! # Core Concepts
//!
//! ## Quorum
//!
//! Quorum is the central concept in copilot-quorum, inspired by distributed systems:
//!
//! - **Quorum Discussion**: Multiple models participate in equal discussion
//! - **Quorum Consensus**: Voting-based approval/rejection for plans and actions
//!
//! ## Solo / Ensemble (ConsensusLevel)
//!
//! - **Solo** (default): Single model driven, quick execution
//! - **Ensemble**: Multi-model driven, for complex decisions

pub mod agent;
pub mod config;
pub mod context;
pub mod core;
pub mod interaction;
pub mod orchestration;
pub mod prompt;
pub mod providers;
pub mod quorum;
pub mod scripting;
pub mod session;
pub mod tool;
pub mod util;

// Re-export commonly used types
pub use agent::{
    agent_policy::{AgentPolicy, HilAction},
    entities::{
        AgentPhase, AgentState, EnsemblePlanResult, HilMode, HumanDecision, Plan, PlanCandidate,
        ReviewRound, Task, TaskStatus,
    },
    model_config::ModelConfig,
    status::AgentStatus,
    tool_execution::{ToolExecution, ToolExecutionId, ToolExecutionState},
    validation::{ConfigIssue, ConfigIssueCode, Severity},
    value_objects::{AgentContext, AgentId, TaskId, TaskResult, Thought, ThoughtType},
};
pub use config::{
    ConfigKeyInfo, Mutability, OutputFormat, SupervisorReporterMode, known_keys, lookup_key,
};
pub use context::{
    ContextBudget, ContextMode, KnownContextFile, LoadedContextFile, ProjectContext,
    ResourceReference, TaskResultBuffer, USER_GLOBAL_INSTRUCTIONS_HEADING, extract_references,
};
pub use core::{error::DomainError, model::Model, question::Question};
pub use interaction::{
    DEFAULT_MAX_NESTING_DEPTH, Interaction, InteractionForm, InteractionId, InteractionResult,
    InteractionTree, SpawnError,
};
pub use orchestration::{
    entities::{Phase, QuorumRun},
    mode::{ConsensusLevel, PlanningApproach},
    scope::PhaseScope,
    session_mode::SessionMode,
    strategy::{DebateConfig, DebateIntensity, OrchestrationStrategy},
    stream_context::StreamContext,
    value_objects::{ModelResponse, PeerReview, QuorumResult, SynthesisResult},
};
pub use prompt::{AgentPromptTemplate, DebatePromptTemplate, PromptTemplate, ReviewPromptTemplate};
pub use providers::{
    AnthropicProviderConfig, BedrockProviderConfig, OpenAiProviderConfig, ProviderConfig,
};
pub use scripting::{ScriptEventData, ScriptEventType, ScriptValue};
pub use session::{
    entities::Message,
    repository::LlmSessionRepository,
    response::{ContentBlock, LlmResponse, StopReason},
    stream::StreamEvent,
};
pub use tool::{
    detection::looks_like_tool_call_json,
    entities::{
        RiskLevel, ToolCall, ToolDefinition, ToolParameter, ToolSpec, classify_command_risk,
    },
    traits::{DefaultToolValidator, ToolValidator},
    value_objects::{ErrorCategory, ToolError, ToolResult, ToolResultMetadata},
};

// Re-export quorum types
pub use quorum::{
    ConsensusOutcome, ConsensusRound, Objection, ObjectionLedger, ObjectionSeverity,
    ObjectionStatus, QUORUM_RESULT_API_VERSION, QUORUM_RESULT_EVENT_TYPE, QuorumResultPayload,
    QuorumRule, QuorumTarget, QuorumTopic, Vote, VoteResult, VoteVerdict,
    parse_final_review_response, parse_vote_score,
};

// Re-export plan parser
pub use agent::plan_parser::{extract_plan_from_response, parse_plan, parse_plan_json};
