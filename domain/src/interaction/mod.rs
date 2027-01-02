//! Interaction domain module — peer forms of user-system dialogue.
//!
//! An **Interaction** is a single unit of dialogue between the user and the
//! system. Unlike the legacy model where "agent mode" was the primary path and
//! other modes were bolted on, all four forms are treated as equal peers:
//!
//! | Form | Description | Context Default |
//! |------|-------------|-----------------|
//! | [`Agent`](InteractionForm::Agent) | Autonomous task execution with planning | `Full` |
//! | [`Ask`](InteractionForm::Ask) | Single question → answer (read-only tools) | `Projected` |
//! | [`Discuss`](InteractionForm::Discuss) | Multi-model discussion / council | `Full` |
//! | [`Review`](InteractionForm::Review) | Multi-model quorum review of a diff/PR | `Fresh` |
//!
//! # Nesting
//!
//! Interactions can spawn child interactions up to [`DEFAULT_MAX_NESTING_DEPTH`].
//! For example, an Agent task might spawn an Ask sub-interaction to clarify
//! requirements, or a Discuss to get multi-model input on a design decision.
//!
//! # Examples
//!
//! ```
//! use quorum_domain::interaction::{InteractionForm, InteractionId, Interaction};
//! use quorum_domain::context::ContextMode;
//!
//! let form = InteractionForm::Ask;
//! assert_eq!(form.default_context_mode(), ContextMode::Projected);
//! assert!(!form.uses_agent_policy());
//!
//! let interaction = Interaction::root(InteractionId(1), InteractionForm::Agent);
//! assert!(interaction.can_spawn());
//! assert_eq!(interaction.depth, 0);
//! ```

use crate::context::ContextMode;
use crate::core::string::truncate;
use crate::orchestration::value_objects::SynthesisResult;
use crate::quorum::{ReviewTools, Vote, VoteVerdict};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Maximum length of the query summary embedded in parent notifications.
const PARENT_NOTIFICATION_QUERY_MAX_LEN: usize = 60;

/// Maximum nesting depth for interactions.
///
/// Prevents unbounded recursion when interactions spawn children.
/// Depth 0 is the root interaction, so max depth of 3 allows 4 levels total.
pub const DEFAULT_MAX_NESTING_DEPTH: usize = 3;

/// The form of an interaction — determines behavior, context defaults, and
/// which config types are relevant.
///
/// All forms are equal peers; none is "primary" or "default".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionForm {
    /// Autonomous task execution with planning, tool use, and review.
    ///
    /// Uses: `SessionMode`, `AgentPolicy`, `ExecutionParams`
    Agent,
    /// Single question → answer. Uses low-risk (read-only) tools for context
    /// gathering, no planning.
    ///
    /// Uses: `SessionMode` (for model selection), `ExecutionParams` (max_tool_turns)
    Ask,
    /// Multi-model discussion / Quorum council.
    ///
    /// Uses: `SessionMode` (consensus + strategy)
    Discuss,
    /// Multi-model quorum review of a diff/PR — read-only, no HiL.
    ///
    /// Uses: `ModelConfig` (`review` + `moderator`) directly; no planning, so
    /// it needs neither `AgentPolicy` nor `ExecutionParams`. By default
    /// (`review.tools = none`) the votes use no tools. With
    /// `review.tools = read` (#388) each voting model may read the repository
    /// with quorum's read-only tools in a tool-use loop, whose turn limit is
    /// the review's own input (`RunReviewInput::max_tool_turns`), not
    /// `ExecutionParams`. See RFC Discussion #304 D2.
    Review,
}

impl InteractionForm {
    /// The default [`ContextMode`] for this interaction form.
    ///
    /// - `Agent` → `Full` (needs full project awareness for planning)
    /// - `Ask` → `Projected` (focused question, focused context)
    /// - `Discuss` → `Full` (council needs full picture)
    /// - `Review` → `Fresh` (self-contained: the diff/PR material carries
    ///   everything the reviewers need; no conversation history)
    pub fn default_context_mode(&self) -> ContextMode {
        match self {
            InteractionForm::Agent => ContextMode::Full,
            InteractionForm::Ask => ContextMode::Projected,
            InteractionForm::Discuss => ContextMode::Full,
            InteractionForm::Review => ContextMode::Fresh,
        }
    }

