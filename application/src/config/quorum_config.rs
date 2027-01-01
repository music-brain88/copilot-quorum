//! Quorum configuration container.
//!
//! [`QuorumConfig`] groups the split configuration types into a single
//! container that buffer controllers hold for child buffer spawning.
//!
//! # Design
//!
//! Use Cases receive only the config slices they need (honest type signatures).
//! Buffer Controllers hold the full `QuorumConfig` for propagation to child buffers.
//!
//! All configuration types are runtime-mutable via [`ConfigAccessorPort`]
//! (Lua `quorum.config` API and TUI `:config set` commands).
//!
//! # Buffer Necessity Map
//!
//! | Type | Agent | Ask | Discuss |
//! |------|-------|-----|---------|
//! | `SessionMode` | Yes | No (Solo fixed) | Yes |
//! | `ModelConfig` | Yes | Yes | Yes |
//! | `AgentPolicy` | Yes | No | No |
//! | `ExecutionParams` | Yes | Yes | No |

use crate::config::ExecutionParams;
use crate::ports::config_accessor::{ConfigAccessError, ConfigAccessorPort, ConfigValue};
use crate::use_cases::run_agent::RunAgentInput;
use crate::use_cases::run_ask::RunAskInput;
use crate::use_cases::run_quorum::RunQuorumInput;
use crate::use_cases::run_review::{
    DEFAULT_REVIEW_MAX_TOOL_TURNS, DEFAULT_REVIEW_SYNTHESIS_TIMEOUT_SECS,
    DEFAULT_REVIEW_VOTE_TIMEOUT_SECS,
};
use quorum_domain::agent::validation::{ConfigIssue, Severity};
use quorum_domain::config::config_key::lookup_key;
use quorum_domain::prompt::{RESPONSE_STYLE_MAX_CHARS, normalize_response_style};
use quorum_domain::quorum::{ReviewQuorum, ReviewTools};
use quorum_domain::{
    AgentPolicy, ConsensusLevel, DebateConfig, DebateIntensity, HilMode, Model, ModelConfig,
    OrchestrationStrategy, OutputFormat, PhaseScope, ProviderConfig, SessionMode,
    SupervisorReporterMode,
};
use std::time::Duration;

/// Configuration container for buffer controllers.
///
/// Groups configuration types and provides:
/// - Mutable accessors for all config via [`ConfigAccessorPort`]
/// - Factory methods to build Use Case inputs (`to_agent_input()`, `to_quorum_input()`)
#[derive(Debug, Clone)]
pub struct QuorumConfig {
    mode: SessionMode,
    models: ModelConfig,
    policy: AgentPolicy,
    execution: ExecutionParams,
    // Persisted independently of `mode.strategy` so `debate.*` settings
    // survive round-trips through `agent.strategy` (quorum <-> debate, #325)
    // instead of being reset to `DebateConfig::default()` every switch.
    debate_config: DebateConfig,
    output_format: OutputFormat,
    color: bool,
    show_progress: bool,
    history_file: Option<String>,
    provider_config: ProviderConfig,
    // TUI input settings
    tui_submit_key: String,
    tui_newline_key: String,
    tui_editor_key: String,
    tui_editor_action: String,
    tui_max_input_height: u16,
    tui_dynamic_height: bool,
    tui_context_header: bool,
    // TUI layout settings
    tui_layout_preset: String,
    tui_flex_threshold: u16,
    // Supervisor reporting (Issue #309)
    supervisor_reporter: SupervisorReporterMode,
    // Headless `review` quorum floor (Issue #339)
    review_quorum: ReviewQuorum,
    // Tools the headless `review`'s voting models may use (Issue #388)
    review_tools: ReviewTools,
    // Tool turn limit of a headless `review` vote with read tools (Issue #388)
    review_max_tool_turns: usize,
    // Seconds a headless `review` waits for the votes / the moderator
    // (Issue #405); at least 1, no "unlimited"
    review_vote_timeout_secs: u64,
    review_synthesis_timeout_secs: u64,
    // How models write their responses, appended to every session's system
    // prompt (Issue #353). Stored trimmed; empty means "no style".
    response_style: String,
}

impl Default for QuorumConfig {
    fn default() -> Self {
        Self {
            mode: SessionMode::default(),
            models: ModelConfig::default(),
            policy: AgentPolicy::default(),
            execution: ExecutionParams::default(),
            debate_config: DebateConfig::default(),
            output_format: OutputFormat::default(),
            color: true,
            show_progress: true,
            history_file: None,
            provider_config: ProviderConfig::default(),
            tui_submit_key: "enter".to_string(),
            tui_newline_key: "shift+enter".to_string(),
            tui_editor_key: "I".to_string(),
            tui_editor_action: "return_to_insert".to_string(),
            tui_max_input_height: 10,
            tui_dynamic_height: true,
            tui_context_header: true,
            tui_layout_preset: "default".to_string(),
            tui_flex_threshold: 120,
            supervisor_reporter: SupervisorReporterMode::default(),
            review_quorum: ReviewQuorum::default(),
            review_tools: ReviewTools::default(),
            review_max_tool_turns: DEFAULT_REVIEW_MAX_TOOL_TURNS,
            review_vote_timeout_secs: DEFAULT_REVIEW_VOTE_TIMEOUT_SECS,
            review_synthesis_timeout_secs: DEFAULT_REVIEW_SYNTHESIS_TIMEOUT_SECS,
            response_style: String::new(),
        }
    }
}

impl QuorumConfig {
    /// Create a new QuorumConfig from the four split types.
    pub fn new(
        mode: SessionMode,
        models: ModelConfig,
        policy: AgentPolicy,
        execution: ExecutionParams,
    ) -> Self {
        Self {
            mode,
            models,
            policy,
            execution,
            debate_config: DebateConfig::default(),
            output_format: OutputFormat::default(),
            color: true,
            show_progress: true,
            history_file: None,
            provider_config: ProviderConfig::default(),
            tui_submit_key: "enter".to_string(),
            tui_newline_key: "shift+enter".to_string(),
            tui_editor_key: "I".to_string(),
            tui_editor_action: "return_to_insert".to_string(),
            tui_max_input_height: 10,
            tui_dynamic_height: true,
            tui_context_header: true,
            tui_layout_preset: "default".to_string(),
            tui_flex_threshold: 120,
            supervisor_reporter: SupervisorReporterMode::default(),
            review_quorum: ReviewQuorum::default(),
            review_tools: ReviewTools::default(),
            review_max_tool_turns: DEFAULT_REVIEW_MAX_TOOL_TURNS,
            review_vote_timeout_secs: DEFAULT_REVIEW_VOTE_TIMEOUT_SECS,
            review_synthesis_timeout_secs: DEFAULT_REVIEW_SYNTHESIS_TIMEOUT_SECS,
            response_style: String::new(),
        }
    }

    // ==================== Accessors ====================

    /// Runtime-mutable orchestration mode (read-only).
    pub fn mode(&self) -> &SessionMode {
        &self.mode
    }

    /// Runtime-mutable orchestration mode (mutable for TUI commands).
    pub fn mode_mut(&mut self) -> &mut SessionMode {
        &mut self.mode
    }

    /// Role-based model configuration.
    pub fn models(&self) -> &ModelConfig {
        &self.models
    }

    /// Mutable access to model configuration.
    pub fn models_mut(&mut self) -> &mut ModelConfig {
        &mut self.models
    }

    /// Debate strategy roster/parameters (`debate.*` config keys, #325).
    /// Persisted independently of `mode.strategy` — see [`Self::use_debate_strategy`].
    pub fn debate_config(&self) -> &DebateConfig {
        &self.debate_config
    }

    /// Mutable access to debate strategy configuration.
    pub fn debate_config_mut(&mut self) -> &mut DebateConfig {
        &mut self.debate_config
    }

    /// Switch the active orchestration strategy to Quorum.
    pub fn use_quorum_strategy(&mut self) {
        self.mode.strategy = OrchestrationStrategy::default();
    }

    /// Switch the active orchestration strategy to Debate, carrying over the
    /// persisted `debate_config` rather than resetting to
    /// `DebateConfig::default()` — so `debate.*` settings survive a
    /// quorum -> debate -> quorum -> debate round-trip (#325).
    pub fn use_debate_strategy(&mut self) {
        self.mode.strategy = OrchestrationStrategy::Debate(self.debate_config.clone());
    }

