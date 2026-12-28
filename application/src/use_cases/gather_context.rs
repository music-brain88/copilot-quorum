//! Gather Context use case.
//!
//! Responsible for Phase 1 of the agent execution flow: collecting project
//! context through a 3-stage fallback strategy.
//!
//! 1. **Stage 1** — Load known files directly (no LLM needed)
//! 2. **Stage 2** — Run exploration agent with tool use
//! 3. **Stage 3** — Proceed with minimal context
//!
//! Stage 1 reads `~/.claude/CLAUDE.md` only when
//! [`ExecutionParams::include_home_claude_md`] (`context.home_claude_md`) is
//! true. The file is the user's global instructions, not context about the
//! project: it never skips Stage 2, and its section is kept in the context
//! Stage 2 builds (#367).

use crate::config::ExecutionParams;
use crate::ports::agent_progress::AgentProgressNotifier;
use crate::ports::context_loader::ContextLoaderPort;
use crate::ports::llm_gateway::{LlmSession, ToolResultMessage};
use crate::ports::reference_resolver::{ReferenceResolverPort, ResolvedReference};
use crate::ports::tool_executor::ToolExecutorPort;
use crate::ports::tool_schema::ToolSchemaPort;
use crate::use_cases::run_agent::RunAgentError;
use crate::use_cases::shared::{check_cancelled, send_with_tools_cancellable};
use crate::use_cases::tool_helpers::tool_args_preview;
use quorum_domain::core::string::truncate;
use quorum_domain::{AgentContext, AgentPromptTemplate, ProjectContext, extract_references};
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Use case for gathering project context (Phase 1).
///
/// Uses a 3-stage fallback strategy:
/// 1. Load known files directly (no LLM needed)
/// 2. Run exploration agent with tool use
/// 3. Proceed with minimal context
pub struct GatherContextUseCase {
    tool_executor: Arc<dyn ToolExecutorPort>,
    tool_schema: Arc<dyn ToolSchemaPort>,
    context_loader: Option<Arc<dyn ContextLoaderPort>>,
    cancellation_token: Option<CancellationToken>,
    reference_resolver: Option<Arc<dyn ReferenceResolverPort>>,
}

impl GatherContextUseCase {
    pub fn new(
        tool_executor: Arc<dyn ToolExecutorPort>,
        tool_schema: Arc<dyn ToolSchemaPort>,
        context_loader: Option<Arc<dyn ContextLoaderPort>>,
        cancellation_token: Option<CancellationToken>,
    ) -> Self {
        Self {
            tool_executor,
            tool_schema,
            context_loader,
            cancellation_token,
            reference_resolver: None,
        }
    }

    /// Set a reference resolver for automatic reference resolution.
    pub fn with_reference_resolver(mut self, resolver: Arc<dyn ReferenceResolverPort>) -> Self {
        self.reference_resolver = Some(resolver);
        self
    }

