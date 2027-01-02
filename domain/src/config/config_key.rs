//! Config key registry for runtime config access.
//!
//! Defines metadata for known configuration keys: name, description,
//! mutability, and valid values. Used by [`ConfigAccessorPort`] and
//! future `:config set` / Lua `quorum.config` API.

/// Whether a config key can be changed at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability {
    /// Can be changed at runtime (e.g., via TUI commands).
    Mutable,
    /// Set at initialization; cannot be changed during a session.
    ReadOnly,
}

/// Metadata for a single config key.
#[derive(Debug, Clone)]
pub struct ConfigKeyInfo {
    /// Dotted key path (e.g., `"agent.consensus_level"`).
    pub key: &'static str,
    /// Human-readable description.
    pub description: &'static str,
    /// Whether this key can be changed at runtime.
    pub mutability: Mutability,
    /// Valid string values (empty if freeform).
    pub valid_values: &'static [&'static str],
}

/// All known config keys with their metadata.
pub fn known_keys() -> &'static [ConfigKeyInfo] {
    &KNOWN_KEYS
}

/// Look up a config key by its dotted path.
pub fn lookup_key(key: &str) -> Option<&'static ConfigKeyInfo> {
    KNOWN_KEYS.iter().find(|k| k.key == key)
}

static KNOWN_KEYS: [ConfigKeyInfo; 41] = [
    // ==================== agent.* (SessionMode + AgentPolicy) ====================
    ConfigKeyInfo {
        key: "agent.consensus_level",
        description: "Consensus level: solo or ensemble",
        mutability: Mutability::Mutable,
        valid_values: &["solo", "ensemble"],
    },
    ConfigKeyInfo {
        key: "agent.phase_scope",
        description: "Phase scope: full, fast, or plan-only",
        mutability: Mutability::Mutable,
        valid_values: &["full", "fast", "plan-only"],
    },
    ConfigKeyInfo {
        key: "agent.strategy",
        description: "Orchestration strategy: quorum or debate",
        mutability: Mutability::Mutable,
        valid_values: &["quorum", "debate"],
    },
    ConfigKeyInfo {
        key: "agent.hil_mode",
        description: "Human-in-the-loop mode",
        mutability: Mutability::Mutable,
        valid_values: &["interactive", "auto_reject", "auto_approve"],
    },
    ConfigKeyInfo {
        key: "agent.max_plan_revisions",
        description: "Maximum plan revision attempts",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== debate.* (DebateConfig) ====================
    ConfigKeyInfo {
        key: "debate.models",
        description: "Debate roster (empty falls back to models.participants)",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "debate.max_rounds",
        description: "Maximum number of debate rounds",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "debate.intensity",
        description: "Debate intensity: mild or strong",
        mutability: Mutability::Mutable,
        valid_values: &["mild", "strong"],
    },
    ConfigKeyInfo {
        key: "debate.allow_interjection",
        description: "Whether third-party models can interject during the debate",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== models.* (ModelConfig) ====================
    ConfigKeyInfo {
        key: "models.exploration",
        description: "Model for context gathering",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "models.decision",
        description: "Model for planning and decisions",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "models.review",
        description: "Models for review phases",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "models.participants",
        description: "Models for Quorum Discussion",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "models.moderator",
        description: "Model for Quorum Synthesis",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "models.ask",
        description: "Model for lightweight Q&A",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== execution.* (ExecutionParams) ====================
    ConfigKeyInfo {
        key: "execution.max_iterations",
        description: "Maximum agent iterations",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "execution.max_tool_turns",
        description: "Maximum tool call turns per iteration",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== output.* ====================
    ConfigKeyInfo {
        key: "output.format",
        description: "Output format: full, synthesis, or json",
        mutability: Mutability::Mutable,
        valid_values: &["full", "synthesis", "json"],
    },
    ConfigKeyInfo {
        key: "output.color",
        description: "Enable colored terminal output",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== repl.* ====================
    ConfigKeyInfo {
        key: "repl.show_progress",
        description: "Show progress indicators",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "repl.history_file",
        description: "Path to REPL history file",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== context_budget.* ====================
    ConfigKeyInfo {
        key: "context_budget.max_entry_bytes",
        description: "Maximum bytes for a single task result",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "context_budget.max_total_bytes",
        description: "Maximum bytes for entire results buffer",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "context_budget.recent_full_count",
        description: "Number of recent results to keep in full",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== tui.input.* ====================
    ConfigKeyInfo {
        key: "tui.input.submit_key",
        description: "Key binding to submit input",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "tui.input.newline_key",
        description: "Key binding to insert newline",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "tui.input.editor_key",
        description: "Key to launch external editor",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "tui.input.editor_action",
        description: "Action after editor closes",
        mutability: Mutability::Mutable,
        valid_values: &["return_to_insert", "submit"],
    },
    ConfigKeyInfo {
        key: "tui.input.max_height",
        description: "Maximum input area height in lines",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "tui.input.dynamic_height",
        description: "Input area grows with content",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "tui.input.context_header",
        description: "Show context header in editor",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== tui.layout.* ====================
    ConfigKeyInfo {
        key: "tui.layout.preset",
        description: "TUI layout preset",
        mutability: Mutability::Mutable,
        valid_values: &["default", "minimal", "wide", "stacked"],
    },
    ConfigKeyInfo {
        key: "tui.layout.flex_threshold",
        description: "Responsive layout width threshold",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== supervisor.* ====================
    ConfigKeyInfo {
        key: "supervisor.reporter",
        description: "Supervisor status reporting: auto (enabled when a supervisor env like herdr is detected) or none",
        mutability: Mutability::Mutable,
        valid_values: &["auto", "none"],
    },
    // ==================== review.* ====================
    ConfigKeyInfo {
        key: "review.quorum",
        description: "Headless review quorum floor: majority (more than half of models.review must cast a vote) or all",
        mutability: Mutability::Mutable,
        valid_values: &["majority", "all"],
    },
    ConfigKeyInfo {
        key: "review.tools",
        description: "Tools the headless review's voting models may use: none (text only) or read (the tools marked for review votes, by default read_file, glob_search and grep_search on the working directory)",
        mutability: Mutability::Mutable,
        valid_values: &["none", "read"],
    },
    ConfigKeyInfo {
        key: "review.max_tool_turns",
        description: "Tool turn limit of each headless review vote with review.tools = read (an integer of at least 1; default 10)",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "review.vote_timeout_secs",
        description: "Seconds the headless review waits for the votes; a vote that has not answered by then is recorded as timed_out and not counted (an integer of at least 1; default 300)",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    ConfigKeyInfo {
        key: "review.synthesis_timeout_secs",
        description: "Seconds the headless review waits for the moderator; without a synthesis by then, the review returns the votes and the tally only (an integer of at least 1; default 90)",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== response.* ====================
    ConfigKeyInfo {
        key: "response.style",
        description: "How models write their responses (language and tone), appended to every session's system prompt; empty adds nothing",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
    // ==================== context.* ====================
    ConfigKeyInfo {
        key: "context.home_claude_md",
        description: "Read ~/.claude/CLAUDE.md as the user's global instructions for Agent context gathering (default false); never primary, so exploration still runs, and /init never reads it",
        mutability: Mutability::Mutable,
        valid_values: &[],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_known_keys_not_empty() {
        assert!(!known_keys().is_empty());
    }

    #[test]
    fn test_lookup_existing_key() {
        let key = lookup_key("agent.consensus_level");
        assert!(key.is_some());
        let info = key.unwrap();
        assert_eq!(info.mutability, Mutability::Mutable);
        assert!(info.valid_values.contains(&"solo"));
        assert!(info.valid_values.contains(&"ensemble"));
    }

    #[test]
    fn test_lookup_nonexistent_key() {
        assert!(lookup_key("nonexistent.key").is_none());
    }

    #[test]
    fn test_all_keys_mutable() {
        // All 39 keys are mutable
        let mutable: Vec<_> = known_keys()
            .iter()
            .filter(|k| k.mutability == Mutability::Mutable)
            .collect();
        assert_eq!(mutable.len(), 41);
    }

    #[test]
    fn test_no_readonly_keys() {
        let readonly: Vec<_> = known_keys()
            .iter()
            .filter(|k| k.mutability == Mutability::ReadOnly)
            .collect();
        assert_eq!(readonly.len(), 0);
    }

    #[test]
    fn test_debate_keys() {
        assert!(lookup_key("debate.models").is_some());
        assert!(lookup_key("debate.max_rounds").is_some());
        let intensity = lookup_key("debate.intensity").unwrap();
        assert!(intensity.valid_values.contains(&"mild"));
        assert!(intensity.valid_values.contains(&"strong"));
        assert!(lookup_key("debate.allow_interjection").is_some());
    }

    #[test]
    fn test_new_model_keys() {
        assert!(lookup_key("models.participants").is_some());
        assert!(lookup_key("models.moderator").is_some());
        assert!(lookup_key("models.ask").is_some());
    }

    #[test]
    fn test_output_keys() {
        let format = lookup_key("output.format").unwrap();
        assert!(format.valid_values.contains(&"synthesis"));
        assert!(lookup_key("output.color").is_some());
    }

    #[test]
    fn test_context_budget_keys() {
        assert!(lookup_key("context_budget.max_entry_bytes").is_some());
        assert!(lookup_key("context_budget.max_total_bytes").is_some());
        assert!(lookup_key("context_budget.recent_full_count").is_some());
    }

    #[test]
    fn test_tui_input_keys() {
        assert!(lookup_key("tui.input.submit_key").is_some());
        assert!(lookup_key("tui.input.newline_key").is_some());
        assert!(lookup_key("tui.input.editor_key").is_some());
        let editor_action = lookup_key("tui.input.editor_action").unwrap();
        assert!(editor_action.valid_values.contains(&"return_to_insert"));
        assert!(editor_action.valid_values.contains(&"submit"));
        assert!(lookup_key("tui.input.max_height").is_some());
        assert!(lookup_key("tui.input.dynamic_height").is_some());
        assert!(lookup_key("tui.input.context_header").is_some());
    }

    #[test]
    fn test_tui_layout_keys() {
        let preset = lookup_key("tui.layout.preset").unwrap();
        assert!(preset.valid_values.contains(&"default"));
        assert!(preset.valid_values.contains(&"minimal"));
        assert!(preset.valid_values.contains(&"wide"));
        assert!(preset.valid_values.contains(&"stacked"));
        assert!(lookup_key("tui.layout.flex_threshold").is_some());
    }

    #[test]
    fn test_supervisor_key() {
        let reporter = lookup_key("supervisor.reporter").unwrap();
        assert!(reporter.valid_values.contains(&"auto"));
        assert!(reporter.valid_values.contains(&"none"));
    }

    #[test]
    fn test_review_quorum_key() {
        let quorum = lookup_key("review.quorum").unwrap();
        assert_eq!(quorum.mutability, Mutability::Mutable);
        assert_eq!(quorum.valid_values, &["majority", "all"]);
    }

    #[test]
    fn test_review_max_tool_turns_key() {
        let key = lookup_key("review.max_tool_turns").unwrap();
        assert_eq!(key.mutability, Mutability::Mutable);
        // An integer, like the other limits
        assert!(key.valid_values.is_empty());
    }

    // #405
    #[test]
    fn test_review_timeout_keys() {
        for name in ["review.vote_timeout_secs", "review.synthesis_timeout_secs"] {
            let key = lookup_key(name).unwrap();
            assert_eq!(key.mutability, Mutability::Mutable);
            assert!(key.valid_values.is_empty());
        }
    }

    #[test]
    fn test_response_style_key() {
        let style = lookup_key("response.style").unwrap();
        assert_eq!(style.mutability, Mutability::Mutable);
        // Freeform: any language and tone the user writes
        assert!(style.valid_values.is_empty());
    }

    #[test]
    fn test_context_home_claude_md_key() {
        let key = lookup_key("context.home_claude_md").unwrap();
        assert_eq!(key.mutability, Mutability::Mutable);
        // Boolean, like the other on/off keys
        assert!(key.valid_values.is_empty());
    }
}
