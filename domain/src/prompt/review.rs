//! Prompt templates for headless PR/diff review (#300, RFC Discussion #304 D2).
//!
//! Unlike [`AgentPromptTemplate`](super::AgentPromptTemplate)'s `plan_review`/
//! `action_review` (which review agent-internal artifacts), these templates
//! review an external diff — with optional PR metadata and a reviewer-supplied
//! focus — so the "subject under review" is built once via [`build_material`]
//! and then reused for both the per-model vote prompt and the moderator's
//! synthesis prompt.

use crate::quorum::{Vote, VoteVerdict};

/// Templates for generating PR/diff review prompts.
pub struct ReviewPromptTemplate;

impl ReviewPromptTemplate {
    /// Combine optional PR context, optional focus instructions, and the diff
    /// itself into the single "review material" string reused by both the
    /// vote and synthesis prompts.
    pub fn build_material(diff: &str, focus: Option<&str>, pr_context: Option<&str>) -> String {
        let mut material = String::new();
        if let Some(pr_context) = pr_context {
            material.push_str("## Pull Request\n\n");
            material.push_str(pr_context);
            material.push_str("\n\n");
        }
        if let Some(focus) = focus {
            material.push_str("## Review Focus\n\n");
            material.push_str(focus);
            material.push_str("\n\n");
        }
        material.push_str("## Diff\n\n```diff\n");
        material.push_str(diff.trim_end());
        material.push_str("\n```");
        material
    }

    /// System prompt for the per-model vote phase.
    ///
    /// Asks for the same verdict line as [`Self::review_prompt`]: the vote is
    /// read only from that line
    /// ([`parse_review_verdict`](crate::quorum::parse_review_verdict), #340).
    pub fn review_system() -> &'static str {
        r#"You are a senior software engineer performing a code review as one voice
in a multi-model quorum. Other models are reviewing the same diff independently
and will not see your response. Focus on correctness bugs, security issues, and
significant design problems — not style nits.
End every response with exactly one verdict line, on a line of its own:
VERDICT: APPROVE
or
VERDICT: REJECT
Write nothing after the verdict line.
A response without a verdict line is not counted as a vote."#
    }

    /// The sentence that [`Self::review_tools_system`] adds to
    /// [`Self::review_system`] for a vote with read tools (#388), naming
    /// `tool_names`, the tools the vote is given, in their order (#402): one
    /// as `the X tool`, two as `the X and Y tools`, more as
    /// `the X, Y and Z tools`. With the three default read tools it is the
    /// sentence of #388 unchanged. (The review never passes an empty list:
    /// it fails without a tool to give; an empty list reads `the tools`.)
    ///
    /// Without it, `claude-sonnet-5.5` voted without calling a tool in 3 of 3
    /// runs on Copilot CLI 1.0.122; with it, all three checked models read
    /// the repository before they voted.
    pub fn read_tools_sentence(tool_names: &[&str]) -> String {
        let tools = match tool_names {
            [] => "the tools".to_string(),
            [only] => format!("the {} tool", only),
            [init @ .., last] => format!("the {} and {} tools", init.join(", "), last),
        };
        format!(
            "You can read the repository at the reviewed commit with {}. Before you vote, use them to check what the diff alone cannot show, such as the callers of changed functions, the definitions the diff relies on, and the existing tests. You have a limited number of tool turns, so read only what you need.",
            tools
        )
    }

    /// System prompt for the per-model vote phase when the voting models may
    /// read the repository with quorum's read tools (`review.tools = read`,
    /// #388): [`Self::review_system`] followed by
    /// [`Self::read_tools_sentence`] of `tool_names` on a new line.
    ///
    /// The vote without tools keeps [`Self::review_system`], and the
    /// moderator keeps [`Self::synthesis_system`].
    pub fn review_tools_system(tool_names: &[&str]) -> String {
        format!(
            "{}\n{}",
            Self::review_system(),
            Self::read_tools_sentence(tool_names)
        )
    }

    /// Generates the user prompt for the per-model vote phase.
    ///
    /// The response must end with a `VERDICT: APPROVE` or `VERDICT: REJECT`
    /// line; a response without one is recorded as `no_verdict` and not
    /// counted (#340).
    pub fn review_prompt(material: &str) -> String {
        format!(
            r#"## Task

Review the following pull request diff and vote APPROVE or REJECT.

{material}

## Review Instructions

Evaluate the diff for:
1. **Correctness**: Does the code do what it appears to intend? Any logic bugs?
2. **Safety**: Security issues, data loss risks, or unhandled edge cases?
3. **Completeness**: Is anything obviously missing (e.g. tests for new behavior)?
4. **Design**: Are there significant design or maintainability concerns?

Provide your assessment with:
- Specific findings (if any), each with a file/line reference when possible
- A verdict line as the very last line of your response

## Verdict Line

End your response with exactly one of these two lines, written exactly as
shown, with nothing else on that line:

VERDICT: APPROVE

VERDICT: REJECT

The verdict line must be the last line of your response: write nothing after it.
A response without a verdict line is not counted as a vote."#,
            material = material
        )
    }

    /// System prompt for the moderator's synthesis phase.
    pub fn synthesis_system() -> &'static str {
        r#"You are the moderator synthesizing independent code review votes from