    /// Whether this form uses `SessionMode` for orchestration decisions.
    ///
    /// All forms use `SessionMode` (at minimum for model selection), but
    /// Agent and Discuss use it for consensus level and strategy too.
    ///
    /// Note: Ask always behaves as Solo regardless of `consensus_level` —
    /// it only reads `ModelConfig::exploration` from the session mode.
    /// If form-specific consensus gating is needed in the future,
    /// consider a `uses_consensus_level()` method instead of changing this.
    pub fn uses_session_mode(&self) -> bool {
        true
    }

    /// Whether this form uses `AgentPolicy` (HiL, plan review, etc.).
    ///
    /// Only `Agent` needs policy — Ask and Discuss don't do planning or
    /// autonomous execution.
    pub fn uses_agent_policy(&self) -> bool {
        matches!(self, InteractionForm::Agent)
    }

    /// Whether this form uses `ExecutionParams` (iteration limits, tool turns, etc.).
    ///
    /// Both `Agent` and `Ask` have tool-use loops that need `max_tool_turns`.
    pub fn uses_execution_params(&self) -> bool {
        matches!(self, InteractionForm::Agent | InteractionForm::Ask)
    }

    /// Returns the canonical string representation.
    pub fn as_str(&self) -> &str {
        match self {
            InteractionForm::Agent => "agent",
            InteractionForm::Ask => "ask",
            InteractionForm::Discuss => "discuss",
            InteractionForm::Review => "review",
        }
    }
}

impl std::str::FromStr for InteractionForm {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "agent" => Ok(InteractionForm::Agent),
            "ask" => Ok(InteractionForm::Ask),
            "discuss" | "council" => Ok(InteractionForm::Discuss),
            "review" => Ok(InteractionForm::Review),
            _ => Err(format!("Invalid InteractionForm: {}", s)),
        }
    }
}

impl std::fmt::Display for InteractionForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

// =============================================================================
// InteractionId
// =============================================================================

/// Unique identifier for an interaction instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InteractionId(pub usize);

impl std::fmt::Display for InteractionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interaction-{}", self.0)
    }
}

// =============================================================================
// SpawnError
// =============================================================================

/// Error returned when spawning a child interaction fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnError {
    /// Parent interaction not found.
    ParentNotFound(InteractionId),
    /// Max nesting depth exceeded.
    MaxDepthExceeded { depth: usize, max: usize },
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::ParentNotFound(parent_id) => {
                write!(f, "Parent interaction not found: {}", parent_id)
            }
            SpawnError::MaxDepthExceeded { depth, max } => {
                write!(
                    f,
                    "Max nesting depth exceeded (depth {}, max {})",
                    depth, max
                )
            }
        }
    }
}

impl std::error::Error for SpawnError {}

// =============================================================================
// Interaction
// =============================================================================

/// A single interaction instance — a unit of dialogue with form, context mode,
/// and optional parent for nesting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interaction {
    /// Unique identifier.
    pub id: InteractionId,
    /// The form of this interaction (Agent, Ask, Discuss).
    pub form: InteractionForm,
    /// How much context this interaction inherits.
    pub context_mode: ContextMode,
    /// Parent interaction (if this is a nested/child interaction).
    pub parent: Option<InteractionId>,
    /// Nesting depth (0 = root).
    pub depth: usize,
}

impl Interaction {
    /// Create a root-level interaction (depth 0, no parent).
    ///
    /// Context mode is set to the form's default.
    pub fn root(id: InteractionId, form: InteractionForm) -> Self {
        Self {
            id,
            context_mode: form.default_context_mode(),
            form,
            parent: None,
            depth: 0,
        }
    }

    /// Create a child interaction spawned from a parent.
    ///
    /// Context mode is set to the form's default, and depth is parent + 1.
    pub fn child(id: InteractionId, form: InteractionForm, parent: &Interaction) -> Self {
        Self {
            id,
            context_mode: form.default_context_mode(),
            form,
            parent: Some(parent.id),
            depth: parent.depth + 1,
        }
    }

    /// Create an interaction with an explicit context mode override.
    pub fn with_context_mode(mut self, mode: ContextMode) -> Self {
        self.context_mode = mode;
        self
    }

    /// Whether this interaction can spawn children (depth check).
    pub fn can_spawn(&self) -> bool {
        self.depth < DEFAULT_MAX_NESTING_DEPTH
    }
}

// =============================================================================
// InteractionTree
// =============================================================================

/// Tree structure for nesting interactions with automatic id allocation.
#[derive(Debug, Clone, Default)]
pub struct InteractionTree {
    nodes: HashMap<InteractionId, Interaction>,
    children: HashMap<InteractionId, Vec<InteractionId>>,
    next_id: usize,
}