    /// Mirrors `self.debate_config` into `self.mode.strategy` when Debate is
    /// already active, so a `debate.*` setter takes effect immediately
    /// without requiring `agent.strategy` to be re-set.
    fn sync_debate_strategy(&mut self) {
        if matches!(self.mode.strategy, OrchestrationStrategy::Debate(_)) {
            self.mode.strategy = OrchestrationStrategy::Debate(self.debate_config.clone());
        }
    }

    /// Agent behavioral policy.
    pub fn policy(&self) -> &AgentPolicy {
        &self.policy
    }

    /// Mutable access to agent policy.
    pub fn policy_mut(&mut self) -> &mut AgentPolicy {
        &mut self.policy
    }

    /// Execution loop control parameters.
    pub fn execution(&self) -> &ExecutionParams {
        &self.execution
    }

    /// Mutable access to execution parameters.
    pub fn execution_mut(&mut self) -> &mut ExecutionParams {
        &mut self.execution
    }

    /// Output format.
    pub fn output_format(&self) -> OutputFormat {
        self.output_format
    }

    /// Whether colored output is enabled.
    pub fn color(&self) -> bool {
        self.color
    }

    /// Whether progress indicators are shown.
    pub fn show_progress(&self) -> bool {
        self.show_progress
    }

    /// Path to REPL history file.
    pub fn history_file(&self) -> Option<&str> {
        self.history_file.as_deref()
    }

    /// Provider configuration (read-only).
    pub fn provider_config(&self) -> &ProviderConfig {
        &self.provider_config
    }

    /// Supervisor status reporting policy (`auto` | `none`; see Issue #309).
    /// Whether a reporting backend actually activates under `auto` is up to
    /// the concrete adapter (e.g. it may require a supervisor env var).
    pub fn supervisor_reporter(&self) -> SupervisorReporterMode {
        self.supervisor_reporter
    }

    /// Quorum floor for the headless `review` subcommand (`majority` | `all`;
    /// see Issue #339). Agent plan/action reviews do not use it.
    pub fn review_quorum(&self) -> ReviewQuorum {
        self.review_quorum
    }

    /// Tools the headless `review` subcommand's voting models may use
    /// (`none` | `read`; see Issue #388). The moderator never gets tools, and
    /// agent plan/action reviews do not use it.
    pub fn review_tools(&self) -> ReviewTools {
        self.review_tools
    }

    /// Tool turn limit of each headless `review` vote with
    /// `review.tools = read` (at least 1; see Issue #388). Unused when
    /// `review.tools` is `none`.
    pub fn review_max_tool_turns(&self) -> usize {
        self.review_max_tool_turns
    }

    /// How long the headless `review` waits for the votes
    /// (`review.vote_timeout_secs`, at least 1 second; see Issue #405).
    pub fn review_vote_timeout(&self) -> Duration {
        Duration::from_secs(self.review_vote_timeout_secs)
    }

    /// How long the headless `review` waits for the moderator
    /// (`review.synthesis_timeout_secs`, at least 1 second; see Issue #405).
    pub fn review_synthesis_timeout(&self) -> Duration {
        Duration::from_secs(self.review_synthesis_timeout_secs)
    }

    /// How models should write their responses (language and tone), or
    /// `None` when `response.style` is empty (Issue #353).
    ///
    /// `ResponseStyleGateway` appends it to the system prompt of every
    /// session it creates.
    pub fn response_style(&self) -> Option<&str> {
        normalize_response_style(&self.response_style)
    }

    /// Provider configuration (mutable).
    pub fn provider_config_mut(&mut self) -> &mut ProviderConfig {
        &mut self.provider_config
    }

    // ---- TUI input settings ----

    pub fn tui_submit_key(&self) -> &str {
        &self.tui_submit_key
    }

    pub fn tui_newline_key(&self) -> &str {
        &self.tui_newline_key
    }

    pub fn tui_editor_key(&self) -> &str {
        &self.tui_editor_key
    }

    pub fn tui_editor_action(&self) -> &str {
        &self.tui_editor_action
    }

    pub fn tui_max_input_height(&self) -> u16 {
        self.tui_max_input_height
    }

    pub fn tui_dynamic_height(&self) -> bool {
        self.tui_dynamic_height
    }

    pub fn tui_context_header(&self) -> bool {
        self.tui_context_header
    }

    // ---- TUI layout settings ----

    pub fn tui_layout_preset(&self) -> &str {
        &self.tui_layout_preset
    }

    pub fn tui_flex_threshold(&self) -> u16 {
        self.tui_flex_threshold
    }

    // ==================== Builder Methods (init-time) ====================

    /// Set the working directory.
    pub fn with_working_dir(mut self, dir: impl Into<String>) -> Self {
        self.execution = self.execution.with_working_dir(dir);
        self
    }

    /// Enable final review.
    pub fn with_final_review(mut self) -> Self {
        self.policy = self.policy.with_require_final_review(true);
        self
    }

    /// Set the consensus level.
    pub fn with_consensus_level(mut self, level: ConsensusLevel) -> Self {
        self.mode = self.mode.with_consensus_level(level);
        self
    }

    /// Set the output format.
    pub fn with_output_format(mut self, format: OutputFormat) -> Self {
        self.output_format = format;
        self
    }

    /// Set color output.
    pub fn with_color(mut self, color: bool) -> Self {
        self.color = color;
        self
    }

    /// Set progress display.
    pub fn with_show_progress(mut self, show: bool) -> Self {
        self.show_progress = show;
        self
    }

    /// Set history file path.
    pub fn with_history_file(mut self, path: Option<String>) -> Self {
        self.history_file = path;
        self
    }

    /// Set provider configuration.
    pub fn with_provider_config(mut self, config: ProviderConfig) -> Self {
        self.provider_config = config;
        self
    }

    // ==================== Validation ====================

    /// Validate the configuration combination.
    ///
    /// Delegates to [`SessionMode::validate_combination()`].
    pub fn validate(&self) -> Vec<ConfigIssue> {
        self.mode.validate_combination()
    }

    /// Check whether any issues are errors (i.e. fatal).
    pub fn has_errors(issues: &[ConfigIssue]) -> bool {
        issues.iter().any(|i| i.severity == Severity::Error)
    }

    // ==================== Use Case Input Factories ====================

    /// Build a [`RunAgentInput`] from this config and a user request.
    pub fn to_agent_input(&self, request: impl Into<String>) -> RunAgentInput {
        RunAgentInput::new(
            request,
            self.mode.clone(),
            self.models.clone(),
            self.policy.clone(),
            self.execution.clone(),
        )
    }

    /// Build a [`RunAskInput`] for a lightweight Q&A interaction.
    ///
    /// Uses `ask` model and execution params (for `max_tool_turns`).
    /// Ask is always Solo — no `SessionMode` or `AgentPolicy` needed.
    pub fn to_ask_input(&self, query: impl Into<String>) -> RunAskInput {
        RunAskInput::new(query, self.models.clone(), self.execution.clone())
    }

    /// Build a [`RunQuorumInput`] for an ad-hoc quorum discussion.
    ///
    /// Uses `participants` models for discussion and `moderator` for synthesis.
    /// Carries `mode.strategy` along so `RunQuorumUseCase` can dispatch between
    /// Quorum and Debate.
    pub fn to_quorum_input(&self, question: impl Into<String>) -> RunQuorumInput {
        let question_str: String = question.into();
        RunQuorumInput::new(question_str, self.models.clone())
            .with_strategy(self.mode.strategy.clone())
            .with_hil_mode(self.policy.hil_mode)
    }
}

