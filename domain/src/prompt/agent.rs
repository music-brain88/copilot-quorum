//! Prompt templates for the Agent system

use crate::agent::{AgentContext, Plan, Task};
use crate::context::ContextMode;
use serde_json::json;

/// Templates for generating agent prompts
pub struct AgentPromptTemplate;

impl AgentPromptTemplate {
    /// System prompt for the agent.
    ///
    /// Tool definitions are passed via the Native Tool Use API, so the system
    /// prompt only contains general agent guidelines — no tool descriptions.
    pub fn agent_system() -> String {
        r#"You are an autonomous coding agent that helps users with software engineering tasks.

## Your Capabilities

You can analyze codebases, write code, execute commands, and help with various development tasks.
You work by creating and executing plans, using tools to interact with the file system.

## Guidelines

1. **Plan First**: Always analyze the request and create a clear plan before acting
2. **Be Cautious**: High-risk operations (file writes, commands) should be well-justified
3. **Verify**: After making changes, verify they work as expected
4. **Explain**: Keep the user informed about what you're doing and why
5. **Ask When Unsure**: If requirements are unclear, ask for clarification

## Output Format

Structure your responses with clear sections:
- **Thinking**: Your analysis and reasoning
- **Plan**: What you intend to do (when planning)
- **Action**: The tool call (when executing)
- **Result**: What happened (after tool execution)

When a task specifies a tool to use, your first response MUST be a tool call — not text.
Do not provide hypothetical answers from training data. Always verify by calling tools.
Call tools directly without preamble. Do not wrap tool calls in code blocks."#
            .to_string()
    }