impl InteractionTree {
    /// Create and register a root interaction.
    pub fn create_root(&mut self, form: InteractionForm) -> InteractionId {
        let id = self.allocate_id();
        let interaction = Interaction::root(id, form);
        self.nodes.insert(id, interaction);
        self.children.entry(id).or_default();
        id
    }

    /// Spawn a child interaction with the form's default context mode.
    pub fn spawn_child(
        &mut self,
        parent_id: InteractionId,
        form: InteractionForm,
    ) -> Result<InteractionId, SpawnError> {
        self.spawn_child_internal(parent_id, form, None)
    }

    /// Spawn a child interaction with an explicit context mode.
    pub fn spawn_child_with_context(
        &mut self,
        parent_id: InteractionId,
        form: InteractionForm,
        context_mode: ContextMode,
    ) -> Result<InteractionId, SpawnError> {
        self.spawn_child_internal(parent_id, form, Some(context_mode))
    }

    /// Get a reference to an interaction by id.
    pub fn get(&self, id: InteractionId) -> Option<&Interaction> {
        self.nodes.get(&id)
    }

    /// Get the parent id for an interaction.
    pub fn parent_of(&self, id: InteractionId) -> Option<InteractionId> {
        self.nodes.get(&id).and_then(|node| node.parent)
    }

    /// Get the child ids for an interaction.
    pub fn children_of(&self, id: InteractionId) -> Option<&[InteractionId]> {
        self.children.get(&id).map(|children| children.as_slice())
    }

    fn allocate_id(&mut self) -> InteractionId {
        let id = InteractionId(self.next_id);
        self.next_id += 1;
        id
    }

    fn spawn_child_internal(
        &mut self,
        parent_id: InteractionId,
        form: InteractionForm,
        context_mode: Option<ContextMode>,
    ) -> Result<InteractionId, SpawnError> {
        let parent = self
            .nodes
            .get(&parent_id)
            .cloned()
            .ok_or(SpawnError::ParentNotFound(parent_id))?;
        let child_depth = parent.depth + 1;
        if child_depth > DEFAULT_MAX_NESTING_DEPTH {
            return Err(SpawnError::MaxDepthExceeded {
                depth: child_depth,
                max: DEFAULT_MAX_NESTING_DEPTH,
            });
        }
        let id = self.allocate_id();
        let mut child = Interaction::child(id, form, &parent);
        if let Some(mode) = context_mode {
            child = child.with_context_mode(mode);
        }
        self.nodes.insert(id, child);
        self.children.entry(parent_id).or_default().push(id);
        self.children.entry(id).or_default();
        Ok(id)
    }
}

// =============================================================================
// InteractionResult
// =============================================================================

/// The result of a completed interaction, carrying form-specific output.
#[derive(Debug, Clone)]
pub enum InteractionResult {
    /// Result from an Ask interaction — a direct answer.
    AskResult {
        /// The answer text.
        answer: String,
    },
    /// Result from a Discuss interaction — synthesized discussion output.
    DiscussResult {
        /// The synthesized output from multi-model discussion.
        synthesis: String,
        /// Number of models that participated.
        participant_count: usize,
    },
    /// Result from an Agent interaction — task execution summary.
    AgentResult {
        /// Summary of what was accomplished.
        summary: String,
        /// Whether the agent completed successfully.
        success: bool,
    },
    /// Result from a Review interaction — quorum vote + synthesized review.
    ///
    /// `approved` is only `true` when `quorum_met` is `true` (#339). Once the
    /// votes meet the quorum, the result carries the votes and the tally
    /// whatever becomes of the moderator (#405): `synthesis` is present only
    /// when `quorum_met` is `true` and the moderator answered in time, and
    /// `synthesis_error` says why there is none when `quorum_met` is `true`.
    ReviewResult {
        /// Whether the quorum approved (quorum met and majority of cast votes approve).
        approved: bool,
        /// Whether enough configured review models cast a vote (`review.quorum`, #339).
        quorum_met: bool,
        /// All individual votes (including model_error / no_verdict / timed_out).
        votes: Vec<Vote>,
        /// The moderator's synthesized review (`None` when the quorum was not
        /// met, or when the moderator gave no synthesis).
        synthesis: Option<SynthesisResult>,
        /// Why there is no synthesis although the quorum was met: the
        /// moderator timed out, or its session or answer failed (#405).
        synthesis_error: Option<String>,
        /// The tools the voting models were given (`review.tools`, #388).
        review_tools: ReviewTools,
        /// The names of the tools the voting models were given, in the
        /// order they were given; empty without tools (#402).
        review_tool_names: Vec<String>,
    },
}