impl ConfigAccessorPort for QuorumConfig {
    fn config_get(&self, key: &str) -> Result<ConfigValue, ConfigAccessError> {
        match key {
            // ---- agent.* ----
            "agent.consensus_level" => {
                Ok(ConfigValue::String(self.mode.consensus_level.to_string()))
            }
            "agent.phase_scope" => Ok(ConfigValue::String(self.mode.phase_scope.to_string())),
            "agent.strategy" => {
                let name = match &self.mode.strategy {
                    OrchestrationStrategy::Quorum(_) => "quorum",
                    OrchestrationStrategy::Debate(_) => "debate",
                };
                Ok(ConfigValue::String(name.to_string()))
            }
            "agent.hil_mode" => Ok(ConfigValue::String(self.policy.hil_mode.to_string())),
            "agent.max_plan_revisions" => {
                Ok(ConfigValue::Integer(self.policy.max_plan_revisions as i64))
            }
            // ---- debate.* ----
            "debate.models" => Ok(ConfigValue::StringList(
                self.debate_config
                    .models
                    .iter()
                    .map(|m| m.to_string())
                    .collect(),
            )),
            "debate.max_rounds" => Ok(ConfigValue::Integer(self.debate_config.max_rounds as i64)),
            "debate.intensity" => Ok(ConfigValue::String(
                self.debate_config.intensity.to_string(),
            )),
            "debate.allow_interjection" => {
                Ok(ConfigValue::Boolean(self.debate_config.allow_interjection))
            }
            // ---- models.* ----
            "models.exploration" => Ok(ConfigValue::String(self.models.exploration.to_string())),
            "models.decision" => Ok(ConfigValue::String(self.models.decision.to_string())),
            "models.review" => Ok(ConfigValue::StringList(
                self.models.review.iter().map(|m| m.to_string()).collect(),
            )),
            "models.participants" => Ok(ConfigValue::StringList(
                self.models
                    .participants
                    .iter()
                    .map(|m| m.to_string())
                    .collect(),
            )),
            "models.moderator" => Ok(ConfigValue::String(self.models.moderator.to_string())),
            "models.ask" => Ok(ConfigValue::String(self.models.ask.to_string())),
            // ---- execution.* ----
            "execution.max_iterations" => {
                Ok(ConfigValue::Integer(self.execution.max_iterations as i64))
            }
            "execution.max_tool_turns" => {
                Ok(ConfigValue::Integer(self.execution.max_tool_turns as i64))
            }
            // ---- output.* ----
            "output.format" => Ok(ConfigValue::String(self.output_format.to_string())),
            "output.color" => Ok(ConfigValue::Boolean(self.color)),
            // ---- repl.* ----
            "repl.show_progress" => Ok(ConfigValue::Boolean(self.show_progress)),
            "repl.history_file" => Ok(ConfigValue::String(
                self.history_file.clone().unwrap_or_default(),
            )),
            // ---- context_budget.* ----
            "context_budget.max_entry_bytes" => Ok(ConfigValue::Integer(
                self.execution.context_budget.max_entry_bytes() as i64,
            )),
            "context_budget.max_total_bytes" => Ok(ConfigValue::Integer(
                self.execution.context_budget.max_total_bytes() as i64,
            )),
            "context_budget.recent_full_count" => Ok(ConfigValue::Integer(
                self.execution.context_budget.recent_full_count() as i64,
            )),
            // ---- tui.input.* ----
            "tui.input.submit_key" => Ok(ConfigValue::String(self.tui_submit_key.clone())),
            "tui.input.newline_key" => Ok(ConfigValue::String(self.tui_newline_key.clone())),
            "tui.input.editor_key" => Ok(ConfigValue::String(self.tui_editor_key.clone())),
            "tui.input.editor_action" => Ok(ConfigValue::String(self.tui_editor_action.clone())),
            "tui.input.max_height" => Ok(ConfigValue::Integer(self.tui_max_input_height as i64)),
            "tui.input.dynamic_height" => Ok(ConfigValue::Boolean(self.tui_dynamic_height)),
            "tui.input.context_header" => Ok(ConfigValue::Boolean(self.tui_context_header)),
            // ---- tui.layout.* ----
            "tui.layout.preset" => Ok(ConfigValue::String(self.tui_layout_preset.clone())),
            "tui.layout.flex_threshold" => Ok(ConfigValue::Integer(self.tui_flex_threshold as i64)),
            // ---- supervisor.* ----
            "supervisor.reporter" => Ok(ConfigValue::String(self.supervisor_reporter.to_string())),
            // ---- review.* ----
            "review.quorum" => Ok(ConfigValue::String(self.review_quorum.to_string())),
            "review.tools" => Ok(ConfigValue::String(self.review_tools.to_string())),
            "review.max_tool_turns" => Ok(ConfigValue::Integer(self.review_max_tool_turns as i64)),
            "review.vote_timeout_secs" => {
                Ok(ConfigValue::Integer(self.review_vote_timeout_secs as i64))
            }
            "review.synthesis_timeout_secs" => Ok(ConfigValue::Integer(
                self.review_synthesis_timeout_secs as i64,
            )),
            // ---- response.* ----
            "response.style" => Ok(ConfigValue::String(self.response_style.clone())),
            // ---- context.* ----
            "context.home_claude_md" => {
                Ok(ConfigValue::Boolean(self.execution.include_home_claude_md))
            }
            _ => Err(ConfigAccessError::UnknownKey {
                key: key.to_string(),
            }),
        }
    }

