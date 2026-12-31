//! Initialize context use case
//!
//! Uses [`quorum_domain::core::string::truncate`] for UTF-8 safe truncation.
//!
//! This module provides the [`InitContextUseCase`] for generating a project
//! context file using quorum-based analysis. Multiple AI models analyze the
//! project in parallel, and a moderator synthesizes their analyses into a
//! comprehensive context document.
//!
//! # Overview
//!
//! The context initialization process:
//!
//! 1. **Load project files** - Read known files (README, Cargo.toml, etc.)
//! 2. **Parallel analysis** - Query multiple models to analyze the project
//! 3. **Synthesis** - Moderator combines analyses into a unified document
//! 4. **Write output** - Save to `.quorum/context.md`
//!
//! # Usage
//!
//! This use case is typically invoked via the `/init` command in agent mode:
//!
//! ```text
//! agent> /init
//! ```
//!
//! Or programmatically:
//!
//! ```ignore
//! use quorum_application::{InitContextInput, InitContextUseCase};
//!
//! let input = InitContextInput::new("/path/to/project", models)
//!     .with_moderator(moderator_model);
//!
//! let result = use_case.execute(input).await?;
//! println!("Created: {}", result.path);
//! ```
//!
//! # Generated File
//!
//! The generated `.quorum/context.md` file contains:
//!
//! - Project overview
//! - Tech stack information
//! - Architecture description
//! - Key directories
//! - Important concepts
//! - Generation metadata

use crate::ports::context_loader::ContextLoaderPort;
use crate::ports::llm_gateway::{GatewayError, LlmGateway};
use quorum_domain::core::string::truncate;
use quorum_domain::{AgentPromptTemplate, Model};
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;
use tokio::task::JoinSet;
use tracing::{info, warn};

/// Errors that can occur during context initialization.
///
/// These errors represent the various failure modes of the context
/// initialization process.
#[derive(Error, Debug)]
pub enum InitContextError {
    /// The context file already exists and `--force` was not specified.
    ///
    /// The path to the existing file is included in the error message.
    #[error("Context file already exists at {0}")]
    AlreadyExists(String),

    /// No project files were found to analyze.
    ///
    /// This occurs when the project root contains none of the known
    /// context files (README.md, Cargo.toml, etc.).
    #[error("No project files found to analyze")]
    NoFilesFound,

    /// All models failed to analyze the project.
    ///
    /// This occurs when every model in the quorum fails to respond
    /// or returns an error.
    #[error("All models failed to analyze the project")]
    AllModelsFailed,

    /// The synthesis phase failed.
    ///
    /// This occurs when the moderator model fails to combine the
    /// individual analyses into a unified document.
    #[error("Synthesis failed: {0}")]
    SynthesisFailed(String),

    /// Failed to write the context file to disk.
    #[error("Failed to write context file: {0}")]
    WriteError(#[from] std::io::Error),

    /// An error occurred communicating with the LLM gateway.
    #[error("Gateway error: {0}")]
    GatewayError(#[from] GatewayError),
}

/// Input for the InitContext use case.
///
/// Configures the context initialization process, including which
/// models to use and whether to overwrite existing files.
///
/// # Examples
///
/// ```
/// use quorum_domain::Model;
/// use quorum_application::InitContextInput;
///
/// let input = InitContextInput::new("/project", vec![Model::default()])
///     .with_force(true);
/// ```
#[derive(Debug, Clone)]
pub struct InitContextInput {
    /// Project root directory to analyze.
    pub project_root: String,

    /// Models to use for analysis.
    ///
    /// All models will analyze the project in parallel.
    pub models: Vec<Model>,

    /// Model to use for synthesis (moderator).
    ///
    /// This model combines the individual analyses into a unified document.
    pub moderator: Model,

    /// Force overwrite if context file exists.
    ///
    /// When `true`, an existing `.quorum/context.md` will be overwritten.
    pub force: bool,
}

impl InitContextInput {
    /// Creates a new input with the given project root and models.
    ///
    /// The first model is used as the default moderator.
    ///
    /// # Arguments
    ///
    /// * `project_root` - Path to the project root directory
    /// * `models` - List of models to use for analysis
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_domain::Model;
    /// use quorum_application::InitContextInput;
    ///
    /// let input = InitContextInput::new("/project", Model::default_models());
    /// ```
    pub fn new(project_root: impl Into<String>, models: Vec<Model>) -> Self {
        let moderator = models.first().cloned().unwrap_or_default();
        Self {
            project_root: project_root.into(),
            models,
            moderator,
            force: false,
        }
    }

    /// Sets the moderator model for synthesis.
    ///
    /// # Arguments
    ///
    /// * `moderator` - The model to use for combining analyses
    pub fn with_moderator(mut self, moderator: Model) -> Self {
        self.moderator = moderator;
        self
    }

    /// Enables or disables force overwrite.
    ///
    /// # Arguments
    ///
    /// * `force` - When `true`, existing context files will be overwritten
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }
}

/// Output from the InitContext use case.
///
/// Contains the results of a successful context initialization,
/// including the path to the created file and its content.
#[derive(Debug, Clone)]
pub struct InitContextOutput {
    /// Path to the created context file.
    pub path: String,