impl InteractionResult {
    /// Convert to a text representation suitable for injecting into a parent
    /// interaction's context.
    ///
    /// When a child interaction completes, its result can be fed back to the
    /// parent as additional context.
    pub fn to_context_injection(&self) -> String {
        match self {
            InteractionResult::AskResult { answer } => {
                format!("[Ask Result]: {}", answer)
            }
            InteractionResult::DiscussResult {
                synthesis,
                participant_count,
            } => {
                format!(
                    "[Discuss Result ({} models)]: {}",
                    participant_count, synthesis
                )
            }
            InteractionResult::AgentResult { summary, success } => {
                let status = if *success { "completed" } else { "failed" };
                format!("[Agent Result ({})]: {}", status, summary)
            }
            InteractionResult::ReviewResult {
                approved,
                quorum_met,
                votes,
                synthesis,
                synthesis_error,
                ..
            } => {
                let status = review_status(*approved, *quorum_met);
                format!(
                    "[Review Result ({})]: {}",
                    status,
                    review_summary(
                        *quorum_met,
                        votes,
                        synthesis.as_ref(),
                        synthesis_error.as_deref()
                    )
                )
            }
        }
    }

    /// Convert to a notification message for the parent interaction's
    /// conversation view.
    ///
    /// Unlike [`to_context_injection`](Self::to_context_injection), this
    /// includes a summary of the original query so the parent conversation
    /// shows what the result is answering, e.g. `[Ask] "What is 2+2?" → 4`.
    pub fn to_parent_notification(&self, query: &str) -> String {
        let query_summary = truncate(query.trim(), PARENT_NOTIFICATION_QUERY_MAX_LEN);
        match self {
            InteractionResult::AskResult { answer } => {
                format!("[Ask] \"{}\" → {}", query_summary, answer)
            }
            InteractionResult::DiscussResult {
                synthesis,
                participant_count,
            } => {
                format!(
                    "[Discuss ({} models)] \"{}\" → {}",
                    participant_count, query_summary, synthesis
                )
            }
            InteractionResult::AgentResult { summary, success } => {
                let status = if *success { "completed" } else { "failed" };
                format!("[Agent ({})] \"{}\" → {}", status, query_summary, summary)
            }
            InteractionResult::ReviewResult {
                approved,
                quorum_met,
                votes,
                synthesis,
                synthesis_error,
                ..
            } => {
                let status = review_status(*approved, *quorum_met);
                format!(
                    "[Review ({})] \"{}\" → {}",
                    status,
                    query_summary,
                    review_summary(
                        *quorum_met,
                        votes,
                        synthesis.as_ref(),
                        synthesis_error.as_deref()
                    )
                )
            }
        }
    }
}

/// Status label of a Review result: a review below its quorum floor is
/// neither approved nor rejected (#339).
fn review_status(approved: bool, quorum_met: bool) -> &'static str {
    match (quorum_met, approved) {
        (false, _) => "quorum not met",
        (true, true) => "approved",
        (true, false) => "rejected",
    }
}

/// Body of a Review result: the moderator's conclusion; when the quorum was
/// not met, the one line of how many votes were cast; and when the quorum
/// was met but the moderator gave no synthesis (#405), why there is none,
/// that line, and the votes themselves: each vote's model and verdict, and
/// the full reasoning of the votes cast (`approve` / `reject`).
///
/// `votes` holds one vote per distinct configured review model (models that
/// failed or crashed are recorded as `model_error`, models that answered
/// without a verdict line as `no_verdict`), so `votes.len()` is the
/// configured model count.
fn review_summary(
    quorum_met: bool,
    votes: &[Vote],
    synthesis: Option<&SynthesisResult>,
    synthesis_error: Option<&str>,
) -> String {
    let cast_count = format!(
        "{} of {} review models cast a vote",
        votes.iter().filter(|v| v.is_cast()).count(),
        votes.len()
    );
    match synthesis {
        Some(s) => s.conclusion.clone(),
        None if !quorum_met => cast_count,
        None => {
            let reason = synthesis_error.unwrap_or("the moderator gave no synthesis");
            let mut summary = format!("No synthesis: {}\n{}:", reason, cast_count);
            for vote in votes {
                summary.push_str(&format!(
                    "\n[{}: {}]",
                    vote.model,
                    verdict_name(vote.verdict)
                ));
                if vote.is_cast() {
                    summary.push('\n');
                    summary.push_str(&vote.reasoning);
                }
            }
            summary
        }
    }
}