    fn config_set(
        &mut self,
        key: &str,
        value: ConfigValue,
    ) -> Result<Vec<ConfigIssue>, ConfigAccessError> {
        // Check key exists (all keys are Mutable in Phase 1.5)
        let _info = lookup_key(key).ok_or_else(|| ConfigAccessError::UnknownKey {
            key: key.to_string(),
        })?;

        match key {
            // ---- agent.* (SessionMode + AgentPolicy) ----
            "agent.consensus_level" => {
                let s = extract_string(key, value)?;
                let level =
                    s.parse::<ConsensusLevel>()
                        .map_err(|e| ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: e,
                        })?;
                self.mode.consensus_level = level;
                Ok(self.mode.validate_combination())
            }
            "agent.phase_scope" => {
                let s = extract_string(key, value)?;
                let scope =
                    s.parse::<PhaseScope>()
                        .map_err(|e| ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: e,
                        })?;
                self.mode.phase_scope = scope;
                Ok(self.mode.validate_combination())
            }
            "agent.strategy" => {
                let s = extract_string(key, value)?;
                match s.to_lowercase().as_str() {
                    "quorum" => self.use_quorum_strategy(),
                    "debate" => self.use_debate_strategy(),
                    _ => {
                        return Err(ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: format!("unknown strategy '{}', valid: quorum, debate", s),
                        });
                    }
                }
                Ok(self.mode.validate_combination())
            }
            "agent.hil_mode" => {
                let s = extract_string(key, value)?;
                let mode = s
                    .parse::<HilMode>()
                    .map_err(|e| ConfigAccessError::InvalidValue {
                        key: key.to_string(),
                        message: e,
                    })?;
                self.policy.hil_mode = mode;
                Ok(vec![])
            }
            "agent.max_plan_revisions" => {
                let n = extract_positive_int(key, value)?;
                self.policy.max_plan_revisions = n;
                Ok(vec![])
            }
            // ---- debate.* (DebateConfig) ----
            "debate.models" => {
                let list = extract_string_list(key, value)?;
                self.debate_config.models = list
                    .into_iter()
                    .map(|s| s.parse::<Model>().unwrap())
                    .collect();
                self.sync_debate_strategy();
                Ok(vec![])
            }
            "debate.max_rounds" => {
                let n = extract_positive_int(key, value)?;
                self.debate_config.max_rounds = n;
                self.sync_debate_strategy();
                Ok(vec![])
            }
            "debate.intensity" => {
                let s = extract_string(key, value)?;
                let intensity =
                    s.parse::<DebateIntensity>()
                        .map_err(|e| ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: e,
                        })?;
                self.debate_config.intensity = intensity;
                self.sync_debate_strategy();
                Ok(vec![])
            }
            "debate.allow_interjection" => {
                let b = extract_bool(key, value)?;
                self.debate_config.allow_interjection = b;
                self.sync_debate_strategy();
                Ok(vec![])
            }
            // ---- models.* (ModelConfig) ----
            "models.exploration" => {
                let s = extract_string(key, value)?;
                self.models.exploration = s.parse::<Model>().unwrap();
                Ok(vec![])
            }
            "models.decision" => {
                let s = extract_string(key, value)?;
                self.models.decision = s.parse::<Model>().unwrap();
                Ok(vec![])
            }
            "models.review" => {
                let list = extract_string_list(key, value)?;
                self.models.review = list
                    .into_iter()
                    .map(|s| s.parse::<Model>().unwrap())
                    .collect();
                Ok(vec![])
            }
            "models.participants" => {
                let list = extract_string_list(key, value)?;
                self.models.participants = list
                    .into_iter()
                    .map(|s| s.parse::<Model>().unwrap())
                    .collect();
                Ok(vec![])
            }
            "models.moderator" => {
                let s = extract_string(key, value)?;
                self.models.moderator = s.parse::<Model>().unwrap();
                Ok(vec![])
            }
            "models.ask" => {
                let s = extract_string(key, value)?;
                self.models.ask = s.parse::<Model>().unwrap();
                Ok(vec![])
            }
            // ---- execution.* ----
            "execution.max_iterations" => {
                let n = extract_positive_int(key, value)?;
                self.execution.max_iterations = n;
                Ok(vec![])
            }
            "execution.max_tool_turns" => {
                let n = extract_positive_int(key, value)?;
                self.execution.max_tool_turns = n;
                Ok(vec![])
            }
            // ---- output.* ----
            "output.format" => {
                let s = extract_string(key, value)?;
                let format =
                    s.parse::<OutputFormat>()
                        .map_err(|e| ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: e,
                        })?;
                self.output_format = format;
                Ok(vec![])
            }
            "output.color" => {
                let b = extract_bool(key, value)?;
                self.color = b;
                Ok(vec![])
            }
            // ---- repl.* ----
            "repl.show_progress" => {
                let b = extract_bool(key, value)?;
                self.show_progress = b;
                Ok(vec![])
            }
            "repl.history_file" => {
                let s = extract_string(key, value)?;
                self.history_file = if s.is_empty() { None } else { Some(s) };
                Ok(vec![])
            }
            // ---- context_budget.* ----
            "context_budget.max_entry_bytes" => {
                let n = extract_positive_int(key, value)?;
                let budget = quorum_domain::ContextBudget::try_new(
                    n,
                    self.execution.context_budget.max_total_bytes(),
                    self.execution.context_budget.recent_full_count(),
                )
                .map_err(|errors| ConfigAccessError::InvalidValue {
                    key: key.to_string(),
                    message: errors.join("; "),
                })?;
                self.execution.context_budget = budget;
                Ok(vec![])
            }
            "context_budget.max_total_bytes" => {
                let n = extract_positive_int(key, value)?;
                let budget = quorum_domain::ContextBudget::try_new(
                    self.execution.context_budget.max_entry_bytes(),
                    n,
                    self.execution.context_budget.recent_full_count(),
                )
                .map_err(|errors| ConfigAccessError::InvalidValue {
                    key: key.to_string(),
                    message: errors.join("; "),
                })?;
                self.execution.context_budget = budget;
                Ok(vec![])
            }
            "context_budget.recent_full_count" => {
                let n = extract_positive_int(key, value)?;
                let budget = quorum_domain::ContextBudget::try_new(
                    self.execution.context_budget.max_entry_bytes(),
                    self.execution.context_budget.max_total_bytes(),
                    n,
                )
                .map_err(|errors| ConfigAccessError::InvalidValue {
                    key: key.to_string(),
                    message: errors.join("; "),
                })?;
                self.execution.context_budget = budget;
                Ok(vec![])
            }
            // ---- tui.input.* ----
            "tui.input.submit_key" => {
                let s = extract_string(key, value)?;
                self.tui_submit_key = s;
                Ok(vec![])
            }
            "tui.input.newline_key" => {
                let s = extract_string(key, value)?;
                self.tui_newline_key = s;
                Ok(vec![])
            }
            "tui.input.editor_key" => {
                let s = extract_string(key, value)?;
                self.tui_editor_key = s;
                Ok(vec![])
            }
            "tui.input.editor_action" => {
                let s = extract_string(key, value)?;
                match s.as_str() {
                    "return_to_insert" | "submit" => {
                        self.tui_editor_action = s;
                        Ok(vec![])
                    }
                    _ => Err(ConfigAccessError::InvalidValue {
                        key: key.to_string(),
                        message: format!(
                            "unknown editor_action '{}', valid: return_to_insert, submit",
                            s
                        ),
                    }),
                }
            }
            "tui.input.max_height" => {
                let n = extract_positive_int(key, value)?;
                self.tui_max_input_height = n as u16;
                Ok(vec![])
            }
            "tui.input.dynamic_height" => {
                let b = extract_bool(key, value)?;
                self.tui_dynamic_height = b;
                Ok(vec![])
            }
            "tui.input.context_header" => {
                let b = extract_bool(key, value)?;
                self.tui_context_header = b;
                Ok(vec![])
            }
            // ---- tui.layout.* ----
            "tui.layout.preset" => {
                let s = extract_string(key, value)?;
                match s.as_str() {
                    "default" | "minimal" | "wide" | "stacked" => {
                        self.tui_layout_preset = s;
                        Ok(vec![])
                    }
                    _ => Err(ConfigAccessError::InvalidValue {
                        key: key.to_string(),
                        message: format!(
                            "unknown preset '{}', valid: default, minimal, wide, stacked",
                            s
                        ),
                    }),
                }
            }
            "tui.layout.flex_threshold" => {
                let n = extract_positive_int(key, value)?;
                self.tui_flex_threshold = n as u16;
                Ok(vec![])
            }
            // ---- supervisor.* ----
            "supervisor.reporter" => {
                let s = extract_string(key, value)?;
                let mode = s.parse::<SupervisorReporterMode>().map_err(|e| {
                    ConfigAccessError::InvalidValue {
                        key: key.to_string(),
                        message: e,
                    }
                })?;
                self.supervisor_reporter = mode;
                Ok(vec![])
            }
            // ---- review.* ----
            "review.quorum" => {
                let s = extract_string(key, value)?;
                let quorum =
                    s.parse::<ReviewQuorum>()
                        .map_err(|e| ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: e,
                        })?;
                self.review_quorum = quorum;
                Ok(vec![])
            }
            "review.tools" => {
                let s = extract_string(key, value)?;
                let tools =
                    s.parse::<ReviewTools>()
                        .map_err(|e| ConfigAccessError::InvalidValue {
                            key: key.to_string(),
                            message: e,
                        })?;
                self.review_tools = tools;
                Ok(vec![])
            }
            "review.max_tool_turns" => {
                // 0 would stop every vote before its first tool call runs
                // (#388), so unlike `execution.max_tool_turns` the floor is 1.
                let n = extract_positive_int(key, value)?;
                if n == 0 {
                    return Err(ConfigAccessError::InvalidValue {
                        key: key.to_string(),
                        message: "value must be at least 1".to_string(),
                    });
                }
                self.review_max_tool_turns = n;
                Ok(vec![])
            }
            // A review always has a finite time limit (#405): no 0 for
            // "unlimited", and the floor is 1 second.
            "review.vote_timeout_secs" => {
                self.review_vote_timeout_secs = extract_timeout_secs(key, value)?;
                Ok(vec![])
            }
            "review.synthesis_timeout_secs" => {
                self.review_synthesis_timeout_secs = extract_timeout_secs(key, value)?;
                Ok(vec![])
            }
            // ---- response.* ----
            "response.style" => {
                let s = extract_string(key, value)?;
                let style = normalize_response_style(&s).unwrap_or("");
                let chars = style.chars().count();
                if chars > RESPONSE_STYLE_MAX_CHARS {
                    return Err(ConfigAccessError::InvalidValue {
                        key: key.to_string(),
                        message: format!(
                            "must be at most {} characters after trimming (got {})",
                            RESPONSE_STYLE_MAX_CHARS, chars
                        ),
                    });
                }
                self.response_style = style.to_string();
                Ok(vec![])
            }
            // ---- context.* ----
            "context.home_claude_md" => {
                let b = extract_bool(key, value)?;
                self.execution.include_home_claude_md = b;
                Ok(vec![])
            }
            _ => Err(ConfigAccessError::UnknownKey {
                key: key.to_string(),
            }),
        }
    }

    fn config_keys(&self) -> Vec<String> {
        quorum_domain::known_keys()
            .iter()
            .map(|k| k.key.to_string())
            .collect()
    }
}

// ==================== Value Extraction Helpers ====================

fn extract_string(key: &str, value: ConfigValue) -> Result<String, ConfigAccessError> {
    match value {
        ConfigValue::String(s) => Ok(s),
        _ => Err(ConfigAccessError::InvalidValue {
            key: key.to_string(),
            message: "expected a string value".to_string(),
        }),
    }
}