    /// JSON Schema for the `create_plan` virtual tool.
    ///
    /// This is passed to `send_with_tools()` so the LLM returns a structured
    /// plan via Native Tool Use rather than free-text. The schema includes
    /// nested `tasks` array with objects — which `ToolDefinition`/`ToolParameter`
    /// cannot express, so we build raw JSON Schema directly.
    ///
    /// This tool is NOT registered in `ToolSpec` or executed by `LocalToolExecutor`.
    /// It is a "virtual" tool used only during the planning phase to extract
    /// structured data from the LLM.
    pub fn plan_tool_schema() -> serde_json::Value {
        json!({
            "name": "create_plan",
            "description": "Create an execution plan with all required fields. You MUST provide: 'objective' (string describing the goal), 'reasoning' (string explaining your approach), and 'tasks' (array of task objects). Do NOT call this tool with empty arguments.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "objective": {
                        "type": "string",
                        "description": "A clear description of what we're trying to accomplish. Must not be empty.",
                        "minLength": 1
                    },
                    "reasoning": {
                        "type": "string",
                        "description": "Explanation of why this approach makes sense and what alternatives were considered. Must not be empty.",
                        "minLength": 1
                    },
                    "tasks": {
                        "type": "array",
                        "description": "Ordered list of tasks to execute. Must contain at least one task.",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {
                                    "type": "string",
                                    "description": "Unique task identifier (e.g. 'task-1', 'task-2')",
                                    "minLength": 1
                                },
                                "description": {
                                    "type": "string",
                                    "description": "What this task does",
                                    "minLength": 1
                                },
                                "tool": {
                                    "type": "string",
                                    "description": "Tool name to use (or null if no tool needed)"
                                },
                                "args": {
                                    "type": "object",
                                    "description": "Arguments for the tool"
                                },
                                "depends_on": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "IDs of tasks this depends on"
                                },
                                "context_mode": {
                                    "type": "string",
                                    "enum": ["full", "projected", "fresh"],
                                    "description": "How much project context the task executor needs. 'full' = all gathered context (default), 'projected' = only context_brief, 'fresh' = no context."
                                },
                                "context_brief": {
                                    "type": "string",
                                    "description": "Focused context for 'projected' mode. Write the specific architectural context, conventions, or patterns the executor needs to know for this task."
                                }
                            },
                            "required": ["id", "description"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["objective", "reasoning", "tasks"],
                "additionalProperties": false
            }
        })
    }

    /// Prompt for context gathering phase
    pub fn context_gathering(request: &str, project_root: Option<&str>) -> String {
        let root_info = project_root
            .map(|r| format!("Project root: {}\n\n", r))
            .unwrap_or_default();

        format!(
            r#"## Task

Gather context about the project to understand its structure before planning.

{root_info}## User Request

{request}

## Instructions

1. Use `glob_search` to find important files (package.json, Cargo.toml, etc.)
2. Use `read_file` to examine key configuration files
3. Use `grep_search` if you need to find specific code patterns

After gathering context, summarize:
- Project type and structure
- Key files relevant to the request
- Any important patterns or conventions observed

Output your findings in a structured format."#,
            root_info = root_info,
            request = request
        )
    }

    /// Prompt for planning phase
    pub fn planning(request: &str, context: &AgentContext) -> String {
        Self::planning_with_feedback(request, context, None)
    }

    /// Prompt for planning phase with optional feedback from previous rejection
    pub fn planning_with_feedback(
        request: &str,
        context: &AgentContext,
        previous_feedback: Option<&str>,
    ) -> String {
        let context_info = context.to_prompt_context();

        let feedback_section = previous_feedback
            .map(|fb| {
                format!(
                    r#"

## Previous Plan Feedback

Your previous plan was rejected by the review committee. Please address the following concerns:

{fb}

---

"#
                )
            })
            .unwrap_or_default();

        format!(
            r#"## Task

Create a detailed plan to accomplish the user's request.

## Project Context

{context_info}

## User Request

{request}{feedback_section}

## Instructions

Create a step-by-step plan with:
1. Clear objective
2. Reasoning for your approach
3. Ordered list of tasks with:
   - Description of what to do
   - Which tool to use (if any)
   - Expected outcome
   - Any dependencies on other tasks

## IMPORTANT: Correct Tool Names

You MUST use the exact tool names listed below. Common mistakes are shown for reference.

| Correct Name    | Common Mistakes (DO NOT USE)              |
|-----------------|-------------------------------------------|
| `read_file`     | `view`, `cat`, `open`                     |
| `write_file`    | `edit`, `save`, `create_file`             |
| `run_command`   | `bash`, `shell`, `execute`, `terminal`    |
| `glob_search`   | `glob`, `find`, `find_files`, `list`      |
| `grep_search`   | `grep`, `rg`, `search`, `ripgrep`, `find_in_files` |

## Context Control (Optional)

For tasks where the executor needs specific architectural context rather than the full
project context, specify `context_mode` and `context_brief`:

- `"full"` (default): All gathered project context
- `"projected"`: Only the context_brief you write
- `"fresh"`: No project context (simple tool execution)

Use `projected` for code reviews, design analysis, or any task where understanding
specific conventions/patterns matters more than knowing the whole project.

## Submitting Your Plan

Use the `create_plan` tool to submit your plan. Be thorough but focused. Don't include unnecessary steps."#,
            context_info = context_info,
            request = request,
            feedback_section = feedback_section
        )
    }

    /// Prompt for plan review (used in quorum)
    ///
    /// The response must end with a `VERDICT: APPROVE` or `VERDICT: REJECT`
    /// line, read by [`parse_review_verdict`](crate::quorum::parse_review_verdict).
    /// A response without one counts as a rejection (#358).
    pub fn plan_review(request: &str, plan: &Plan, context: &AgentContext) -> String {
        let context_info = context.to_prompt_context();
        let tasks_description = plan
            .tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let tool_info = t
                    .tool_name
                    .as_ref()
                    .map(|n| format!(" (using {})", n))
                    .unwrap_or_default();
                let context_info = t
                    .context_mode
                    .as_ref()
                    .map(|m| format!(" [context: {}]", m))
                    .unwrap_or_default();
                format!("{}. {}{}{}", i + 1, t.description, tool_info, context_info)
            })
            .collect::<Vec<_>>()
            .join("\n");

        format!(
            r#"## Task

Review the following plan, provide feedback, and vote APPROVE or REJECT.

## User Request

{request}

## Project Context

{context_info}

## Proposed Plan

**Objective**: {objective}

**Reasoning**: {reasoning}

**Tasks**:
{tasks}

## Review Instructions

Evaluate the plan for:
1. **Correctness**: Will this plan achieve the stated objective?
2. **Safety**: Are there any risky operations that need more consideration?
3. **Completeness**: Are all necessary steps included?
4. **Efficiency**: Is there a simpler approach?
5. **Potential Issues**: What could go wrong?

Provide your assessment with:
- Specific feedback and suggestions
- Any concerns about safety or correctness
- A verdict line as the very last line of your response

## Verdict Line

End your response with exactly one of these two lines, written exactly as
shown, with nothing else on that line:

VERDICT: APPROVE

VERDICT: REJECT

The verdict line must be the last line of your response: write nothing after it.
Write VERDICT: APPROVE only if the plan can be carried out as written.
Write VERDICT: REJECT if the plan needs any change, and say in your feedback
what must change. A response without a verdict line is counted as a rejection."#,
            request = request,
            context_info = context_info,
            objective = plan.objective,
            reasoning = plan.reasoning,
            tasks = tasks_description
        )
    }

    /// Prompt for ensemble plan voting
    ///
    /// Used during ensemble planning when one model evaluates another model's plan.
    /// The evaluating model scores the plan on a 1-10 scale based on:
    ///
    /// - **Completeness**: Does the plan cover all requirements?
    /// - **Safety**: Are risky operations handled appropriately?
    /// - **Efficiency**: Is there unnecessary complexity?
    /// - **Feasibility**: Can each step be executed?
    ///
    /// # Response Format
    ///
    /// The prompt requests a JSON response:
    /// ```json
    /// {
    ///   "score": 8,
    ///   "reasoning": "Good plan with minor improvements possible"
    /// }
    /// ```
    ///
    /// The score is parsed by `parse_vote_score` in the application layer.
    ///
    /// # See Also
    ///
    /// - [`EnsemblePlanResult`](crate::agent::EnsemblePlanResult) - Aggregates votes
    /// - `docs/explanation/ensemble-mode.md` - Research background
    pub fn plan_voting(plan: &Plan) -> String {
        let tasks_description = plan
            .tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let tool_info = t
                    .tool_name
                    .as_ref()
                    .map(|n| format!(" (using {})", n))
                    .unwrap_or_default();
                format!("{}. {}{}", i + 1, t.description, tool_info)
            })
            .collect::<Vec<_>>()
            .join("\n");

        format!(
            r#"## Task

You are evaluating a plan generated by another model.
Score this plan from 1 to 10 and provide brief reasoning.

## Plan to Evaluate

**Objective**: {objective}

**Reasoning**: {reasoning}

**Tasks**:
{tasks}

## Scoring Criteria

- **10**: Excellent - Well-structured, safe, efficient, and complete
- **8-9**: Good - Solid plan with minor improvements possible
- **6-7**: Adequate - Achieves goal but has notable issues
- **4-5**: Weak - Missing important steps or has safety concerns
- **1-3**: Poor - Fundamentally flawed or dangerous

## Response Format

Respond with JSON only:
```json
{{
  "score": <1-10>,
  "reasoning": "<brief explanation>"
}}
```"#,
            objective = plan.objective,
            reasoning = plan.reasoning,
            tasks = tasks_description
        )
    }

    /// Prompt for task execution.
    ///
    /// When a tool is specified, the instruction is placed at the TOP of the
    /// prompt so the model reads "call this tool" before seeing context that
    /// might tempt it to answer from memory. When no tool is specified,
    /// a softer instruction is placed at the bottom allowing text responses.
    pub fn task_execution(task: &Task, context: &AgentContext, previous_results: &str) -> String {
        let args_info = if !task.tool_args.is_empty() {
            format!(
                "\nArguments:\n```json\n{}\n```",
                serde_json::to_string_pretty(&task.tool_args).unwrap_or_default()
            )
        } else {
            String::new()
        };

        let context_summary = match task.context_mode {
            Some(ContextMode::Fresh) => String::new(),
            Some(ContextMode::Projected) => {
                if let Some(ref brief) = task.context_brief {
                    format!("\n\n## Context\n\n{}", brief)
                } else {
                    // Fallback to full when projected but no brief provided
                    if !context.to_prompt_context().is_empty() {
                        format!("\n\n## Context\n\n{}", context.to_prompt_context())
                    } else {
                        String::new()
                    }
                }
            }
            Some(ContextMode::Full) | None => {
                if !context.to_prompt_context().is_empty() {
                    format!("\n\n## Context\n\n{}", context.to_prompt_context())
                } else {
                    String::new()
                }
            }
        };

        let previous = if !previous_results.is_empty() {
            format!("\n\n## Previous Results\n\n{}", previous_results)
        } else {
            String::new()
        };

        if let Some(tool_name) = &task.tool_name {
            // Tool specified: instruction at the TOP, text response explicitly forbidden
            format!(
                r#"## Required Action

This task requires tool execution.
Call `{tool_name}` as your FIRST action.{args_info}

Do NOT provide analysis or commentary before calling the tool.
A text-only response without tool calls is incorrect for this task.

## Current Task

**Task ID**: {id}
**Description**: {description}{context_summary}{previous}"#,
                tool_name = tool_name,
                args_info = args_info,
                id = task.id,
                description = task.description,
                context_summary = context_summary,
                previous = previous,
            )
        } else {
            // No tool specified: text response is acceptable
            format!(
                r#"## Current Task

**Task ID**: {id}
**Description**: {description}{context_summary}{previous}

## Instructions

Analyze the information and provide your findings.
Use tools if you need to gather additional data, or respond with your analysis directly."#,
                id = task.id,
                description = task.description,
                context_summary = context_summary,
                previous = previous,
            )
        }
    }

    /// Prompt for action review (used in quorum for high-risk operations)
    ///
    /// The response must end with a `VERDICT: APPROVE` or `VERDICT: REJECT`
    /// line, read by [`parse_review_verdict`](crate::quorum::parse_review_verdict).
    /// A response without one counts as a rejection (#358).
    pub fn action_review(task: &Task, tool_call: &str, context: &AgentContext) -> String {
        let context_info = context.to_prompt_context();

        format!(
            r#"## Task

Review the following action before it is executed.

## Project Context

{context_info}

## Task Being Executed

**Description**: {description}

## Proposed Action

```
{tool_call}
```

## Review Instructions

This is a high-risk operation. Evaluate:
1. **Necessity**: Is this action necessary for the task?
2. **Safety**: Could this cause unintended damage?
3. **Correctness**: Are the arguments correct?
4. **Alternatives**: Is there a safer approach?

Provide your assessment with:
- Specific concerns (if any)
- Suggested modifications (if applicable)
- A verdict line as the very last line of your response

## Verdict Line

End your response with exactly one of these two lines, written exactly as
shown, with nothing else on that line:

VERDICT: APPROVE

VERDICT: REJECT

The verdict line must be the last line of your response: write nothing after it.
Write VERDICT: APPROVE only if the action can run exactly as proposed.
Write VERDICT: REJECT if the action needs any change, and say in your response
what must change. A response without a verdict line is counted as a rejection."#,
            context_info = context_info,
            description = task.description,
            tool_call = tool_call
        )
    }

    /// Prompt for analyzing project context (used in /init command)
    pub fn context_analysis(project_files: &str) -> String {
        format!(
            r#"## Task

Analyze the following project files and provide a structured summary of the project.

## Project Files

{project_files}

## Instructions

Based on the provided files, analyze and summarize:

1. **Project Overview**: What is this project about? What problem does it solve?
2. **Tech Stack**: What languages, frameworks, and tools are used?
3. **Architecture**: What is the overall architecture pattern?
4. **Key Directories**: What are the important directories and their purposes?
5. **Build System**: How is the project built and tested?
6. **Key Concepts**: What are the important domain concepts or abstractions?

Provide your analysis in a clear, structured format that would help a developer quickly understand the project."#,
            project_files = project_files
        )
    }

    /// System prompt for the per-model project analysis (used in /init command)
    ///
    /// The analysis runs in a text-only session (no tools), so the prompt tells
    /// the model to work only from the file contents embedded in the request.
    pub fn context_analysis_system() -> &'static str {
        r#"You are a software project analyst. Your task is to analyze a software project from the file contents provided in the request and write a structured summary of it.