/// `verdict` as the review's JSON writes it.
fn verdict_name(verdict: VoteVerdict) -> &'static str {
    match verdict {
        VoteVerdict::Approve => "approve",
        VoteVerdict::Reject => "reject",
        VoteVerdict::Abstain => "abstain",
        VoteVerdict::ModelError => "model_error",
        VoteVerdict::NoVerdict => "no_verdict",
        VoteVerdict::TimedOut => "timed_out",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // InteractionForm tests
    // =========================================================================

    #[test]
    fn test_interaction_form_as_str() {
        assert_eq!(InteractionForm::Agent.as_str(), "agent");
        assert_eq!(InteractionForm::Ask.as_str(), "ask");
        assert_eq!(InteractionForm::Discuss.as_str(), "discuss");
        assert_eq!(InteractionForm::Review.as_str(), "review");
    }

    #[test]
    fn test_interaction_form_display() {
        assert_eq!(format!("{}", InteractionForm::Agent), "agent");
        assert_eq!(format!("{}", InteractionForm::Ask), "ask");
        assert_eq!(format!("{}", InteractionForm::Discuss), "discuss");
        assert_eq!(format!("{}", InteractionForm::Review), "review");
    }

    #[test]
    fn test_interaction_form_from_str() {
        assert_eq!(
            "agent".parse::<InteractionForm>().unwrap(),
            InteractionForm::Agent
        );
        assert_eq!(
            "ask".parse::<InteractionForm>().unwrap(),
            InteractionForm::Ask
        );
        assert_eq!(
            "discuss".parse::<InteractionForm>().unwrap(),
            InteractionForm::Discuss
        );
        assert_eq!(
            "review".parse::<InteractionForm>().unwrap(),
            InteractionForm::Review
        );
        // "council" alias
        assert_eq!(
            "council".parse::<InteractionForm>().unwrap(),
            InteractionForm::Discuss
        );
        // Case insensitive
        assert_eq!(
            "AGENT".parse::<InteractionForm>().unwrap(),
            InteractionForm::Agent
        );
        // Invalid
        assert!("invalid".parse::<InteractionForm>().is_err());
    }

    #[test]
    fn test_interaction_form_default_context_mode() {
        assert_eq!(
            InteractionForm::Agent.default_context_mode(),
            ContextMode::Full
        );
        assert_eq!(
            InteractionForm::Ask.default_context_mode(),
            ContextMode::Projected
        );
        assert_eq!(
            InteractionForm::Discuss.default_context_mode(),
            ContextMode::Full
        );
        assert_eq!(
            InteractionForm::Review.default_context_mode(),
            ContextMode::Fresh
        );
    }

    #[test]
    fn test_interaction_form_uses_session_mode() {
        // All forms use SessionMode
        assert!(InteractionForm::Agent.uses_session_mode());
        assert!(InteractionForm::Ask.uses_session_mode());
        assert!(InteractionForm::Discuss.uses_session_mode());
        assert!(InteractionForm::Review.uses_session_mode());
    }

    #[test]
    fn test_interaction_form_uses_agent_policy() {
        assert!(InteractionForm::Agent.uses_agent_policy());
        assert!(!InteractionForm::Ask.uses_agent_policy());
        assert!(!InteractionForm::Discuss.uses_agent_policy());
        assert!(!InteractionForm::Review.uses_agent_policy());
    }

    #[test]
    fn test_interaction_form_uses_execution_params() {
        assert!(InteractionForm::Agent.uses_execution_params());
        assert!(InteractionForm::Ask.uses_execution_params());
        assert!(!InteractionForm::Discuss.uses_execution_params());
        assert!(!InteractionForm::Review.uses_execution_params());
    }

    #[test]
    fn test_interaction_form_serde_roundtrip() {
        for form in [
            InteractionForm::Agent,
            InteractionForm::Ask,
            InteractionForm::Discuss,
            InteractionForm::Review,
        ] {
            let json = serde_json::to_string(&form).unwrap();
            let deserialized: InteractionForm = serde_json::from_str(&json).unwrap();
            assert_eq!(form, deserialized);
        }
    }

    // =========================================================================
    // InteractionId tests
    // =========================================================================

    #[test]
    fn test_interaction_id_display() {
        assert_eq!(format!("{}", InteractionId(42)), "interaction-42");
    }

    #[test]
    fn test_interaction_id_equality() {
        assert_eq!(InteractionId(1), InteractionId(1));
        assert_ne!(InteractionId(1), InteractionId(2));
    }

    // =========================================================================
    // Interaction tests
    // =========================================================================

    #[test]
    fn test_interaction_root() {
        let interaction = Interaction::root(InteractionId(1), InteractionForm::Agent);
        assert_eq!(interaction.id, InteractionId(1));
        assert_eq!(interaction.form, InteractionForm::Agent);
        assert_eq!(interaction.context_mode, ContextMode::Full);
        assert_eq!(interaction.parent, None);
        assert_eq!(interaction.depth, 0);
    }

    #[test]
    fn test_interaction_child() {
        let parent = Interaction::root(InteractionId(1), InteractionForm::Agent);
        let child = Interaction::child(InteractionId(2), InteractionForm::Ask, &parent);

        assert_eq!(child.id, InteractionId(2));
        assert_eq!(child.form, InteractionForm::Ask);
        assert_eq!(child.context_mode, ContextMode::Projected); // Ask default
        assert_eq!(child.parent, Some(InteractionId(1)));
        assert_eq!(child.depth, 1);
    }

    #[test]
    fn test_interaction_with_context_mode() {
        let interaction = Interaction::root(InteractionId(1), InteractionForm::Ask)
            .with_context_mode(ContextMode::Full);
        assert_eq!(interaction.context_mode, ContextMode::Full);
    }

    #[test]
    fn test_interaction_can_spawn() {
        let root = Interaction::root(InteractionId(1), InteractionForm::Agent);
        assert!(root.can_spawn());

        // Build a chain up to max depth
        let mut current = root;
        for i in 1..=DEFAULT_MAX_NESTING_DEPTH {
            let child = Interaction::child(InteractionId(i + 1), InteractionForm::Ask, &current);
            if i < DEFAULT_MAX_NESTING_DEPTH {
                assert!(child.can_spawn(), "depth {} should allow spawning", i);
            } else {
                assert!(!child.can_spawn(), "depth {} should NOT allow spawning", i);
            }
            current = child;
        }
    }

    #[test]
    fn test_interaction_nesting_depth_limit() {
        // Build chain: root(0) → child(1) → child(2) → child(3)
        let root = Interaction::root(InteractionId(0), InteractionForm::Agent);
        let d1 = Interaction::child(InteractionId(1), InteractionForm::Ask, &root);
        let d2 = Interaction::child(InteractionId(2), InteractionForm::Discuss, &d1);
        let d3 = Interaction::child(InteractionId(3), InteractionForm::Agent, &d2);

        assert_eq!(d3.depth, 3);
        assert!(!d3.can_spawn()); // At DEFAULT_MAX_NESTING_DEPTH
    }

    // =========================================================================
    // InteractionTree tests
    // =========================================================================

    #[test]
    fn test_interaction_tree_create_root() {
        let mut tree = InteractionTree::default();
        let root_id = tree.create_root(InteractionForm::Agent);
        let root = tree.get(root_id).expect("root missing");

        assert_eq!(root.id, root_id);
        assert_eq!(root.form, InteractionForm::Agent);
        assert_eq!(root.context_mode, ContextMode::Full);
        assert_eq!(root.parent, None);
        assert_eq!(root.depth, 0);
        assert_eq!(tree.parent_of(root_id), None);
        assert_eq!(tree.children_of(root_id).unwrap().len(), 0);
    }

    #[test]
    fn test_interaction_tree_spawn_child() {
        let mut tree = InteractionTree::default();
        let root_id = tree.create_root(InteractionForm::Agent);
        let child_id = tree
            .spawn_child(root_id, InteractionForm::Ask)
            .expect("spawn child");

        let child = tree.get(child_id).expect("child missing");
        assert_eq!(child.parent, Some(root_id));
        assert_eq!(child.depth, 1);
        assert_eq!(child.context_mode, ContextMode::Projected);

        let children = tree.children_of(root_id).expect("children missing");
        assert_eq!(children, &[child_id]);
        assert_eq!(tree.children_of(child_id).unwrap().len(), 0);
        assert_eq!(tree.parent_of(child_id), Some(root_id));
    }

    #[test]
    fn test_interaction_tree_depth_limit() {
        let mut tree = InteractionTree::default();
        let mut current_id = tree.create_root(InteractionForm::Agent);

        for _ in 0..DEFAULT_MAX_NESTING_DEPTH {
            current_id = tree
                .spawn_child(current_id, InteractionForm::Ask)
                .expect("spawn within depth");
        }

        let err = tree
            .spawn_child(current_id, InteractionForm::Discuss)
            .unwrap_err();
        assert_eq!(
            err,
            SpawnError::MaxDepthExceeded {
                depth: DEFAULT_MAX_NESTING_DEPTH + 1,
                max: DEFAULT_MAX_NESTING_DEPTH,
            }
        );
    }

    #[test]
    fn test_interaction_tree_parent_not_found() {
        let mut tree = InteractionTree::default();
        let err = tree
            .spawn_child(InteractionId(999), InteractionForm::Ask)
            .unwrap_err();
        assert_eq!(err, SpawnError::ParentNotFound(InteractionId(999)));
    }

    #[test]
    fn test_interaction_tree_spawn_child_with_context() {
        let mut tree = InteractionTree::default();
        let root_id = tree.create_root(InteractionForm::Agent);
        let child_id = tree
            .spawn_child_with_context(root_id, InteractionForm::Ask, ContextMode::Full)
            .expect("spawn child with context");
        let child = tree.get(child_id).expect("child missing");
        assert_eq!(child.context_mode, ContextMode::Full);
    }

    // =========================================================================
    // InteractionResult tests
    // =========================================================================

    #[test]
    fn test_ask_result_to_context_injection() {
        let result = InteractionResult::AskResult {
            answer: "The answer is 42.".to_string(),
        };
        let injection = result.to_context_injection();
        assert_eq!(injection, "[Ask Result]: The answer is 42.");
    }

    #[test]
    fn test_ask_result_to_parent_notification() {
        let result = InteractionResult::AskResult {
            answer: "4".to_string(),
        };
        assert_eq!(
            result.to_parent_notification("What is 2+2?"),
            "[Ask] \"What is 2+2?\" → 4"
        );
    }

    #[test]
    fn test_to_parent_notification_truncates_long_query() {
        let result = InteractionResult::AskResult {
            answer: "yes".to_string(),
        };
        let long_query = "a".repeat(100);
        let notification = result.to_parent_notification(&long_query);
        assert_eq!(
            notification,
            format!("[Ask] \"{}...\" → yes", "a".repeat(57))
        );
    }

    #[test]
    fn test_discuss_result_to_parent_notification() {
        let result = InteractionResult::DiscussResult {
            synthesis: "Approach A wins.".to_string(),
            participant_count: 3,
        };
        assert_eq!(
            result.to_parent_notification("Which approach?"),
            "[Discuss (3 models)] \"Which approach?\" → Approach A wins."
        );
    }

    #[test]
    fn test_agent_result_to_parent_notification() {
        let result = InteractionResult::AgentResult {
            summary: "README updated.".to_string(),
            success: true,
        };
        assert_eq!(
            result.to_parent_notification("Update the README"),
            "[Agent (completed)] \"Update the README\" → README updated."
        );
    }

    #[test]
    fn test_discuss_result_to_context_injection() {
        let result = InteractionResult::DiscussResult {
            synthesis: "Consensus reached on approach A.".to_string(),
            participant_count: 3,
        };
        let injection = result.to_context_injection();
        assert_eq!(
            injection,
            "[Discuss Result (3 models)]: Consensus reached on approach A."
        );
    }

    #[test]
    fn test_agent_result_to_context_injection() {
        let success = InteractionResult::AgentResult {
            summary: "README updated successfully.".to_string(),
            success: true,
        };
        assert_eq!(
            success.to_context_injection(),
            "[Agent Result (completed)]: README updated successfully."
        );

        let failure = InteractionResult::AgentResult {
            summary: "Build failed.".to_string(),
            success: false,
        };
        assert_eq!(
            failure.to_context_injection(),
            "[Agent Result (failed)]: Build failed."
        );
    }

    #[test]
    fn test_review_result_to_context_injection() {
        let result = InteractionResult::ReviewResult {
            approved: true,
            quorum_met: true,
            votes: vec![Vote::approve("claude-opus-4.5", "Looks safe")],
            synthesis: Some(SynthesisResult::new(
                "claude-opus-4.5",
                "Overall the change is sound.",
            )),
            synthesis_error: None,
            review_tools: ReviewTools::None,
            review_tool_names: Vec::new(),
        };
        assert_eq!(
            result.to_context_injection(),
            "[Review Result (approved)]: Overall the change is sound."
        );
    }

    #[test]
    fn test_review_result_to_parent_notification() {
        let result = InteractionResult::ReviewResult {
            approved: false,
            quorum_met: true,
            votes: vec![Vote::reject("gpt-5.3-codex", "Missing tests")],
            synthesis: Some(SynthesisResult::new(
                "claude-opus-4.5",
                "Needs more test coverage.",
            )),
            synthesis_error: None,
            review_tools: ReviewTools::None,
            review_tool_names: Vec::new(),
        };
        assert_eq!(
            result.to_parent_notification("Review PR #123"),
            "[Review (rejected)] \"Review PR #123\" → Needs more test coverage."
        );
    }

    #[test]
    fn test_review_result_quorum_not_met_has_no_synthesis() {
        let result = InteractionResult::ReviewResult {
            approved: false,
            quorum_met: false,
            votes: vec![
                Vote::approve("claude-opus-4.5", "Looks safe"),
                Vote::model_error("unknown-model", "unavailable"),
            ],
            synthesis: None,
            synthesis_error: None,
            review_tools: ReviewTools::None,
            review_tool_names: Vec::new(),
        };
        assert_eq!(
            result.to_context_injection(),
            "[Review Result (quorum not met)]: 1 of 2 review models cast a vote"
        );
        assert_eq!(
            result.to_parent_notification("Review PR #123"),
            "[Review (quorum not met)] \"Review PR #123\" → 1 of 2 review models cast a vote"
        );
    }

    // #405: the votes met the quorum but the moderator gave no synthesis.
    // The summary says why, and carries every vote's model and verdict and
    // the full reasoning of the votes cast, so the parent still sees what
    // the review found.
    #[test]
    fn test_review_result_without_synthesis_to_context_injection() {
        let result = InteractionResult::ReviewResult {
            approved: true,
            quorum_met: true,
            votes: vec![
                Vote::approve("claude-opus-4.5", "Looks safe.\n\nVERDICT: APPROVE"),
                Vote::approve("gpt-5.3-codex", "No issues found.\n\nVERDICT: APPROVE"),
                Vote::timed_out("gemini-3-pro", "This vote timed out."),
            ],
            synthesis: None,
            synthesis_error: Some(
                "the moderator claude-opus-4.5 did not answer within 90 seconds \
                 (review.synthesis_timeout_secs)"
                    .to_string(),
            ),
            review_tools: ReviewTools::None,
            review_tool_names: Vec::new(),
        };
        assert_eq!(
            result.to_context_injection(),
            "[Review Result (approved)]: No synthesis: the moderator claude-opus-4.5 did not \
             answer within 90 seconds (review.synthesis_timeout_secs)\n\
             2 of 3 review models cast a vote:\n\
             [claude-opus-4.5: approve]\n\
             Looks safe.\n\nVERDICT: APPROVE\n\
             [gpt-5.3-codex: approve]\n\
             No issues found.\n\nVERDICT: APPROVE\n\
             [gemini-3-pro: timed_out]"
        );
    }

    #[test]
    fn test_review_result_without_synthesis_to_parent_notification() {
        let result = InteractionResult::ReviewResult {
            approved: false,
            quorum_met: true,
            votes: vec![
                Vote::reject("gpt-5.3-codex", "Missing tests.\n\nVERDICT: REJECT"),
                Vote::reject("claude-opus-4.5", "Unsafe unwrap.\n\nVERDICT: REJECT"),
                Vote::model_error("gemini-3-pro", "unavailable"),
            ],
            synthesis: None,
            synthesis_error: Some("moderator session failed: boom".to_string()),
            review_tools: ReviewTools::None,
            review_tool_names: Vec::new(),
        };
        assert_eq!(
            result.to_parent_notification("Review PR #123"),
            "[Review (rejected)] \"Review PR #123\" → No synthesis: moderator session failed: boom\n\
             2 of 3 review models cast a vote:\n\
             [gpt-5.3-codex: reject]\n\
             Missing tests.\n\nVERDICT: REJECT\n\
             [claude-opus-4.5: reject]\n\
             Unsafe unwrap.\n\nVERDICT: REJECT\n\
             [gemini-3-pro: model_error]"
        );
    }
}