multiple models into a single, unified review.
Your task is to:
1. Summarize the overall recommendation and why
2. Consolidate findings that multiple reviewers agree on
3. Note any disagreements between reviewers and assess which position is better supported
4. Produce a review a human (or CI) can act on directly

Be balanced and specific. Give weight to well-reasoned, concrete findings over vague concerns."#
    }

    /// Generates the user prompt for the moderator's synthesis phase.
    pub fn synthesis_prompt(material: &str, votes: &[Vote]) -> String {
        let mut prompt = format!(
            r#"{material}

## Reviewer Votes
"#,
            material = material
        );

        for vote in votes {
            let verdict = match vote.verdict {
                VoteVerdict::Approve => "APPROVE",
                VoteVerdict::Reject => "REJECT",
                VoteVerdict::Abstain => "ABSTAIN",
                VoteVerdict::ModelError => "ERROR (no vote)",
                VoteVerdict::NoVerdict => "NO VERDICT (not counted)",
                VoteVerdict::TimedOut => "TIMED OUT (no vote)",
            };
            prompt.push_str(&format!(
                "\n--- {} ({}) ---\n{}\n",
                vote.model, verdict, vote.reasoning
            ));
        }

        prompt.push_str(
            r#"
## Instructions

Based on all votes above, write a unified review in markdown with:

1. **Recommendation**: APPROVE or REJECT, and a one-paragraph summary of why
2. **Key Findings**: Consolidated, deduplicated findings (bullet list)
3. **Disagreements**: Where reviewers disagreed and your assessment of which is better supported (bullet list, omit if none)"#,
        );

        prompt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_material_diff_only() {
        let material = ReviewPromptTemplate::build_material("diff --git a b", None, None);
        assert!(material.contains("## Diff"));
        assert!(material.contains("diff --git a b"));
        assert!(!material.contains("## Pull Request"));
        assert!(!material.contains("## Review Focus"));
    }

    #[test]
    fn test_build_material_with_pr_and_focus() {
        let material = ReviewPromptTemplate::build_material(
            "diff --git a b",
            Some("Concurrency safety"),
            Some("PR #123: Fix the bug"),
        );
        assert!(material.contains("## Pull Request"));
        assert!(material.contains("PR #123: Fix the bug"));
        assert!(material.contains("## Review Focus"));
        assert!(material.contains("Concurrency safety"));
        // PR context must appear before focus, and focus before the diff
        let pr_pos = material.find("## Pull Request").unwrap();
        let focus_pos = material.find("## Review Focus").unwrap();
        let diff_pos = material.find("## Diff").unwrap();
        assert!(pr_pos < focus_pos);
        assert!(focus_pos < diff_pos);
    }

    /// The three read tools a review vote is given by default (#402).
    const DEFAULT_READ_TOOLS: [&str; 3] = ["read_file", "glob_search", "grep_search"];

    // #388: the vote with read tools gets the vote's system prompt with the
    // read-tools sentence after it, and nothing else changes.
    #[test]
    fn test_review_tools_system_is_review_system_and_read_tools_sentence() {
        let system = ReviewPromptTemplate::review_tools_system(&DEFAULT_READ_TOOLS);
        assert_eq!(
            system,
            format!(
                "{}\n{}",
                ReviewPromptTemplate::review_system(),
                ReviewPromptTemplate::read_tools_sentence(&DEFAULT_READ_TOOLS)
            )
        );
        assert!(!ReviewPromptTemplate::review_system().contains("read_file"));
        assert!(!ReviewPromptTemplate::synthesis_system().contains("read_file"));
    }

    // #402: with the three default read tools, the sentence is the one the
    // vote got before the names came from the tools' marks (#388), to the
    // character.
    #[test]
    fn test_read_tools_sentence_with_the_default_tools_is_unchanged() {
        assert_eq!(
            ReviewPromptTemplate::read_tools_sentence(&DEFAULT_READ_TOOLS),
            "You can read the repository at the reviewed commit with the read_file, glob_search and grep_search tools. Before you vote, use them to check what the diff alone cannot show, such as the callers of changed functions, the definitions the diff relies on, and the existing tests. You have a limited number of tool turns, so read only what you need."
        );
    }

    // #402: the sentence names the tools it is given, in their order: one as
    // `the X tool`, two as `the X and Y tools`, more as `the X, Y and Z tools`.
    #[test]
    fn test_read_tools_sentence_lists_the_tools_it_is_given() {
        let opening = |names: &[&str]| {
            let sentence = ReviewPromptTemplate::read_tools_sentence(names);
            let (opening, rest) = sentence
                .split_once(". Before you vote, ")
                .expect("the sentence goes on after the tool names");
            assert!(rest.ends_with("so read only what you need."));
            opening.to_string()
        };
        assert_eq!(
            opening(&["read_file"]),
            "You can read the repository at the reviewed commit with the read_file tool"
        );
        assert_eq!(
            opening(&["grep_search", "read_file"]),
            "You can read the repository at the reviewed commit with the grep_search and read_file tools"
        );
        assert_eq!(
            opening(&["read_file", "list_dir", "glob_search", "grep_search"]),
            "You can read the repository at the reviewed commit with the read_file, list_dir, glob_search and grep_search tools"
        );
    }

    #[test]
    fn test_review_prompt_contains_material_and_instructions() {
        let material = ReviewPromptTemplate::build_material("diff --git a b", None, None);
        let prompt = ReviewPromptTemplate::review_prompt(&material);
        assert!(prompt.contains("diff --git a b"));
        assert!(prompt.contains("APPROVE or REJECT"));
        assert!(prompt.contains("VERDICT: APPROVE"));
        assert!(prompt.contains("VERDICT: REJECT"));
    }

    // #340: the verdict lines both prompts show as examples must be exactly
    // the lines `parse_review_verdict` reads, so a model that copies an
    // example line verbatim casts the vote it means.
    #[test]
    fn test_review_prompts_example_verdict_lines_parse() {
        use crate::quorum::{ReviewVerdict, parse_review_verdict};

        let material = ReviewPromptTemplate::build_material("diff --git a b", None, None);
        for text in [
            ReviewPromptTemplate::review_system().to_string(),
            ReviewPromptTemplate::review_tools_system(&DEFAULT_READ_TOOLS),
            ReviewPromptTemplate::review_prompt(&material),
        ] {
            let examples: Vec<ReviewVerdict> = text
                .lines()
                .filter(|line| line.trim_start().starts_with("VERDICT:"))
                .map(parse_review_verdict)
                .collect();
            assert_eq!(
                examples,
                vec![ReviewVerdict::Approve, ReviewVerdict::Reject],
                "each prompt shows one APPROVE and one REJECT example line"
            );
            // #361: only the last non-empty line is read, so nothing may follow it.
            assert!(text.to_lowercase().contains("write nothing after"));
        }
    }

    #[test]
    fn test_synthesis_prompt_includes_votes() {
        let material = ReviewPromptTemplate::build_material("diff --git a b", None, None);
        let votes = vec![
            Vote::approve("claude-opus-4.5", "Looks safe"),
            Vote::reject("gpt-5.3-codex", "Missing test coverage"),
        ];
        let prompt = ReviewPromptTemplate::synthesis_prompt(&material, &votes);

        assert!(prompt.contains("claude-opus-4.5"));
        assert!(prompt.contains("APPROVE"));
        assert!(prompt.contains("Looks safe"));
        assert!(prompt.contains("gpt-5.3-codex"));
        assert!(prompt.contains("REJECT"));
        assert!(prompt.contains("Missing test coverage"));
        assert!(prompt.contains("Recommendation"));
    }

    // #340: a no-verdict vote reaches the moderator with its full response,
    // labelled so it is not mistaken for a rejection.
    #[test]
    fn test_synthesis_prompt_labels_no_verdict_votes() {
        let material = ReviewPromptTemplate::build_material("diff --git a b", None, None);
        let votes = vec![
            Vote::approve("claude-opus-4.5", "Looks safe\n\nVERDICT: APPROVE"),
            Vote::no_verdict("claude-sonnet-5.5", "Let me check the repo first."),
        ];
        let prompt = ReviewPromptTemplate::synthesis_prompt(&material, &votes);

        assert!(prompt.contains("--- claude-sonnet-5.5 (NO VERDICT (not counted)) ---"));
        assert!(prompt.contains("Let me check the repo first."));
        assert!(!prompt.contains("claude-sonnet-5.5 (REJECT)"));
    }
}
