//! Response style instruction (#353).
//!
//! The `response.style` config key lets the user say how models should write
//! their responses (language and tone), e.g. `"日本語で、くだけた口調で答える"`.
//! copilot-quorum appends the instruction built here to the system prompt of
//! every session it creates (see `ResponseStyleGateway` in the application
//! layer), so a new prompt template never forgets it.
//!
//! The instruction is the user's style followed by fixed rules. The rules
//! keep a style from breaking what copilot-quorum reads mechanically from a
//! response ([`crate::quorum::parsing`]): verdict lines, keywords, scores,
//! Debate labels, JSON and tool calls must stay exactly as the task asks.

/// Maximum length of a `response.style` value, in characters (after trimming).
///
/// A style is a sentence or two about language and tone; the cap keeps a
/// pasted document from being appended to every system prompt.
pub const RESPONSE_STYLE_MAX_CHARS: usize = 500;

/// Normalize a `response.style` value: trim surrounding whitespace.
///
/// Returns `None` when nothing is left, which means "no style": copilot-quorum
/// adds no instruction at all.
pub fn normalize_response_style(style: &str) -> Option<&str> {
    let trimmed = style.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Fixed rules appended after the user's style.
///
/// 1. The style changes only the language and tone of the prose, never the
///    evaluation or conclusions.
/// 2. Everything the task's instructions specify (words, labels, headings,
///    delimiters, structure) is written exactly as specified, without
///    translation or alteration — not only `review`'s verdict line, but every
///    form [`crate::quorum::parsing`] reads, plus JSON and tool calls.
const RESPONSE_STYLE_RULES: &str = r#"This style applies only to the language and tone of your prose. It must not change your evaluation, findings, scores, verdicts, or conclusions.

Whatever the style, write every word, label, heading, delimiter, and structure that the task's instructions specify exactly as specified, without translating or altering it, and keep it where the instructions place it (for example, a line the task asks for at the start or at the end of your response). This applies to everything a program reads from your response, not only verdict lines:
- keywords such as APPROVE, REJECT, SUCCESS, and FAILURE
- verdict and label lines such as `VERDICT: APPROVE`, `VERDICT: SETTLED`, `CLAIM:`, `EVIDENCE:`, `SEVERITY: MAJOR`, `REBUTTAL_ID:`, `RULING: ACCEPTED`, and `DIVERGENT: YES`
- scores and numbers, written with ASCII digits (for example `8/10`)
- JSON, with its keys and structure unchanged
- tool calls and their arguments
Do not translate code, file paths, commands, or identifiers either. If the style above conflicts with these rules, follow these rules."#;

/// Templates for the `response.style` instruction.
pub struct ResponseStylePromptTemplate;

impl ResponseStylePromptTemplate {
    /// Build the instruction for `style`: the user's style, then the fixed
    /// rules.
    ///
    /// `style` is used as given; callers pass a value already normalized by
    /// [`normalize_response_style`].
    pub fn instruction(style: &str) -> String {
        format!(
            "## Response Style\n\nWrite your responses in this style:\n\n{style}\n\n{RESPONSE_STYLE_RULES}"
        )
    }

    /// Append the instruction for `style` to the end of `system_prompt`.
    ///
    /// An empty (or whitespace-only) `system_prompt` yields the instruction
    /// alone.
    pub fn append_to(system_prompt: &str, style: &str) -> String {
        let instruction = Self::instruction(style);
        if system_prompt.trim().is_empty() {
            instruction
        } else {
            format!("{system_prompt}\n\n{instruction}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quorum::ObjectionSeverity;
    use crate::quorum::parsing::{
        ReviewVerdict, parse_debate_verdict, parse_divergence_check, parse_final_review_response,
        parse_moderator_rulings, parse_opponent_rebuttals, parse_review_verdict, parse_vote_score,
    };

    const STYLE: &str = "日本語で、くだけた口調で答える。敬語は使わない";

    // ==================== normalize_response_style ====================

    #[test]
    fn normalize_trims_surrounding_whitespace() {
        assert_eq!(
            normalize_response_style("  日本語で答える \n"),
            Some("日本語で答える")
        );
    }

    #[test]
    fn normalize_treats_blank_as_no_style() {
        assert_eq!(normalize_response_style(""), None);
        assert_eq!(normalize_response_style("   \n\t "), None);
    }

    // ==================== instruction ====================

    #[test]
    fn instruction_contains_the_user_style() {
        let instruction = ResponseStylePromptTemplate::instruction(STYLE);
        assert!(instruction.contains(STYLE));
    }

    #[test]
    fn instruction_puts_the_rules_after_the_user_style() {
        let instruction = ResponseStylePromptTemplate::instruction(STYLE);
        let style_at = instruction.find(STYLE).unwrap();
        let rules_at = instruction.find(RESPONSE_STYLE_RULES).unwrap();
        assert!(style_at < rules_at);
        assert!(instruction.ends_with(RESPONSE_STYLE_RULES));
    }

    /// Requirement 1: the style affects only language and tone, never the
    /// evaluation or conclusions.
    #[test]
    fn instruction_limits_the_style_to_language_and_tone() {
        let instruction = ResponseStylePromptTemplate::instruction(STYLE);
        assert!(instruction.contains("applies only to the language and tone of your prose"));
        assert!(instruction.contains(
            "must not change your evaluation, findings, scores, verdicts, or conclusions"
        ));
    }

    /// Requirement 2: everything the task specifies is written verbatim, not
    /// only `review`'s verdict line.
    #[test]
    fn instruction_requires_task_specified_forms_verbatim() {
        let instruction = ResponseStylePromptTemplate::instruction(STYLE);
        assert!(instruction.contains(
            "write every word, label, heading, delimiter, and structure that the task's \
             instructions specify exactly as specified, without translating or altering it"
        ));
        assert!(instruction.contains("keep it where the instructions place it"));
        assert!(instruction.contains("not only verdict lines"));
        // What `parsing.rs` reads, plus JSON and tool calls
        for form in [
            "APPROVE",
            "REJECT",
            "SUCCESS",
            "FAILURE",
            "`VERDICT: APPROVE`",
            "`VERDICT: SETTLED`",
            "`CLAIM:`",
            "`SEVERITY: MAJOR`",
            "`RULING: ACCEPTED`",
            "`DIVERGENT: YES`",
            "ASCII digits",
            "JSON, with its keys and structure unchanged",
            "tool calls and their arguments",
        ] {
            assert!(instruction.contains(form), "missing: {form}");
        }
        assert!(instruction.contains("If the style above conflicts with these rules"));
    }

    // ==================== append_to ====================

    #[test]
    fn append_to_puts_the_instruction_at_the_end() {
        let system = "You are a reviewer.\nVERDICT: APPROVE\nor\nVERDICT: REJECT";
        let styled = ResponseStylePromptTemplate::append_to(system, STYLE);
        assert!(styled.starts_with(system));
        assert!(styled.ends_with(&ResponseStylePromptTemplate::instruction(STYLE)));
        assert_eq!(
            styled,
            format!(
                "{system}\n\n{}",
                ResponseStylePromptTemplate::instruction(STYLE)
            )
        );
    }

    #[test]
    fn append_to_blank_system_prompt_yields_the_instruction_alone() {
        assert_eq!(
            ResponseStylePromptTemplate::append_to("  ", STYLE),
            ResponseStylePromptTemplate::instruction(STYLE)
        );
    }

    // ==================== Japanese responses stay readable ====================
    //
    // These responses follow the instruction: the prose is Japanese, the
    // forms copilot-quorum reads are as the task specified. They pin that the
    // existing parsers read such responses. They do not prove a model follows
    // the instruction — that is checked against real models.

    #[test]
    fn japanese_review_with_verdict_line_is_read() {
        let approve =
            "## 所見\n\n境界値の扱いもテストも足りてて、問題は見当たらないよ。\n\nVERDICT: APPROVE";
        assert_eq!(parse_review_verdict(approve), ReviewVerdict::Approve);

        let reject = "## 所見\n\n`config.rs:42` で上限を確かめてないから、長い値がそのまま通っちゃう。\n\nVERDICT: REJECT";
        assert_eq!(parse_review_verdict(reject), ReviewVerdict::Reject);
    }

    #[test]
    fn translated_verdict_line_is_not_read() {
        // Why rule 2 exists: a translated verdict line is not a vote.
        let translated = "## 所見\n\n問題なし。\n\n判定: 承認";
        assert_eq!(parse_review_verdict(translated), ReviewVerdict::NoVerdict);
    }

    #[test]
    fn japanese_plan_review_with_verdict_line_is_read() {
        // The agent's plan and action reviews read the verdict line (#358).
        let approve = "計画は筋がいいし、手順の順番も妥当だね。\n\nVERDICT: APPROVE";
        assert_eq!(parse_review_verdict(approve), ReviewVerdict::Approve);

        let reject = "書き込みの前に確認が無いのが気になる。\n\nVERDICT: REJECT";
        assert_eq!(parse_review_verdict(reject), ReviewVerdict::Reject);
    }

    #[test]
    fn japanese_final_review_with_keyword_is_read() {
        let success =
            "全部のタスクが終わって、テストも通ってるよ。\n\n- Overall assessment: SUCCESS";
        assert!(parse_final_review_response(success).0);

        let failure = "ビルドが落ちたままだね。\n\n- Overall assessment: FAILURE";
        assert!(!parse_final_review_response(failure).0);
    }

    #[test]
    fn japanese_vote_score_is_read() {
        let json = r#"{"score": 8, "reasoning": "手順は明確で、危ない操作も無いよ。"}"#;
        assert_eq!(parse_vote_score(json), 8.0);

        let fenced =
            "```json\n{\n  \"score\": 3,\n  \"reasoning\": \"確認の手順が抜けてる。\"\n}\n```";
        assert_eq!(parse_vote_score(fenced), 3.0);
    }

    #[test]
    fn japanese_debate_responses_are_read() {
        let (settled, body) =
            parse_debate_verdict("VERDICT: SETTLED\n\n提案側の設計で決まりだね。");
        assert!(settled);
        assert_eq!(body, "提案側の設計で決まりだね。");

        let rebuttals = parse_opponent_rebuttals(
            "CLAIM: キャッシュが期限切れにならない\nEVIDENCE: config.rs:42 で TTL が None\nSEVERITY: MAJOR",
        );
        assert_eq!(rebuttals.len(), 1);
        assert_eq!(rebuttals[0].0, "キャッシュが期限切れにならない");
        assert_eq!(rebuttals[0].2, ObjectionSeverity::Major);

        let rulings = parse_moderator_rulings(
            "REBUTTAL_ID: R1-1\nRULING: ACCEPTED\nREASON: 反例が成り立ってる",
        );
        assert_eq!(
            rulings,
            vec![("R1-1".to_string(), true, "反例が成り立ってる".to_string())]
        );

        let (divergent, note) =
            parse_divergence_check("DIVERGENT: YES\n\n両者は別の問いに答えてるよ。");
        assert!(divergent);
        assert_eq!(note, "両者は別の問いに答えてるよ。");
    }
}