    /// Gather context about the project using 3-stage fallback strategy.
    ///
    /// # Arguments
    /// * `session` - LLM session for exploration (Stage 2)
    /// * `request` - The user's request (used to guide exploration)
    /// * `execution` - Execution parameters (working_dir, max_tool_turns)
    /// * `progress` - Progress notifier for UI updates
    pub async fn execute(
        &self,
        session: &dyn LlmSession,
        request: &str,
        execution: &ExecutionParams,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<AgentContext, RunAgentError> {
        let mut context = AgentContext::new();

        if let Some(working_dir) = &execution.working_dir {
            context = context.with_project_root(working_dir);
        }

        // The user's global instructions (`~/.claude/CLAUDE.md`), re-added to
        // the context Stage 2 builds so they survive exploration (#367)
        let mut user_global_section = None;

        // ========== Stage 1: Load known files directly (no LLM needed) ==========
        if let Some(ref context_loader) = self.context_loader {
            // Project files need the working directory; the home file does not,
            // so an opted-in user gets it even without one (#367)
            let mut files = match execution.working_dir {
                Some(ref working_dir) => context_loader.load_known_files(Path::new(working_dir)),
                None => Vec::new(),
            };
            // Read the home file only when the user opted in, with the value
            // of this run (#367)
            if execution.include_home_claude_md
                && let Some(home) = context_loader.load_home_claude_md()
            {
                info!("Stage 1: Read the user's global instructions from ~/.claude/CLAUDE.md");
                files.push(home);
            }
            let project_ctx = context_loader.build_project_context(files);
            user_global_section = project_ctx.user_global_instructions_section();

            if project_ctx.has_sufficient_context() {
                info!(
                    "Stage 1: Using existing context from: {}",
                    project_ctx.source_description()
                );
                let ctx =
                    Self::context_from_project_ctx(project_ctx, execution.working_dir.as_deref());
                return Ok(self.resolve_references(ctx, request).await);
            }

            // Even if not sufficient, preserve any partial context
            if !project_ctx.is_empty() {
                info!("Stage 1: Found partial context, proceeding to exploration");
                context = Self::merge_project_context(context, &project_ctx);
            }
        }

        // ========== Stage 2: Run exploration agent ==========
        info!("Stage 2: Running exploration agent for additional context");

        match self
            .run_exploration_agent(session, request, execution, progress)
            .await
        {
            Ok(enriched_ctx) => {
                info!("Stage 2: Exploration agent succeeded");
                let enriched_ctx =
                    Self::append_user_global_section(enriched_ctx, user_global_section);
                return Ok(self.resolve_references(enriched_ctx, request).await);
            }
            Err(e) => {
                warn!("Stage 2: Exploration agent failed: {}", e);
                // Continue to Stage 3
            }
        }

        // ========== Stage 3: Proceed with minimal context ==========
        warn!("Stage 3: Proceeding with minimal context");
        Ok(self.resolve_references(context, request).await)
    }

    /// Convert ProjectContext to AgentContext
    fn context_from_project_ctx(
        project_ctx: ProjectContext,
        working_dir: Option<&str>,
    ) -> AgentContext {
        let mut context = AgentContext::new();

        if let Some(working_dir) = working_dir {
            context = context.with_project_root(working_dir);
        }

        if let Some(ref project_type) = project_ctx.project_type {
            context = context.with_project_type(project_type);
        }

        // Build structure summary from project context
        let summary = project_ctx.to_summary();
        if !summary.is_empty() && summary != "No context available." {
            context.set_structure_summary(&summary);
        }

        context
    }

    /// Merge ProjectContext into existing AgentContext
    fn merge_project_context(
        mut context: AgentContext,
        project_ctx: &ProjectContext,
    ) -> AgentContext {
        if let Some(ref project_type) = project_ctx.project_type {
            context = context.with_project_type(project_type);
        }

        let summary = project_ctx.to_summary();
        if !summary.is_empty() && summary != "No context available." {
            context.set_structure_summary(&summary);
        }

        context
    }

    /// Append the user's global instructions section (see
    /// [`ProjectContext::user_global_instructions_section`]) to the structure
    /// summary that exploration built.
    ///
    /// Exploration builds a new context, so without this the section Stage 1
    /// loaded would be dropped when exploration succeeds (#367).
    fn append_user_global_section(
        mut context: AgentContext,
        section: Option<String>,
    ) -> AgentContext {
        if let Some(section) = section {
            let summary = match context.structure_summary.take() {
                Some(existing) => format!("{existing}\n\n{section}"),
                None => section,
            };
            context.set_structure_summary(summary);
        }
        context
    }

    /// Resolve references found in the request text and add them to context.
    async fn resolve_references(&self, mut context: AgentContext, request: &str) -> AgentContext {
        let Some(resolver) = &self.reference_resolver else {
            return context;
        };
        let refs = extract_references(request);
        if refs.is_empty() {
            return context;
        }
        info!("Found {} reference(s), resolving...", refs.len());
        let resolved = resolver.resolve_all(&refs).await;
        if !resolved.is_empty() {
            info!("Resolved {} reference(s)", resolved.len());
            context.add_context("Referenced Resources", format_reference_context(&resolved));
        }
        context
    }

    /// Run the exploration agent to gather context using Native Tool Use multi-turn loop.
    async fn run_exploration_agent(
        &self,
        session: &dyn LlmSession,
        request: &str,
        execution: &ExecutionParams,
        progress: &dyn AgentProgressNotifier,
    ) -> Result<AgentContext, RunAgentError> {
        let mut context = AgentContext::new();

        if let Some(working_dir) = &execution.working_dir {
            context = context.with_project_root(working_dir);
        }

        // Ask the model to gather context using tools (Native multi-turn loop)
        let prompt =
            AgentPromptTemplate::context_gathering(request, execution.working_dir.as_deref());
        let tools = self
            .tool_schema
            .all_tools_schema(self.tool_executor.tool_spec());
        let max_turns = execution.max_tool_turns;
        let mut turn_count = 0;
        let mut results = Vec::new();

        let mut response = match send_with_tools_cancellable(
            session,
            &prompt,
            &tools,
            progress,
            &self.cancellation_token,
        )
        .await
        {
            Ok(response) => response,
            Err(e) if e.is_cancelled() => return Err(e),
            Err(e) => return Err(RunAgentError::ContextGatheringFailed(e.to_string())),
        };

        loop {
            let tool_calls = response.tool_calls();
            if tool_calls.is_empty() {
                break;
            }

            turn_count += 1;
            if turn_count > max_turns {
                break;
            }

            check_cancelled(&self.cancellation_token)?;

            let mut tool_result_messages = Vec::new();
            let mut exec_counter = 0usize;

            for call in &tool_calls {
                exec_counter += 1;
                let exec_id = format!("ctx-exec-{}", exec_counter);
                progress.on_tool_execution_created(
                    "context",
                    &exec_id,
                    &call.tool_name,
                    turn_count,
                    &tool_args_preview(call),
                );
                progress.on_tool_execution_started("context", &exec_id, &call.tool_name);

                let result = self.tool_executor.execute(call).await;
                let success = result.is_success();

                if success {
                    let duration = result.metadata.duration_ms.unwrap_or(0);
                    let preview = result
                        .output()
                        .unwrap_or("")
                        .chars()
                        .take(100)
                        .collect::<String>();
                    progress.on_tool_execution_completed(
                        "context",
                        &exec_id,
                        &call.tool_name,
                        duration,
                        &preview,
                    );
                } else {
                    let error = result
                        .error()
                        .map(|e| e.message.clone())
                        .unwrap_or_default();
                    progress.on_tool_execution_failed("context", &exec_id, &call.tool_name, &error);
                }

                let (is_error, output) = if success {
                    let output = result.output().unwrap_or("").to_string();
                    results.push((call.tool_name.clone(), output.clone()));

                    // Try to detect project type from common files
                    if call.tool_name == "glob_search" || call.tool_name == "read_file" {
                        if output.contains("Cargo.toml") {
                            context = context.with_project_type("rust");
                        } else if output.contains("package.json") {
                            context = context.with_project_type("nodejs");
                        } else if output.contains("pyproject.toml") || output.contains("setup.py") {
                            context = context.with_project_type("python");
                        }
                    }

                    (false, output)
                } else {
                    let msg = result
                        .error()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "Unknown error".to_string());
                    (true, msg)
                };

                if let Some(native_id) = call.native_id.clone() {
                    tool_result_messages.push(ToolResultMessage {
                        tool_use_id: native_id,
                        tool_name: call.tool_name.clone(),
                        output,
                        is_error,
                        is_rejected: false,
                    });
                } else {
                    warn!(
                        "Missing native_id for tool call '{}'; skipping result.",
                        call.tool_name
                    );
                }
            }

            response = session
                .send_tool_results(&tool_result_messages)
                .await
                .map_err(|e| RunAgentError::ContextGatheringFailed(e.to_string()))?;
        }

        // Add gathered information to context
        if !results.is_empty() {
            let summary = results
                .iter()
                .map(|(tool, output)| format!("## {}\n{}", tool, truncate(output, 500)))
                .collect::<Vec<_>>()
                .join("\n\n");
            context.set_structure_summary(&summary);
        }

        Ok(context)
    }
}

/// Format resolved references into a context string.
///
/// Each reference is formatted as a section with title and truncated content.
/// Per-ref budget: 3000 chars, total budget: 12000 chars.
fn format_reference_context(resolved: &[ResolvedReference]) -> String {
    const PER_REF_BUDGET: usize = 3000;
    const TOTAL_BUDGET: usize = 12000;

    let mut output = String::new();
    let mut total_len = 0;

    for r in resolved {
        let section = format!(
            "### {} — {}\n{}\n\n",
            r.reference.label(),
            r.title,
            truncate(&r.content, PER_REF_BUDGET),
        );
        if total_len + section.len() > TOTAL_BUDGET {
            break;
        }
        output.push_str(&section);
        total_len += section.len();
    }

    output
}