    /// Generated content of the context file.
    pub content: String,

    /// Names of models that contributed to the analysis.
    ///
    /// Only includes models that successfully completed their analysis.
    pub contributing_models: Vec<String>,
}

/// Progress notifier for context initialization.
///
/// Implement this trait to receive callbacks during the initialization
/// process. This is useful for displaying progress in a UI.
///
/// # Default Implementation
///
/// All methods have empty default implementations, so you only need
/// to implement the callbacks you're interested in.
pub trait InitContextProgressNotifier: Send + Sync {
    /// Called when starting to load project files.
    fn on_loading_files(&self) {}

    /// Called when starting the analysis phase.
    ///
    /// # Arguments
    ///
    /// * `model_count` - Number of models that will analyze the project
    fn on_analysis_start(&self, _model_count: usize) {}

    /// Called when a model completes its analysis.
    ///
    /// # Arguments
    ///
    /// * `model` - The model that completed
    fn on_model_complete(&self, _model: &Model) {}

    /// Called when a model fails to analyze the project.
    ///
    /// The remaining models still contribute to synthesis, so `/init` does not
    /// abort — but the reduced diversity (and, for unavailable models, a
    /// misconfigured `models.review`) must be visible instead of only reaching
    /// the WARN log. See #262.
    ///
    /// # Arguments
    ///
    /// * `model` - The model that failed
    /// * `error` - Human-readable failure reason (e.g. "Model not available")
    fn on_model_failed(&self, _model: &Model, _error: &str) {}

    /// Called when starting the synthesis phase.
    fn on_synthesis_start(&self) {}

    /// Called when the context file has been created.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the created file
    fn on_complete(&self, _path: &str) {}
}

/// No-op implementation of progress notifier.
///
/// Used when progress notifications are not needed.
pub struct NoInitContextProgress;
impl InitContextProgressNotifier for NoInitContextProgress {}

/// Use case for initializing project context using quorum.
///
/// This use case orchestrates the context initialization process:
///
/// 1. Verifies the context file doesn't already exist (unless `force` is set)
/// 2. Loads all known project files
/// 3. Queries multiple models in parallel for project analysis
/// 4. Has a moderator model synthesize the analyses
/// 5. Writes the result to `.quorum/context.md`
///
/// # Type Parameters
///
/// * `G` - The LLM gateway type
/// * `C` - The context loader type
///
/// # Examples
///
/// ```ignore
/// use quorum_application::{InitContextInput, InitContextUseCase};
/// use std::sync::Arc;
///
/// let use_case = InitContextUseCase::new(gateway, context_loader);
/// let input = InitContextInput::new("/project", models);
///
/// let output = use_case.execute(input).await?;
/// println!("Generated context file at: {}", output.path);
/// ```
pub struct InitContextUseCase {
    gateway: Arc<dyn LlmGateway>,
    context_loader: Arc<dyn ContextLoaderPort>,
}

impl InitContextUseCase {
    /// Creates a new InitContextUseCase.
    ///
    /// # Arguments
    ///
    /// * `gateway` - LLM gateway for model communication
    /// * `context_loader` - Context loader for file operations
    pub fn new(gateway: Arc<dyn LlmGateway>, context_loader: Arc<dyn ContextLoaderPort>) -> Self {
        Self {
            gateway,
            context_loader,
        }
    }