fn extract_bool(key: &str, value: ConfigValue) -> Result<bool, ConfigAccessError> {
    match value {
        ConfigValue::Boolean(b) => Ok(b),
        _ => Err(ConfigAccessError::InvalidValue {
            key: key.to_string(),
            message: "expected a boolean value".to_string(),
        }),
    }
}

fn extract_positive_int(key: &str, value: ConfigValue) -> Result<usize, ConfigAccessError> {
    match value {
        ConfigValue::Integer(n) if n >= 0 => Ok(n as usize),
        ConfigValue::Integer(_) => Err(ConfigAccessError::InvalidValue {
            key: key.to_string(),
            message: "value must be non-negative".to_string(),
        }),
        _ => Err(ConfigAccessError::InvalidValue {
            key: key.to_string(),
            message: "expected an integer value".to_string(),
        }),
    }
}

/// A review timeout in seconds (#405): an integer of at least 1.
fn extract_timeout_secs(key: &str, value: ConfigValue) -> Result<u64, ConfigAccessError> {
    let n = extract_positive_int(key, value)?;
    if n == 0 {
        return Err(ConfigAccessError::InvalidValue {
            key: key.to_string(),
            message: "value must be at least 1 (a review always has a time limit)".to_string(),
        });
    }
    Ok(n as u64)
}