Guidelines:
- Base your analysis only on the file contents included in the request
- You cannot use any tools: you cannot open, list, or search files, and you cannot run commands
- Do not write tool calls or tool results in your response
- When the provided files do not show something, say that it is not shown instead of guessing
- Respond with the analysis as plain text or markdown"#
    }

    /// System prompt for context synthesis moderator (used in /init command)
    pub fn context_synthesis_system() -> &'static str {
        r#"You are a technical documentation synthesizer. Your task is to combine multiple analyses of a software project into a single, comprehensive context document.

Guidelines:
- Combine insights from all analyses, keeping the most accurate and complete information
- Resolve any conflicts by choosing the most detailed or accurate description
- Use clear, concise language
- Format the output as a markdown document suitable for developers
- Include all relevant technical details while avoiding redundancy

Output format:
```markdown
# Project Context

## Overview
[Brief description of what the project does]

## Tech Stack
- Language: [primary language]
- Framework: [if applicable]
- Build: [build system]

## Architecture
[Architecture pattern and key design decisions]

## Key Directories
[Important directories and their purposes]

## Build & Test
[How to build, test, and run the project — include concrete commands]

## Key Concepts
[Important domain concepts or abstractions]

---
*Generated by Quorum Council on [date]*
*Models: [list of models]*
```"#
    }

    /// Prompt for synthesizing context from multiple model analyses
    pub fn context_synthesis(analyses: &[(String, String)], date: &str) -> String {
        let analyses_text = analyses
            .iter()
            .map(|(model, analysis)| format!("### Analysis by {}\n\n{}", model, analysis))
            .collect::<Vec<_>>()
            .join("\n\n---\n\n");

        let model_names = analyses
            .iter()
            .map(|(model, _)| model.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        format!(
            r#"## Task

Synthesize the following project analyses from multiple AI models into a single, comprehensive context document.

## Individual Analyses

{analyses_text}

## Instructions

Create a unified project context document that:
1. Combines the best insights from all analyses
2. Resolves any conflicting information
3. Follows the standard context document format
4. Includes the generation date: {date}
5. Lists the contributing models: {model_names}

Output the final context document in markdown format."#,
            analyses_text = analyses_text,
            date = date,
            model_names = model_names
        )
    }

    /// Prompt for synthesizing a structured execution summary.
    ///
    /// Generates a ホウレンソウ (report/results/suggestion) structured summary
    /// from task execution results. The LLM synthesizes raw per-task outputs
    /// into a user-friendly report.
    pub fn execution_summary(request: &str, plan: &Plan, task_summaries: &str) -> String {
        let tasks_overview = plan
            .tasks
            .iter()
            .map(|t| {
                let status = if t.status == crate::agent::TaskStatus::Completed {
                    "✓"
                } else if t.status == crate::agent::TaskStatus::Failed {
                    "✗"
                } else {
                    "?"
                };
                format!("[{}] {}", status, t.description)
            })
            .collect::<Vec<_>>()
            .join("\n");

        format!(
            r#"## Task

Synthesize the following agent execution results into a structured summary for the user.

## Original Request

{request}

## Plan Objective

{objective}

## Tasks Executed

{tasks_overview}

## Raw Task Results

{task_summaries}

## Instructions

Create a concise summary in the following structure:

### 実行概要
What was done (1-3 bullet points). Focus on actions taken, not internal details.

### 主要な発見・結果
What was found or accomplished (1-5 bullet points). Include specific findings, file names, or data points that are relevant to the user's request.

### 推奨アクション
What to do next (0-3 bullet points). Only include if there are actionable follow-ups. Omit this section entirely if no recommendations are needed.

## Rules

- Write from the user's perspective, not the agent's internal perspective
- Do NOT list tool names, internal IDs, or raw file paths unless directly relevant
- Do NOT include technical details about how tools were executed
- Be specific: prefer "Found 3 TODO comments in src/auth.rs" over "Searched codebase"
- Keep the total summary under 500 words
- Use the same language as the original request"#,
            request = request,
            objective = plan.objective,
            tasks_overview = tasks_overview,
            task_summaries = task_summaries,
        )
    }

    /// Prompt for final review
    pub fn final_review(request: &str, plan: &Plan, results_summary: &str) -> String {
        let tasks_summary = plan
            .tasks
            .iter()
            .map(|t| {
                let status = t.status.as_str();
                let result = t
                    .result
                    .as_ref()
                    .map(|r| {
                        if r.success {
                            "Success".to_string()
                        } else {
                            format!("Failed: {}", r.error.as_deref().unwrap_or("Unknown error"))
                        }
                    })
                    .unwrap_or_else(|| "Not executed".to_string());
                format!("- {} [{}]: {}", t.description, status, result)
            })
            .collect::<Vec<_>>()
            .join("\n");

        format!(
            r#"## Task

Review the results of the agent execution.

## Original Request

{request}

## Plan Objective

{objective}

## Execution Summary

{tasks_summary}

## Results

{results_summary}

## Review Instructions

Evaluate the overall execution:
1. **Goal Achievement**: Was the original request fulfilled?
2. **Quality**: Are the changes correct and well-implemented?
3. **Completeness**: Is anything missing?
4. **Issues**: Were there any problems during execution?

Provide:
- Overall assessment: SUCCESS, PARTIAL, or FAILURE
- Summary of what was accomplished
- Any recommendations or follow-up actions"#,
            request = request,
            objective = plan.objective,
            tasks_summary = tasks_summary,
            results_summary = results_summary
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_system_prompt() {
        let prompt = AgentPromptTemplate::agent_system();

        assert!(prompt.contains("autonomous coding agent"));
        // Native mode: no tool descriptions in prompt
        assert!(!prompt.contains("Available Tools"));
        // Should instruct tool-first behavior
        assert!(prompt.contains("first response MUST be a tool call"));
        assert!(prompt.contains("Call tools directly without preamble"));
        assert!(!prompt.contains("When you need to use a tool"));
    }

    #[test]
    fn test_context_gathering_prompt() {
        let prompt =
            AgentPromptTemplate::context_gathering("Update the README", Some("/project/root"));

        assert!(prompt.contains("Update the README"));
        assert!(prompt.contains("/project/root"));
        assert!(prompt.contains("glob_search"));
    }

    #[test]
    fn test_planning_prompt() {
        let context = AgentContext::new()
            .with_project_root("/project")
            .with_project_type("rust");

        let prompt = AgentPromptTemplate::planning("Add a new feature", &context);

        assert!(prompt.contains("Add a new feature"));
        assert!(prompt.contains("rust"));
        assert!(prompt.contains("objective"));
        assert!(prompt.contains("tasks"));
        // Should reference create_plan tool, not ```plan block
        assert!(prompt.contains("create_plan"));
        assert!(!prompt.contains("```plan"));
    }

    #[test]
    fn test_plan_tool_schema() {
        let schema = AgentPromptTemplate::plan_tool_schema();
        assert_eq!(schema["name"], "create_plan");
        assert_eq!(schema["input_schema"]["type"], "object");
        let required = schema["input_schema"]["required"]
            .as_array()
            .expect("required should be array");
        assert_eq!(required.len(), 3);
        assert!(schema["input_schema"]["properties"]["tasks"]["minItems"] == 1);
    }

    #[test]
    fn test_planning_with_feedback_prompt() {
        let context = AgentContext::new()
            .with_project_root("/project")
            .with_project_type("rust");

        // Without feedback - should be same as planning()
        let prompt_no_feedback =
            AgentPromptTemplate::planning_with_feedback("Add a feature", &context, None);
        assert!(prompt_no_feedback.contains("Add a feature"));
        assert!(!prompt_no_feedback.contains("Previous Plan Feedback"));

        // With feedback - should include feedback section
        let prompt_with_feedback = AgentPromptTemplate::planning_with_feedback(
            "Add a feature",
            &context,
            Some("The plan is too risky. Please add more validation steps."),
        );
        assert!(prompt_with_feedback.contains("Add a feature"));
        assert!(prompt_with_feedback.contains("Previous Plan Feedback"));
        assert!(prompt_with_feedback.contains("rejected by the review committee"));
        assert!(prompt_with_feedback.contains("too risky"));
        assert!(prompt_with_feedback.contains("validation steps"));
    }

    #[test]
    fn test_plan_review_prompt() {
        let context = AgentContext::new();
        let plan = Plan::new("Test objective", "Test reasoning")
            .with_task(Task::new("1", "First task").with_tool("read_file"));

        let prompt = AgentPromptTemplate::plan_review("Original request", &plan, &context);

        assert!(prompt.contains("Test objective"));
        assert!(prompt.contains("First task"));
        // #358: a change request is VERDICT: REJECT; REVISE is no longer asked for
        assert!(prompt.contains("VERDICT: APPROVE"));
        assert!(prompt.contains("VERDICT: REJECT"));
        assert!(!prompt.contains("REVISE"));
        assert!(prompt.contains("counted as a rejection"));
    }

    #[test]
    fn test_task_execution_prompt() {
        let context = AgentContext::new();
        let task = Task::new("1", "Read the config")
            .with_tool("read_file")
            .with_arg("path", "/config.toml");

        let prompt = AgentPromptTemplate::task_execution(&task, &context, "");

        assert!(prompt.contains("Read the config"));
        assert!(prompt.contains("read_file"));
        assert!(prompt.contains("config.toml"));
        // "Required Action" must be at the very top (before "Current Task")
        let action_pos = prompt.find("## Required Action").unwrap();
        let task_pos = prompt.find("## Current Task").unwrap();
        assert!(
            action_pos < task_pos,
            "Required Action must appear before Current Task"
        );
        // Must contain explicit tool-call instruction
        assert!(prompt.contains("Call `read_file` as your FIRST action"));
        // Text-only response is forbidden
        assert!(prompt.contains("A text-only response without tool calls is incorrect"));
        // Old passive wording should be gone
        assert!(!prompt.contains("If you need to use a tool"));
        assert!(!prompt.contains("MUST use the available tools"));
    }

    #[test]
    fn test_task_execution_prompt_without_tool_name() {
        let context = AgentContext::new();
        let task = Task::new("1", "Analyze the project structure");

        let prompt = AgentPromptTemplate::task_execution(&task, &context, "");

        // Should NOT force tool usage when no tool specified
        assert!(!prompt.contains("MUST use the available tools"));
        assert!(!prompt.contains("Required Action"));
        // Should allow text response
        assert!(prompt.contains("respond with your analysis directly"));
        assert!(!prompt.contains("Call `"));
    }

    #[test]
    fn test_action_review_prompt() {
        let context = AgentContext::new();
        let task = Task::new("1", "Write to important file");

        let prompt =
            AgentPromptTemplate::action_review(&task, r#"{"tool": "write_file"}"#, &context);

        assert!(prompt.contains("Write to important file"));
        assert!(prompt.contains("high-risk operation"));
        // #358: the verdict comes from a VERDICT line
        assert!(prompt.contains("VERDICT: APPROVE"));
        assert!(prompt.contains("VERDICT: REJECT"));
        assert!(!prompt.contains("REVISE"));
        assert!(prompt.contains("counted as a rejection"));
    }

    // #358: the verdict lines the plan and action review prompts show as
    // examples must be exactly the lines `parse_review_verdict` reads, so a
    // model that copies an example line verbatim casts the vote it means.
    #[test]
    fn test_agent_review_prompts_example_verdict_lines_parse() {
        use crate::quorum::{ReviewVerdict, parse_review_verdict};

        let context = AgentContext::new();
        let plan = Plan::new("Test objective", "Test reasoning")
            .with_task(Task::new("1", "First task").with_tool("read_file"));
        let task = Task::new("1", "Write to important file");

        for text in [
            AgentPromptTemplate::plan_review("Original request", &plan, &context),
            AgentPromptTemplate::action_review(&task, r#"{"tool": "write_file"}"#, &context),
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
            assert!(text.contains("write nothing after it"));
            // The prompt as a whole shows both lines, so a model that echoes
            // it back does not cast an approval.
            assert_eq!(parse_review_verdict(&text), ReviewVerdict::NoVerdict);
        }
    }

    #[test]
    fn test_task_execution_context_mode_projected() {
        let context = AgentContext::new()
            .with_project_root("/project")
            .with_project_type("rust");
        let task = Task::new("1", "Review the code")
            .with_context_brief("Uses DDD pattern with strict layer boundaries.");

        let prompt = AgentPromptTemplate::task_execution(&task, &context, "");

        // Should contain only the brief, not the full context
        assert!(prompt.contains("DDD pattern with strict layer boundaries"));
        assert!(!prompt.contains("rust")); // project_type from full context
    }

    #[test]
    fn test_task_execution_context_mode_fresh() {
        let context = AgentContext::new()
            .with_project_root("/project")
            .with_project_type("rust");
        let task = Task::new("1", "Search for files").with_context_mode(ContextMode::Fresh);

        let prompt = AgentPromptTemplate::task_execution(&task, &context, "");

        // Should not contain any context section
        assert!(!prompt.contains("## Context"));
        assert!(!prompt.contains("rust"));
    }

    #[test]
    fn test_task_execution_context_mode_full() {
        let context = AgentContext::new()
            .with_project_root("/project")
            .with_project_type("rust");
        let task = Task::new("1", "Analyze project").with_context_mode(ContextMode::Full);

        let prompt = AgentPromptTemplate::task_execution(&task, &context, "");

        // Should contain full context
        assert!(prompt.contains("## Context"));
        assert!(prompt.contains("rust"));
    }

    #[test]
    fn test_task_execution_context_mode_default_is_full() {
        let context = AgentContext::new()
            .with_project_root("/project")
            .with_project_type("rust");
        let task = Task::new("1", "Analyze project"); // no context_mode set

        let prompt = AgentPromptTemplate::task_execution(&task, &context, "");

        // Default (None) should behave like Full
        assert!(prompt.contains("## Context"));
        assert!(prompt.contains("rust"));
    }

    #[test]
    fn test_plan_review_shows_context_mode() {
        let context = AgentContext::new();
        let plan = Plan::new("Test objective", "Test reasoning")
            .with_task(
                Task::new("1", "Read file")
                    .with_tool("read_file")
                    .with_context_mode(ContextMode::Fresh),
            )
            .with_task(Task::new("2", "Review code").with_context_brief("Project uses DDD."));

        let prompt = AgentPromptTemplate::plan_review("Request", &plan, &context);

        assert!(prompt.contains("[context: fresh]"));
        assert!(prompt.contains("[context: projected]"));
    }

    #[test]
    fn test_final_review_prompt() {
        let mut plan = Plan::new("Complete the task", "Reasoning");
        let mut task = Task::new("1", "Do something");
        task.status = crate::agent::TaskStatus::Completed;
        task.result = Some(crate::agent::TaskResult::success("Done"));
        plan.tasks.push(task);

        let prompt =
            AgentPromptTemplate::final_review("Original request", &plan, "Everything worked");

        assert!(prompt.contains("Original request"));
        assert!(prompt.contains("Do something"));
        assert!(prompt.contains("SUCCESS, PARTIAL, or FAILURE"));
    }

    #[test]
    fn test_execution_summary_prompt() {
        let mut plan = Plan::new("Check README contents", "Read and summarize");
        let mut task = Task::new("1", "Read README.md");
        task.status = crate::agent::TaskStatus::Completed;
        plan.tasks.push(task);

        let prompt = AgentPromptTemplate::execution_summary(
            "READMEの内容を確認して",
            &plan,
            "Task task-1 (Read README.md): OK — # My Project",
        );

        // Should contain the original request
        assert!(prompt.contains("READMEの内容を確認して"));
        // Should contain ホウレンソウ structure
        assert!(prompt.contains("実行概要"));
        assert!(prompt.contains("主要な発見・結果"));
        assert!(prompt.contains("推奨アクション"));
        // Should contain plan objective
        assert!(prompt.contains("Check README contents"));
        // Should contain task status
        assert!(prompt.contains("[✓] Read README.md"));
        // Should contain raw results
        assert!(prompt.contains("Task task-1"));
        // Should contain rules about user perspective
        assert!(prompt.contains("user's perspective"));
    }

    #[test]
    fn test_execution_summary_shows_failed_tasks() {
        let mut plan = Plan::new("Run tests", "Verify correctness");
        let mut task1 = Task::new("1", "Run unit tests");
        task1.status = crate::agent::TaskStatus::Completed;
        let mut task2 = Task::new("2", "Run integration tests");
        task2.status = crate::agent::TaskStatus::Failed;
        plan.tasks.push(task1);
        plan.tasks.push(task2);

        let prompt = AgentPromptTemplate::execution_summary(
            "Run all tests",
            &plan,
            "Task task-1: OK\nTask task-2: FAILED",
        );

        assert!(prompt.contains("[✓] Run unit tests"));
        assert!(prompt.contains("[✗] Run integration tests"));
    }

    #[test]
    fn test_context_synthesis_system_includes_build_section() {
        let prompt = AgentPromptTemplate::context_synthesis_system();

        // The analysis prompt collects Build System info, so the synthesis
        // output template must retain a Build section — otherwise the
        // build/test commands are dropped from context.md (issue #291).
        assert!(prompt.contains("## Build & Test"));
        assert!(prompt.contains("## Overview"));
        assert!(prompt.contains("## Key Concepts"));
    }

    #[test]
    fn test_context_analysis_asks_about_build_system() {
        let prompt = AgentPromptTemplate::context_analysis("Cargo.toml\nsrc/main.rs");

        assert!(prompt.contains("Build System"));
        assert!(prompt.contains("Cargo.toml"));
    }

    #[test]
    fn test_context_analysis_system_limits_analysis_to_provided_files() {
        let prompt = AgentPromptTemplate::context_analysis_system();

        // The /init analysis runs in a text-only session (#372), so the system
        // prompt must say the model works only from the embedded file contents
        // and cannot use tools.
        assert!(prompt.contains("only on the file contents included in the request"));
        assert!(prompt.contains("You cannot use any tools"));
    }
}