    /// Executes the context initialization without progress reporting.
    ///
    /// This is a convenience method that uses [`NoInitContextProgress`].
    ///
    /// # Arguments
    ///
    /// * `input` - Configuration for the initialization
    ///
    /// # Returns
    ///
    /// The initialization output on success, or an error.
    ///
    /// # Errors
    ///
    /// See [`InitContextError`] for possible error conditions.
    pub async fn execute(
        &self,
        input: InitContextInput,
    ) -> Result<InitContextOutput, InitContextError> {
        self.execute_with_progress(input, &NoInitContextProgress)
            .await
    }

    /// Executes the context initialization with progress notifications.
    ///
    /// # Arguments
    ///
    /// * `input` - Configuration for the initialization
    /// * `progress` - Progress notifier for callbacks
    ///
    /// # Returns
    ///
    /// The initialization output on success, or an error.
    ///
    /// # Errors
    ///
    /// - [`InitContextError::AlreadyExists`] - Context file exists and `force` is false
    /// - [`InitContextError::NoFilesFound`] - No project files to analyze
    /// - [`InitContextError::AllModelsFailed`] - All models failed to respond
    /// - [`InitContextError::SynthesisFailed`] - Moderator failed to synthesize
    /// - [`InitContextError::WriteError`] - Could not write context file
    /// - [`InitContextError::GatewayError`] - LLM communication error
    pub async fn execute_with_progress(
        &self,
        input: InitContextInput,
        progress: &dyn InitContextProgressNotifier,
    ) -> Result<InitContextOutput, InitContextError> {
        let project_root = Path::new(&input.project_root);

        // Check if context file already exists
        if !input.force && self.context_loader.context_file_exists(project_root) {
            let path = self.context_loader.context_file_path(project_root);
            return Err(InitContextError::AlreadyExists(
                path.to_string_lossy().to_string(),
            ));
        }

        // Load project files
        progress.on_loading_files();
        let files = self.context_loader.load_known_files(project_root);

        if files.is_empty() {
            return Err(InitContextError::NoFilesFound);
        }

        // Build the project files summary for analysis
        let project_files_text = files
            .iter()
            .map(|f| {
                format!(
                    "### {}\n```\n{}\n```",
                    f.filename(),
                    truncate(&f.content, 2000)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        // Query all models in parallel for analysis
        info!(
            "Starting project analysis with {} models",
            input.models.len()
        );
        progress.on_analysis_start(input.models.len());

        let analysis_prompt = AgentPromptTemplate::context_analysis(&project_files_text);
        let mut join_set = JoinSet::new();

        for model in input.models.iter() {
            let gateway = Arc::clone(&self.gateway);
            let model = model.clone();
            let prompt = analysis_prompt.clone();

            join_set.spawn(async move {
                let result = Self::query_model(gateway.as_ref(), &model, &prompt).await;
                (model, result)
            });
        }

        // Collect analyses
        let mut analyses = Vec::new();
        let mut contributing_models = Vec::new();

        while let Some(result) = join_set.join_next().await {
            match result {
                Ok((model, Ok(analysis))) => {
                    info!("Model {} completed analysis", model);
                    progress.on_model_complete(&model);
                    contributing_models.push(model.to_string());
                    analyses.push((model.to_string(), analysis));
                }
                Ok((model, Err(e))) => {
                    warn!("Model {} failed to analyze: {}", model, e);
                    progress.on_model_failed(&model, &e.to_string());
                }
                Err(e) => {
                    warn!("Task join error: {}", e);
                }
            }
        }

        if analyses.is_empty() {
            return Err(InitContextError::AllModelsFailed);
        }

        // Synthesize the analyses using the moderator
        progress.on_synthesis_start();
        info!(
            "Synthesizing {} analyses with moderator {}",
            analyses.len(),
            input.moderator
        );

        let date = current_date();
        let synthesis_prompt = AgentPromptTemplate::context_synthesis(&analyses, &date);
        let system_prompt = AgentPromptTemplate::context_synthesis_system();

        // Text-only: the synthesis works from the analyses embedded in the
        // prompt, so the session gets no tools (#372).
        let session = self
            .gateway
            .create_text_only_session(&input.moderator, system_prompt)
            .await?;

        let content = session
            .send(&synthesis_prompt)
            .await
            .map_err(|e| InitContextError::SynthesisFailed(e.to_string()))?;

        // Write the context file
        self.context_loader
            .write_context_file(project_root, &content)?;

        let path = self
            .context_loader
            .context_file_path(project_root)
            .to_string_lossy()
            .to_string();

        progress.on_complete(&path);

        Ok(InitContextOutput {
            path,
            content,
            contributing_models,
        })
    }

    /// Queries a single model for project analysis.
    ///
    /// The session is text-only: the prompt embeds the project files, so the
    /// model needs no tools, and a session with the Copilot CLI built-in tools
    /// could read files outside the project (#372).
    ///
    /// # Arguments
    ///
    /// * `gateway` - The LLM gateway
    /// * `model` - The model to query
    /// * `prompt` - The analysis prompt
    ///
    /// # Returns
    ///
    /// The model's analysis response, or an error.
    async fn query_model(
        gateway: &dyn LlmGateway,
        model: &Model,
        prompt: &str,
    ) -> Result<String, GatewayError> {
        let session = gateway
            .create_text_only_session(model, AgentPromptTemplate::context_analysis_system())
            .await?;
        session.send(prompt).await
    }
}

/// Gets the current local date as a string (YYYY-MM-DD format).
///
/// Delegates all calendar arithmetic (leap years, month lengths) to `chrono`
/// instead of the previous hand-rolled epoch-day calculation, which ignored
/// leap years and assumed 30-day months and could drift the date up to ~15
/// days into the future.
fn current_date() -> String {
    current_date_from(chrono::Local::now())
}

/// Formats the given instant as its local calendar date (`YYYY-MM-DD`).
///
/// Takes the "now" instant as a parameter so tests can capture a single
/// `Local::now()` and feed both the value under test and the expectation
/// from it, avoiding a midnight-boundary race between two separate clock
/// reads.
fn current_date_from<Tz: chrono::TimeZone>(now: chrono::DateTime<Tz>) -> String {
    format_ymd(now.date_naive())
}

/// Formats a [`chrono::NaiveDate`] as `YYYY-MM-DD`.
///
/// Extracted as a pure function so date-boundary behaviour (leap years,
/// month lengths) can be unit-tested without depending on the system clock.
fn format_ymd(date: chrono::NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::llm_gateway::{LlmSession, StreamObserver};
    use quorum_domain::context::{KnownContextFile, LoadedContextFile};
    use std::sync::Mutex;

    #[test]
    fn test_init_context_input() {
        let input = InitContextInput::new("/project", vec![Model::default()])
            .with_moderator(Model::default())
            .with_force(true);

        assert_eq!(input.project_root, "/project");
        assert!(input.force);
    }

    use chrono::{Days, NaiveDate};

    /// Builds the date that corresponds to `days` since the Unix epoch.
    fn date_from_epoch_days(days: u64) -> NaiveDate {
        NaiveDate::from_ymd_opt(1970, 1, 1)
            .unwrap()
            .checked_add_days(Days::new(days))
            .unwrap()
    }

    #[test]
    fn format_ymd_zero_pads_month_and_day() {
        let date = NaiveDate::from_ymd_opt(2026, 7, 2).unwrap();
        assert_eq!(format_ymd(date), "2026-07-02");
    }

    /// Regression test for #290: the old `chrono_lite_date()` computed
    /// `196 % 30 + 1 = 17` for epoch day 20636 and returned `2026-07-17`,
    /// drifting 15 days into the future. chrono must return the real date.
    #[test]
    fn regression_epoch_day_20636_is_july_2nd() {
        let date = date_from_epoch_days(20636);
        assert_eq!(format_ymd(date), "2026-07-02");
    }

    #[test]
    fn handles_leap_day() {
        // 2024 is a leap year, so Feb 29 exists.
        let leap_day = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(format_ymd(leap_day), "2024-02-29");

        // Day after the leap day rolls into March.
        let next = leap_day.checked_add_days(Days::new(1)).unwrap();
        assert_eq!(format_ymd(next), "2024-03-01");
    }

    #[test]
    fn handles_end_of_month_and_year_boundaries() {
        // 31-day month boundary (July -> August).
        let end_of_july = NaiveDate::from_ymd_opt(2026, 7, 31).unwrap();
        let next = end_of_july.checked_add_days(Days::new(1)).unwrap();
        assert_eq!(format_ymd(next), "2026-08-01");

        // Year boundary.
        let new_year_eve = NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
        let new_year = new_year_eve.checked_add_days(Days::new(1)).unwrap();
        assert_eq!(format_ymd(new_year), "2026-01-01");
    }

    #[test]
    fn current_date_matches_local_now() {
        // Capture "now" once so both sides use the same instant — reading the
        // clock twice could straddle midnight and flake the assertion.
        let now = chrono::Local::now();
        let expected = format_ymd(now.date_naive());
        assert_eq!(current_date_from(now), expected);
    }

    /// Gateway whose sessions never open, so every model analysis fails.
    struct FailingGateway;

    #[async_trait::async_trait]
    impl LlmGateway for FailingGateway {
        async fn create_session(
            &self,
            _model: &Model,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Err(GatewayError::Other("session unavailable".into()))
        }

        async fn create_session_with_system_prompt(
            &self,
            model: &Model,
            _system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.create_session(model).await
        }

        async fn create_text_only_session(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.create_session_with_system_prompt(model, system_prompt)
                .await
        }

        async fn create_passed_tools_only_session(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.create_session_with_system_prompt(model, system_prompt)
                .await
        }

        async fn create_streaming_session(
            &self,
            model: &Model,
            system_prompt: &str,
            _observer: StreamObserver,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            self.create_session_with_system_prompt(model, system_prompt)
                .await
        }

        async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
            Ok(vec![])
        }
    }

    /// Context loader stub that reports one loadable file and no existing output.
    struct StubLoader;

    impl ContextLoaderPort for StubLoader {
        fn load_known_files(&self, _project_root: &Path) -> Vec<LoadedContextFile> {
            vec![LoadedContextFile::new(
                KnownContextFile::CargoToml,
                "/project/Cargo.toml",
                "[package]\nname = \"demo\"",
            )]
        }

        fn context_file_exists(&self, _project_root: &Path) -> bool {
            false
        }

        fn write_context_file(&self, _project_root: &Path, _content: &str) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingProgress {
        failed: Mutex<Vec<String>>,
    }

    impl InitContextProgressNotifier for RecordingProgress {
        fn on_model_failed(&self, model: &Model, _error: &str) {
            self.failed.lock().unwrap().push(model.to_string());
        }
    }

    #[tokio::test]
    async fn test_model_failure_is_reported_to_progress() {
        // Regression test for #261: a model that fails during analysis must be
        // surfaced via on_model_failed, not silently swallowed.
        let use_case = InitContextUseCase::new(Arc::new(FailingGateway), Arc::new(StubLoader));
        let input = InitContextInput::new("/project", vec![Model::default()])
            .with_moderator(Model::default());
        let progress = RecordingProgress::default();

        let result = use_case.execute_with_progress(input, &progress).await;

        assert!(matches!(result, Err(InitContextError::AllModelsFailed)));
        assert_eq!(
            progress.failed.lock().unwrap().len(),
            1,
            "the failed model must be reported exactly once"
        );
    }

    /// Which gateway method created a session.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Call {
        Plain,
        WithSystemPrompt,
        TextOnly,
        PassedToolsOnly,
        Streaming,
    }

    /// Session that answers every message with a fixed text.
    struct FixedSession(Model);

    #[async_trait::async_trait]
    impl LlmSession for FixedSession {
        fn model(&self) -> &Model {
            &self.0
        }

        async fn send(&self, _content: &str) -> Result<String, GatewayError> {
            Ok(format!("analysis by {}", self.0))
        }
    }

    /// Records which method created each session, for which model, and with
    /// which system prompt. Every trait method is implemented separately, so a
    /// session created through the wrong method shows up under its own [`Call`].
    #[derive(Default)]
    struct RecordingGateway {
        calls: Mutex<Vec<(Call, Model, Option<String>)>>,
    }

    impl RecordingGateway {
        fn record(&self, call: Call, model: &Model, prompt: Option<&str>) -> Box<dyn LlmSession> {
            self.calls
                .lock()
                .unwrap()
                .push((call, model.clone(), prompt.map(str::to_string)));
            Box::new(FixedSession(model.clone()))
        }

        fn calls(&self) -> Vec<(Call, Model, Option<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl LlmGateway for RecordingGateway {
        async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::Plain, model, None))
        }

        async fn create_session_with_system_prompt(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::WithSystemPrompt, model, Some(system_prompt)))
        }