fn extract_string_list(key: &str, value: ConfigValue) -> Result<Vec<String>, ConfigAccessError> {
    match value {
        ConfigValue::StringList(list) => Ok(list),
        _ => Err(ConfigAccessError::InvalidValue {
            key: key.to_string(),
            message: "expected a string list value".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quorum_domain::agent::validation::ConfigIssueCode;
    use quorum_domain::{ConsensusLevel, HilMode, Model, OutputFormat, PhaseScope};

    #[test]
    fn test_default() {
        let config = QuorumConfig::default();
        assert_eq!(config.mode().consensus_level, ConsensusLevel::Solo);
        assert_eq!(config.mode().phase_scope, PhaseScope::Full);
        assert_eq!(config.models().decision, Model::ClaudeSonnet55);
        assert!(!config.policy().require_final_review);
        assert_eq!(config.execution().max_iterations, 50);
        // New fields
        assert_eq!(config.output_format(), OutputFormat::Synthesis);
        assert!(config.color());
        assert!(config.show_progress());
        assert_eq!(config.history_file(), None);
    }

    #[test]
    fn test_builder_methods() {
        let config = QuorumConfig::default()
            .with_working_dir("/tmp/test")
            .with_final_review()
            .with_consensus_level(ConsensusLevel::Ensemble);

        assert_eq!(
            config.execution().working_dir,
            Some("/tmp/test".to_string())
        );
        assert!(config.policy().require_final_review);
        assert_eq!(config.mode().consensus_level, ConsensusLevel::Ensemble);
    }

    #[test]
    fn test_mode_mut() {
        let mut config = QuorumConfig::default();
        config.mode_mut().consensus_level = ConsensusLevel::Ensemble;
        config.mode_mut().phase_scope = PhaseScope::Fast;

        assert_eq!(config.mode().consensus_level, ConsensusLevel::Ensemble);
        assert_eq!(config.mode().phase_scope, PhaseScope::Fast);
    }

    #[test]
    fn test_to_agent_input() {
        let config = QuorumConfig::default()
            .with_working_dir("/project")
            .with_consensus_level(ConsensusLevel::Ensemble);

        let input = config.to_agent_input("Fix the bug");
        assert_eq!(input.request, "Fix the bug");
        assert_eq!(input.mode.consensus_level, ConsensusLevel::Ensemble);
        assert_eq!(input.execution.working_dir, Some("/project".to_string()));
    }

    #[test]
    fn test_to_ask_input() {
        let config = QuorumConfig::default().with_working_dir("/project");

        let input = config.to_ask_input("What does main.rs do?");
        assert_eq!(input.query, "What does main.rs do?");
        assert_eq!(input.models.exploration, config.models().exploration);
        assert_eq!(input.execution.working_dir, Some("/project".to_string()));
    }

    #[test]
    fn test_to_quorum_input() {
        let config = QuorumConfig::default();
        let input = config.to_quorum_input("Best approach?");
        assert_eq!(input.question.content(), "Best approach?");
        assert_eq!(
            input.models.participants.len(),
            config.models().participants.len()
        );
        assert_eq!(input.models.moderator, config.models().moderator);
    }

    #[test]
    fn test_validate_valid() {
        let config = QuorumConfig::default(); // Solo + Full + Quorum
        assert!(config.validate().is_empty());
    }

    #[test]
    fn test_validate_detects_issues() {
        let mut config = QuorumConfig::default();
        config.mode_mut().consensus_level = ConsensusLevel::Ensemble;
        config.mode_mut().phase_scope = PhaseScope::Fast;

        let issues = config.validate();
        assert!(!issues.is_empty());
        assert!(!QuorumConfig::has_errors(&issues)); // Warning only
    }

    // ==================== ConfigAccessorPort Tests ====================

    #[test]
    fn test_config_get_consensus_level() {
        let config = QuorumConfig::default();
        let val = config.config_get("agent.consensus_level").unwrap();
        assert_eq!(val, ConfigValue::String("solo".to_string()));
    }

    #[test]
    fn test_config_get_unknown_key() {
        let config = QuorumConfig::default();
        let err = config.config_get("nonexistent").unwrap_err();
        assert!(matches!(err, ConfigAccessError::UnknownKey { .. }));
    }

    #[test]
    fn test_config_set_consensus_level() {
        let mut config = QuorumConfig::default();
        let issues = config
            .config_set(
                "agent.consensus_level",
                ConfigValue::String("ensemble".to_string()),
            )
            .unwrap();
        assert_eq!(config.mode().consensus_level, ConsensusLevel::Ensemble);
        // Solo→Ensemble with Full+Quorum is valid, no issues
        assert!(issues.is_empty());
    }

    #[test]
    fn test_config_set_phase_scope() {
        let mut config = QuorumConfig::default();
        config
            .config_set("agent.phase_scope", ConfigValue::String("fast".to_string()))
            .unwrap();
        assert_eq!(config.mode().phase_scope, PhaseScope::Fast);
    }

    #[test]
    fn test_config_set_strategy() {
        let mut config = QuorumConfig::default();
        config
            .config_set("agent.strategy", ConfigValue::String("debate".to_string()))
            .unwrap();
        assert!(matches!(
            config.mode().strategy,
            OrchestrationStrategy::Debate(_)
        ));
    }

    // ==================== debate.* Tests (#325) ====================

    #[test]
    fn test_config_get_debate_defaults() {
        let config = QuorumConfig::default();
        assert_eq!(
            config.config_get("debate.models").unwrap(),
            ConfigValue::StringList(vec![])
        );
        assert_eq!(
            config.config_get("debate.max_rounds").unwrap(),
            ConfigValue::Integer(3)
        );
        assert_eq!(
            config.config_get("debate.intensity").unwrap(),
            ConfigValue::String("mild".to_string())
        );
        assert_eq!(
            config.config_get("debate.allow_interjection").unwrap(),
            ConfigValue::Boolean(false)
        );
    }

    #[test]
    fn test_config_set_get_debate_roundtrip() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "debate.models",
                ConfigValue::StringList(vec![
                    "claude-opus-4.5".to_string(),
                    "gpt-5.6-sol".to_string(),
                ]),
            )
            .unwrap();
        config
            .config_set("debate.max_rounds", ConfigValue::Integer(5))
            .unwrap();
        config
            .config_set(
                "debate.intensity",
                ConfigValue::String("strong".to_string()),
            )
            .unwrap();
        config
            .config_set("debate.allow_interjection", ConfigValue::Boolean(true))
            .unwrap();

        assert_eq!(
            config.debate_config().models,
            vec![Model::ClaudeOpus45, Model::Gpt56Sol]
        );
        assert_eq!(config.debate_config().max_rounds, 5);
        assert_eq!(
            config.debate_config().intensity,
            quorum_domain::DebateIntensity::Strong
        );
        assert!(config.debate_config().allow_interjection);

        assert_eq!(
            config.config_get("debate.models").unwrap(),
            ConfigValue::StringList(vec![
                "claude-opus-4.5".to_string(),
                "gpt-5.6-sol".to_string(),
            ])
        );
        assert_eq!(
            config.config_get("debate.max_rounds").unwrap(),
            ConfigValue::Integer(5)
        );
        assert_eq!(
            config.config_get("debate.intensity").unwrap(),
            ConfigValue::String("strong".to_string())
        );
        assert_eq!(
            config.config_get("debate.allow_interjection").unwrap(),
            ConfigValue::Boolean(true)
        );
    }

    #[test]
    fn test_config_set_debate_intensity_rejects_invalid_value() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set(
                "debate.intensity",
                ConfigValue::String("extreme".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_debate_config_survives_strategy_round_trip() {
        // debate.* set first, *then* agent.strategy switched to debate —
        // settings must not be reset to DebateConfig::default().
        let mut config = QuorumConfig::default();
        config
            .config_set("debate.max_rounds", ConfigValue::Integer(7))
            .unwrap();
        config
            .config_set(
                "debate.intensity",
                ConfigValue::String("strong".to_string()),
            )
            .unwrap();

        config
            .config_set("agent.strategy", ConfigValue::String("debate".to_string()))
            .unwrap();
        let OrchestrationStrategy::Debate(active) = &config.mode().strategy else {
            panic!("expected Debate strategy");
        };
        assert_eq!(active.max_rounds, 7);
        assert_eq!(active.intensity, quorum_domain::DebateIntensity::Strong);

        // Round-trip through quorum and back to debate — still preserved.
        config
            .config_set("agent.strategy", ConfigValue::String("quorum".to_string()))
            .unwrap();
        config
            .config_set("agent.strategy", ConfigValue::String("debate".to_string()))
            .unwrap();
        let OrchestrationStrategy::Debate(active) = &config.mode().strategy else {
            panic!("expected Debate strategy");
        };
        assert_eq!(active.max_rounds, 7);
        assert_eq!(active.intensity, quorum_domain::DebateIntensity::Strong);
    }

    #[test]
    fn test_debate_config_setter_applies_immediately_when_already_debate() {
        // agent.strategy switched to debate *first*, then debate.* set —
        // the change must be reflected in mode.strategy right away, without
        // needing to re-set agent.strategy.
        let mut config = QuorumConfig::default();
        config
            .config_set("agent.strategy", ConfigValue::String("debate".to_string()))
            .unwrap();
        config
            .config_set("debate.max_rounds", ConfigValue::Integer(9))
            .unwrap();

        let OrchestrationStrategy::Debate(active) = &config.mode().strategy else {
            panic!("expected Debate strategy");
        };
        assert_eq!(active.max_rounds, 9);
    }

    #[test]
    fn test_config_set_hil_mode() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "agent.hil_mode",
                ConfigValue::String("auto_approve".to_string()),
            )
            .unwrap();
        assert_eq!(config.policy().hil_mode, HilMode::AutoApprove);
    }

    #[test]
    fn test_config_set_max_plan_revisions() {
        let mut config = QuorumConfig::default();
        config
            .config_set("agent.max_plan_revisions", ConfigValue::Integer(5))
            .unwrap();
        assert_eq!(config.policy().max_plan_revisions, 5);
    }

    #[test]
    fn test_config_set_model_exploration() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "models.exploration",
                ConfigValue::String("claude-opus-4.5".to_string()),
            )
            .unwrap();
        assert_eq!(config.models().exploration, Model::ClaudeOpus45);
    }

    #[test]
    fn test_config_set_model_participants() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "models.participants",
                ConfigValue::StringList(vec![
                    "claude-opus-4.5".to_string(),
                    "gpt-5.6-sol".to_string(),
                ]),
            )
            .unwrap();
        assert_eq!(
            config.models().participants,
            vec![Model::ClaudeOpus45, Model::Gpt56Sol]
        );
    }

    #[test]
    fn test_config_set_model_moderator() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "models.moderator",
                ConfigValue::String("claude-opus-4.5".to_string()),
            )
            .unwrap();
        assert_eq!(config.models().moderator, Model::ClaudeOpus45);
    }

    #[test]
    fn test_config_set_model_ask() {
        let mut config = QuorumConfig::default();
        config
            .config_set("models.ask", ConfigValue::String("gpt-5.6-sol".to_string()))
            .unwrap();
        assert_eq!(config.models().ask, Model::Gpt56Sol);
    }

    #[test]
    fn test_config_set_execution_params() {
        let mut config = QuorumConfig::default();
        config
            .config_set("execution.max_iterations", ConfigValue::Integer(100))
            .unwrap();
        config
            .config_set("execution.max_tool_turns", ConfigValue::Integer(20))
            .unwrap();
        assert_eq!(config.execution().max_iterations, 100);
        assert_eq!(config.execution().max_tool_turns, 20);
    }

    #[test]
    fn test_config_set_output_format() {
        let mut config = QuorumConfig::default();
        config
            .config_set("output.format", ConfigValue::String("json".to_string()))
            .unwrap();
        assert_eq!(config.output_format(), OutputFormat::Json);
    }

    #[test]
    fn test_config_set_output_color() {
        let mut config = QuorumConfig::default();
        config
            .config_set("output.color", ConfigValue::Boolean(false))
            .unwrap();
        assert!(!config.color());
    }

    #[test]
    fn test_config_default_supervisor_reporter_is_auto() {
        let config = QuorumConfig::default();
        assert_eq!(config.supervisor_reporter(), SupervisorReporterMode::Auto);
        assert_eq!(
            config.config_get("supervisor.reporter").unwrap(),
            ConfigValue::String("auto".to_string())
        );
    }

    #[test]
    fn test_config_set_supervisor_reporter() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "supervisor.reporter",
                ConfigValue::String("none".to_string()),
            )
            .unwrap();
        assert_eq!(config.supervisor_reporter(), SupervisorReporterMode::None);
    }

    #[test]
    fn test_config_default_review_quorum_is_majority() {
        let config = QuorumConfig::default();
        assert_eq!(config.review_quorum(), ReviewQuorum::Majority);
        assert_eq!(
            config.config_get("review.quorum").unwrap(),
            ConfigValue::String("majority".to_string())
        );
    }

    #[test]
    fn test_config_set_review_quorum_all() {
        let mut config = QuorumConfig::default();
        config
            .config_set("review.quorum", ConfigValue::String("all".to_string()))
            .unwrap();
        assert_eq!(config.review_quorum(), ReviewQuorum::All);
        assert_eq!(
            config.config_get("review.quorum").unwrap(),
            ConfigValue::String("all".to_string())
        );
    }

    #[test]
    fn test_config_set_review_quorum_rejects_invalid_value() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set(
                "review.quorum",
                ConfigValue::String("unanimous".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
        assert_eq!(config.review_quorum(), ReviewQuorum::Majority);
    }

    #[test]
    fn test_config_default_review_tools_is_none() {
        let config = QuorumConfig::default();
        assert_eq!(config.review_tools(), ReviewTools::None);
        assert_eq!(
            config.config_get("review.tools").unwrap(),
            ConfigValue::String("none".to_string())
        );
    }

    #[test]
    fn test_config_set_review_tools_read() {
        let mut config = QuorumConfig::default();
        config
            .config_set("review.tools", ConfigValue::String("read".to_string()))
            .unwrap();
        assert_eq!(config.review_tools(), ReviewTools::Read);
        assert_eq!(
            config.config_get("review.tools").unwrap(),
            ConfigValue::String("read".to_string())
        );
        config
            .config_set("review.tools", ConfigValue::String("none".to_string()))
            .unwrap();
        assert_eq!(config.review_tools(), ReviewTools::None);
    }

    #[test]
    fn test_config_set_review_tools_rejects_invalid_value() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set("review.tools", ConfigValue::String("write".to_string()))
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
        let err = config
            .config_set("review.tools", ConfigValue::Boolean(true))
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
        assert_eq!(config.review_tools(), ReviewTools::None);
    }

    #[test]
    fn test_config_default_review_max_tool_turns_is_10() {
        let config = QuorumConfig::default();
        assert_eq!(config.review_max_tool_turns(), 10);
        assert_eq!(
            config.config_get("review.max_tool_turns").unwrap(),
            ConfigValue::Integer(10)
        );
    }

    #[test]
    fn test_config_set_review_max_tool_turns() {
        let mut config = QuorumConfig::default();
        config
            .config_set("review.max_tool_turns", ConfigValue::Integer(25))
            .unwrap();
        assert_eq!(config.review_max_tool_turns(), 25);
        assert_eq!(
            config.config_get("review.max_tool_turns").unwrap(),
            ConfigValue::Integer(25)
        );
        config
            .config_set("review.max_tool_turns", ConfigValue::Integer(1))
            .unwrap();
        assert_eq!(config.review_max_tool_turns(), 1);
    }

    // #388: 0 would stop every vote before its first tool call runs, so the
    // key rejects it, as well as negative and non-integer values, and keeps
    // the value it had.
    #[test]
    fn test_config_set_review_max_tool_turns_rejects_zero_and_invalid_values() {
        let mut config = QuorumConfig::default();
        for value in [
            ConfigValue::Integer(0),
            ConfigValue::Integer(-1),
            ConfigValue::String("25".to_string()),
            ConfigValue::Boolean(true),
        ] {
            let err = config
                .config_set("review.max_tool_turns", value.clone())
                .unwrap_err();
            assert!(
                matches!(err, ConfigAccessError::InvalidValue { .. }),
                "{:?} should be rejected, got {:?}",
                value,
                err
            );
        }
        assert_eq!(config.review_max_tool_turns(), 10);
    }

    // #405: the review waits 300 seconds for the votes and 90 seconds for
    // the moderator by default.
    #[test]
    fn test_config_default_review_timeouts() {
        let config = QuorumConfig::default();
        assert_eq!(config.review_vote_timeout(), Duration::from_secs(300));
        assert_eq!(config.review_synthesis_timeout(), Duration::from_secs(90));
        assert_eq!(
            config.config_get("review.vote_timeout_secs").unwrap(),
            ConfigValue::Integer(300)
        );
        assert_eq!(
            config.config_get("review.synthesis_timeout_secs").unwrap(),
            ConfigValue::Integer(90)
        );
    }

    #[test]
    fn test_config_set_review_timeouts() {
        let mut config = QuorumConfig::default();
        config
            .config_set("review.vote_timeout_secs", ConfigValue::Integer(600))
            .unwrap();
        config
            .config_set("review.synthesis_timeout_secs", ConfigValue::Integer(1))
            .unwrap();
        assert_eq!(config.review_vote_timeout(), Duration::from_secs(600));
        assert_eq!(config.review_synthesis_timeout(), Duration::from_secs(1));
        assert_eq!(
            config.config_get("review.vote_timeout_secs").unwrap(),
            ConfigValue::Integer(600)
        );
    }

    // #405: a review always has a finite time limit, so 0 ("unlimited") is
    // rejected, as well as negative and non-integer values, and the key
    // keeps the value it had.
    #[test]
    fn test_config_set_review_timeouts_reject_zero_and_invalid_values() {
        let mut config = QuorumConfig::default();
        for key in ["review.vote_timeout_secs", "review.synthesis_timeout_secs"] {
            for value in [
                ConfigValue::Integer(0),
                ConfigValue::Integer(-1),
                ConfigValue::String("300".to_string()),
                ConfigValue::Boolean(true),
            ] {
                let err = config.config_set(key, value.clone()).unwrap_err();
                assert!(
                    matches!(err, ConfigAccessError::InvalidValue { .. }),
                    "{key} = {:?} should be rejected, got {:?}",
                    value,
                    err
                );
            }
        }
        assert_eq!(config.review_vote_timeout(), Duration::from_secs(300));
        assert_eq!(config.review_synthesis_timeout(), Duration::from_secs(90));
    }

    #[test]
    fn test_config_default_response_style_is_empty() {
        let config = QuorumConfig::default();
        assert_eq!(config.response_style(), None);
        assert_eq!(
            config.config_get("response.style").unwrap(),
            ConfigValue::String(String::new())
        );
    }

    #[test]
    fn test_config_set_response_style() {
        let mut config = QuorumConfig::default();
        let issues = config
            .config_set(
                "response.style",
                ConfigValue::String("日本語で、くだけた口調で答える".to_string()),
            )
            .unwrap();
        assert!(issues.is_empty());
        assert_eq!(
            config.response_style(),
            Some("日本語で、くだけた口調で答える")
        );
        assert_eq!(
            config.config_get("response.style").unwrap(),
            ConfigValue::String("日本語で、くだけた口調で答える".to_string())
        );
    }

    #[test]
    fn test_config_set_response_style_trims_whitespace() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "response.style",
                ConfigValue::String("  日本語で答える\n".to_string()),
            )
            .unwrap();
        assert_eq!(config.response_style(), Some("日本語で答える"));
        assert_eq!(
            config.config_get("response.style").unwrap(),
            ConfigValue::String("日本語で答える".to_string())
        );
    }

    #[test]
    fn test_config_set_response_style_blank_clears_it() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "response.style",
                ConfigValue::String("日本語で答える".to_string()),
            )
            .unwrap();
        config
            .config_set("response.style", ConfigValue::String("   ".to_string()))
            .unwrap();
        assert_eq!(config.response_style(), None);
        assert_eq!(
            config.config_get("response.style").unwrap(),
            ConfigValue::String(String::new())
        );
    }

    #[test]
    fn test_config_set_response_style_accepts_max_chars() {
        let mut config = QuorumConfig::default();
        // Counted in characters, not bytes: 500 multi-byte characters fit
        let style = "あ".repeat(RESPONSE_STYLE_MAX_CHARS);
        config
            .config_set("response.style", ConfigValue::String(style.clone()))
            .unwrap();
        assert_eq!(config.response_style(), Some(style.as_str()));
    }

    #[test]
    fn test_config_set_response_style_rejects_too_long_value() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "response.style",
                ConfigValue::String("日本語で答える".to_string()),
            )
            .unwrap();
        let err = config
            .config_set(
                "response.style",
                ConfigValue::String("あ".repeat(RESPONSE_STYLE_MAX_CHARS + 1)),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
        // The previous value is kept
        assert_eq!(config.response_style(), Some("日本語で答える"));
    }

    #[test]
    fn test_config_set_response_style_rejects_non_string() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set("response.style", ConfigValue::Integer(1))
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
        assert_eq!(config.response_style(), None);
    }

    /// #367: `context.home_claude_md` defaults to false, so copilot-quorum
    /// does not read `~/.claude/CLAUDE.md` unless the user opts in.
    #[test]
    fn test_config_default_home_claude_md_is_false() {
        let config = QuorumConfig::default();
        assert!(!config.execution().include_home_claude_md);
        assert_eq!(
            config.config_get("context.home_claude_md").unwrap(),
            ConfigValue::Boolean(false)
        );
        assert!(
            !config
                .to_agent_input("request")
                .execution
                .include_home_claude_md
        );
    }

    /// #367: the key reads and writes through the Rust accessor, and the
    /// Agent input built afterwards carries the value written last.
    #[test]
    fn test_config_set_get_home_claude_md_roundtrip() {
        let mut config = QuorumConfig::default();
        for value in [true, false, true] {
            config
                .config_set("context.home_claude_md", ConfigValue::Boolean(value))
                .unwrap();
            assert_eq!(
                config.config_get("context.home_claude_md").unwrap(),
                ConfigValue::Boolean(value)
            );
            assert_eq!(config.execution().include_home_claude_md, value);
            assert_eq!(
                config
                    .to_agent_input("request")
                    .execution
                    .include_home_claude_md,
                value
            );
        }
    }

    #[test]
    fn test_config_set_home_claude_md_rejects_non_boolean() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set(
                "context.home_claude_md",
                ConfigValue::String("true".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
        assert!(!config.execution().include_home_claude_md);
    }

    #[test]
    fn test_config_set_supervisor_reporter_rejects_invalid_value() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set(
                "supervisor.reporter",
                ConfigValue::String("bogus".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_repl_show_progress() {
        let mut config = QuorumConfig::default();
        config
            .config_set("repl.show_progress", ConfigValue::Boolean(false))
            .unwrap();
        assert!(!config.show_progress());
    }

    #[test]
    fn test_config_set_repl_history_file() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "repl.history_file",
                ConfigValue::String("/tmp/history.txt".to_string()),
            )
            .unwrap();
        assert_eq!(config.history_file(), Some("/tmp/history.txt"));
    }

    #[test]
    fn test_config_set_context_budget() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "context_budget.max_entry_bytes",
                ConfigValue::Integer(10_000),
            )
            .unwrap();
        config
            .config_set(
                "context_budget.max_total_bytes",
                ConfigValue::Integer(50_000),
            )
            .unwrap();
        config
            .config_set("context_budget.recent_full_count", ConfigValue::Integer(5))
            .unwrap();
        assert_eq!(config.execution().context_budget.max_entry_bytes(), 10_000);
        assert_eq!(config.execution().context_budget.max_total_bytes(), 50_000);
        assert_eq!(config.execution().context_budget.recent_full_count(), 5);
    }

    #[test]
    fn test_config_set_context_budget_validation() {
        let mut config = QuorumConfig::default();
        // max_entry_bytes > max_total_bytes should fail
        let err = config
            .config_set(
                "context_budget.max_entry_bytes",
                ConfigValue::Integer(100_000),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_negative_int_rejected() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set("execution.max_iterations", ConfigValue::Integer(-1))
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_invalid_value() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set(
                "agent.consensus_level",
                ConfigValue::String("typo".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_wrong_type() {
        let mut config = QuorumConfig::default();
        let err = config
            .config_set("agent.consensus_level", ConfigValue::Integer(42))
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_returns_validation_warnings() {
        let mut config = QuorumConfig::default();
        // Set Ensemble + Fast → should produce EnsembleWithFast warning
        config
            .config_set(
                "agent.consensus_level",
                ConfigValue::String("ensemble".to_string()),
            )
            .unwrap();
        let issues = config
            .config_set("agent.phase_scope", ConfigValue::String("fast".to_string()))
            .unwrap();
        assert!(!issues.is_empty());
        assert!(
            issues
                .iter()
                .any(|i| i.code == ConfigIssueCode::EnsembleWithFast)
        );
    }

    #[test]
    fn test_config_keys_returns_all_41() {
        let config = QuorumConfig::default();
        let keys = config.config_keys();
        assert_eq!(keys.len(), 41);
        // Spot-check existing keys
        assert!(keys.contains(&"models.participants".to_string()));
        assert!(keys.contains(&"output.format".to_string()));
        assert!(keys.contains(&"repl.show_progress".to_string()));
        assert!(keys.contains(&"context_budget.max_entry_bytes".to_string()));
        // Spot-check TUI keys
        assert!(keys.contains(&"tui.input.submit_key".to_string()));
        assert!(keys.contains(&"tui.input.max_height".to_string()));
        assert!(keys.contains(&"tui.layout.preset".to_string()));
        assert!(keys.contains(&"tui.layout.flex_threshold".to_string()));
        // Spot-check supervisor key
        assert!(keys.contains(&"supervisor.reporter".to_string()));
        // Spot-check review key (#339)
        assert!(keys.contains(&"review.quorum".to_string()));
        assert!(keys.contains(&"review.tools".to_string()));
        assert!(keys.contains(&"review.vote_timeout_secs".to_string()));
        assert!(keys.contains(&"review.synthesis_timeout_secs".to_string()));
        // Spot-check response key (#353)
        assert!(keys.contains(&"response.style".to_string()));
        // Spot-check context key (#367)
        assert!(keys.contains(&"context.home_claude_md".to_string()));
        // Spot-check debate keys (#325)
        assert!(keys.contains(&"debate.models".to_string()));
        assert!(keys.contains(&"debate.max_rounds".to_string()));
        assert!(keys.contains(&"debate.intensity".to_string()));
        assert!(keys.contains(&"debate.allow_interjection".to_string()));
    }

    #[test]
    fn test_config_get_new_keys() {
        let config = QuorumConfig::default();
        // models.*
        assert!(matches!(
            config.config_get("models.participants").unwrap(),
            ConfigValue::StringList(_)
        ));
        assert!(matches!(
            config.config_get("models.moderator").unwrap(),
            ConfigValue::String(_)
        ));
        assert!(matches!(
            config.config_get("models.ask").unwrap(),
            ConfigValue::String(_)
        ));
        // output.*
        assert_eq!(
            config.config_get("output.format").unwrap(),
            ConfigValue::String("synthesis".to_string())
        );
        assert_eq!(
            config.config_get("output.color").unwrap(),
            ConfigValue::Boolean(true)
        );
        // repl.*
        assert_eq!(
            config.config_get("repl.show_progress").unwrap(),
            ConfigValue::Boolean(true)
        );
        // context_budget.*
        assert_eq!(
            config.config_get("context_budget.max_entry_bytes").unwrap(),
            ConfigValue::Integer(20_000)
        );
    }

    #[test]
    fn test_config_get_tui_defaults() {
        let config = QuorumConfig::default();
        assert_eq!(
            config.config_get("tui.input.submit_key").unwrap(),
            ConfigValue::String("enter".to_string())
        );
        assert_eq!(
            config.config_get("tui.input.newline_key").unwrap(),
            ConfigValue::String("shift+enter".to_string())
        );
        assert_eq!(
            config.config_get("tui.input.editor_key").unwrap(),
            ConfigValue::String("I".to_string())
        );
        assert_eq!(
            config.config_get("tui.input.editor_action").unwrap(),
            ConfigValue::String("return_to_insert".to_string())
        );
        assert_eq!(
            config.config_get("tui.input.max_height").unwrap(),
            ConfigValue::Integer(10)
        );
        assert_eq!(
            config.config_get("tui.input.dynamic_height").unwrap(),
            ConfigValue::Boolean(true)
        );
        assert_eq!(
            config.config_get("tui.input.context_header").unwrap(),
            ConfigValue::Boolean(true)
        );
        assert_eq!(
            config.config_get("tui.layout.preset").unwrap(),
            ConfigValue::String("default".to_string())
        );
        assert_eq!(
            config.config_get("tui.layout.flex_threshold").unwrap(),
            ConfigValue::Integer(120)
        );
    }

    #[test]
    fn test_config_set_tui_input_string_keys() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "tui.input.submit_key",
                ConfigValue::String("ctrl+enter".to_string()),
            )
            .unwrap();
        assert_eq!(config.tui_submit_key(), "ctrl+enter");

        config
            .config_set(
                "tui.input.newline_key",
                ConfigValue::String("enter".to_string()),
            )
            .unwrap();
        assert_eq!(config.tui_newline_key(), "enter");

        config
            .config_set("tui.input.editor_key", ConfigValue::String("e".to_string()))
            .unwrap();
        assert_eq!(config.tui_editor_key(), "e");
    }

    #[test]
    fn test_config_set_tui_editor_action_validation() {
        let mut config = QuorumConfig::default();
        config
            .config_set(
                "tui.input.editor_action",
                ConfigValue::String("submit".to_string()),
            )
            .unwrap();
        assert_eq!(config.tui_editor_action(), "submit");

        let err = config
            .config_set(
                "tui.input.editor_action",
                ConfigValue::String("invalid".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_tui_max_height() {
        let mut config = QuorumConfig::default();
        config
            .config_set("tui.input.max_height", ConfigValue::Integer(15))
            .unwrap();
        assert_eq!(config.tui_max_input_height(), 15);
    }

    #[test]
    fn test_config_set_tui_booleans() {
        let mut config = QuorumConfig::default();
        config
            .config_set("tui.input.dynamic_height", ConfigValue::Boolean(false))
            .unwrap();
        assert!(!config.tui_dynamic_height());

        config
            .config_set("tui.input.context_header", ConfigValue::Boolean(false))
            .unwrap();
        assert!(!config.tui_context_header());
    }

    #[test]
    fn test_config_set_tui_layout_preset_validation() {
        let mut config = QuorumConfig::default();
        config
            .config_set("tui.layout.preset", ConfigValue::String("wide".to_string()))
            .unwrap();
        assert_eq!(config.tui_layout_preset(), "wide");

        let err = config
            .config_set(
                "tui.layout.preset",
                ConfigValue::String("unknown".to_string()),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigAccessError::InvalidValue { .. }));
    }

    #[test]
    fn test_config_set_tui_flex_threshold() {
        let mut config = QuorumConfig::default();
        config
            .config_set("tui.layout.flex_threshold", ConfigValue::Integer(160))
            .unwrap();
        assert_eq!(config.tui_flex_threshold(), 160);
    }
}