        async fn create_text_only_session(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::TextOnly, model, Some(system_prompt)))
        }

        async fn create_passed_tools_only_session(
            &self,
            model: &Model,
            system_prompt: &str,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::PassedToolsOnly, model, Some(system_prompt)))
        }

        async fn create_streaming_session(
            &self,
            model: &Model,
            system_prompt: &str,
            _observer: StreamObserver,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Ok(self.record(Call::Streaming, model, Some(system_prompt)))
        }

        async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
            Ok(vec![])
        }
    }

    /// Regression test for #372: the /init analysis and synthesis must run in
    /// text-only sessions, so the Copilot CLI built-in tools cannot read files
    /// outside the project. The analysis session gets
    /// `context_analysis_system` and the synthesis session keeps
    /// `context_synthesis_system`.
    #[tokio::test]
    async fn test_analysis_and_synthesis_use_text_only_sessions() {
        let gateway = Arc::new(RecordingGateway::default());
        let use_case = InitContextUseCase::new(gateway.clone(), Arc::new(StubLoader));
        let analysts = vec![Model::ClaudeSonnet45, Model::Gpt53Codex];
        let moderator = Model::ClaudeOpus45;
        let input =
            InitContextInput::new("/project", analysts.clone()).with_moderator(moderator.clone());

        let output = use_case
            .execute_with_progress(input, &NoInitContextProgress)
            .await
            .expect("init must succeed");
        assert_eq!(output.contributing_models.len(), analysts.len());

        let calls = gateway.calls();
        assert_eq!(
            calls.len(),
            analysts.len() + 1,
            "one session per analyst and one for the moderator: {calls:?}"
        );

        for (call, model, _) in &calls {
            match call {
                Call::TextOnly => {}
                Call::Plain | Call::WithSystemPrompt | Call::PassedToolsOnly | Call::Streaming => {
                    panic!("{model} got a {call:?} session, expected TextOnly: {calls:?}")
                }
            }
        }

        let analysis_system = AgentPromptTemplate::context_analysis_system();
        let synthesis_system = AgentPromptTemplate::context_synthesis_system();

        for analyst in &analysts {
            let prompts: Vec<_> = calls
                .iter()
                .filter(|(_, model, prompt)| {
                    model == analyst && prompt.as_deref() == Some(analysis_system)
                })
                .collect();
            assert_eq!(
                prompts.len(),
                1,
                "{analyst} must get one analysis session with context_analysis_system: {calls:?}"
            );
        }

        let synthesis: Vec<_> = calls
            .iter()
            .filter(|(_, model, prompt)| {
                *model == moderator && prompt.as_deref() == Some(synthesis_system)
            })
            .collect();
        assert_eq!(
            synthesis.len(),
            1,
            "the moderator must get one synthesis session with context_synthesis_system: {calls:?}"
        );
    }
}
