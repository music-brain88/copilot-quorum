//! End-to-end checks that `~/.claude/CLAUDE.md` reaches a prompt only when
//! the user opts in with `context.home_claude_md` (#367).
//!
//! The tests use the real [`LocalContextLoader`], pointed at a temporary home
//! directory that holds a dummy `.claude/CLAUDE.md` with a marker string, and
//! a gateway double that records every prompt. They never change the `HOME`
//! environment variable, which other tests running in parallel read.

use super::LocalContextLoader;
use crate::{JsonSchemaToolConverter, LocalToolExecutor};
use async_trait::async_trait;
use quorum_application::ports::llm_gateway::{
    GatewayError, LlmGateway, LlmSession, StreamObserver,
};
use quorum_application::{
    ConfigAccessorPort, ConfigValue, InitContextInput, InitContextUseCase, NoAgentProgress,
    QuorumConfig, RunAgentUseCase,
};
use quorum_domain::{LlmResponse, Model, USER_GLOBAL_INSTRUCTIONS_HEADING};
use std::fs;
use std::sync::{Arc, Mutex};
use tempfile::{TempDir, tempdir};

const HOME_MARKER: &str = "MARKER-HOME-CLAUDE-MD-367";
const PLANNING_PROMPT_MARK: &str = "Create a detailed plan to accomplish the user's request.";
const EXPLORATION_PROMPT_MARK: &str =
    "Gather context about the project to understand its structure before planning.";

/// Session that records every prompt and answers with plain text, so
/// exploration ends at once and planning ends without a plan.
struct RecordingSession {
    model: Model,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl LlmSession for RecordingSession {
    fn model(&self) -> &Model {
        &self.model
    }

    async fn send(&self, content: &str) -> Result<String, GatewayError> {
        self.prompts.lock().unwrap().push(content.to_string());
        Ok("Done.".to_string())
    }

    async fn send_with_tools(
        &self,
        content: &str,
        _tools: &[serde_json::Value],
    ) -> Result<LlmResponse, GatewayError> {
        self.prompts.lock().unwrap().push(content.to_string());
        Ok(LlmResponse::from_text("Done."))
    }
}

/// Gateway whose sessions all record into one list.
#[derive(Default)]
struct RecordingGateway {
    prompts: Arc<Mutex<Vec<String>>>,
}

impl RecordingGateway {
    fn session(&self, model: &Model) -> Box<dyn LlmSession> {
        Box::new(RecordingSession {
            model: model.clone(),
            prompts: Arc::clone(&self.prompts),
        })
    }
}

#[async_trait]
impl LlmGateway for RecordingGateway {
    async fn create_session(&self, model: &Model) -> Result<Box<dyn LlmSession>, GatewayError> {
        Ok(self.session(model))
    }

    async fn create_session_with_system_prompt(
        &self,
        model: &Model,
        _system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        Ok(self.session(model))
    }

    async fn create_text_only_session(
        &self,
        model: &Model,
        _system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        Ok(self.session(model))
    }

    async fn create_passed_tools_only_session(
        &self,
        model: &Model,
        _system_prompt: &str,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        Ok(self.session(model))
    }

    async fn create_streaming_session(
        &self,
        model: &Model,
        _system_prompt: &str,
        _observer: StreamObserver,
    ) -> Result<Box<dyn LlmSession>, GatewayError> {
        Ok(self.session(model))
    }

    async fn available_models(&self) -> Result<Vec<Model>, GatewayError> {
        Ok(vec![])
    }
}

/// A temporary home directory with a dummy `.claude/CLAUDE.md`.
fn fake_home() -> TempDir {
    let home = tempdir().unwrap();
    fs::create_dir_all(home.path().join(".claude")).unwrap();
    fs::write(
        home.path().join(".claude/CLAUDE.md"),
        format!("# Personal settings\n\n{HOME_MARKER}\n"),
    )
    .unwrap();
    home
}

/// Runs the Agent once (plan only) in `project` with the real loader reading
/// `home`, and returns every prompt sent.
async fn run_agent_prompts(home: &TempDir, project: &TempDir, include: bool) -> Vec<String> {
    let gateway = RecordingGateway::default();
    let prompts = Arc::clone(&gateway.prompts);
    let use_case = RunAgentUseCase::with_context_loader(
        Arc::new(gateway),
        Arc::new(LocalToolExecutor::new()),
        Arc::new(JsonSchemaToolConverter),
        Arc::new(LocalContextLoader::with_home_dir(home.path())),
    );

    let mut config = QuorumConfig::default().with_working_dir(project.path().to_string_lossy());
    config
        .config_set(
            "agent.phase_scope",
            ConfigValue::String("plan-only".to_string()),
        )
        .unwrap();
    config
        .config_set("context.home_claude_md", ConfigValue::Boolean(include))
        .unwrap();

    use_case
        .execute_with_progress(
            config.to_agent_input("List the files in this project"),
            &NoAgentProgress,
        )
        .await
        .expect("the agent run should succeed");

    prompts.lock().unwrap().clone()
}

fn planning_prompt(prompts: &[String]) -> &String {
    let planning: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains(PLANNING_PROMPT_MARK))
        .collect();
    assert_eq!(planning.len(), 1, "exactly one planning prompt");
    planning[0]
}

/// #367: by default, the dummy home file reaches no prompt, and with no
/// context file in the project, exploration runs.
#[tokio::test]
async fn test_default_home_claude_md_reaches_no_prompt() {
    let home = fake_home();
    let project = tempdir().unwrap();

    let prompts = run_agent_prompts(&home, &project, false).await;

    assert!(!planning_prompt(&prompts).contains(HOME_MARKER));
    assert!(
        prompts.iter().all(|p| !p.contains(HOME_MARKER)),
        "the home file must reach no prompt by default"
    );
    assert!(prompts.iter().any(|p| p.contains(EXPLORATION_PROMPT_MARK)));
}

/// #367: with the key true, the dummy home file reaches the planning prompt
/// under its own heading, not under `Primary Context:`, and exploration still
/// runs.
#[tokio::test]
async fn test_opted_in_home_claude_md_is_under_its_own_heading() {
    let home = fake_home();
    let project = tempdir().unwrap();

    let prompts = run_agent_prompts(&home, &project, true).await;

    let planning = planning_prompt(&prompts);
    let heading = format!("{USER_GLOBAL_INSTRUCTIONS_HEADING}:\n");
    let heading_at = planning
        .find(&heading)
        .expect("the planning prompt carries the user's global instructions heading");
    let marker_at = planning.find(HOME_MARKER).unwrap();
    assert!(heading_at < marker_at);
    assert_eq!(planning.matches(HOME_MARKER).count(), 1);
    assert!(!planning.contains("Primary Context:"));
    assert!(
        prompts.iter().any(|p| p.contains(EXPLORATION_PROMPT_MARK)),
        "the home file alone must not skip exploration"
    );
}

/// #367: `/init` never puts the home file in its analysis or synthesis
/// prompts (it has no setting for it), so `.quorum/context.md` is built from
/// project files only.
#[tokio::test]
async fn test_init_prompts_never_carry_home_claude_md() {
    let home = fake_home();
    let project = tempdir().unwrap();
    fs::write(project.path().join("README.md"), "# Demo project").unwrap();
    let gateway = RecordingGateway::default();
    let prompts = Arc::clone(&gateway.prompts);
    let use_case = InitContextUseCase::new(
        Arc::new(gateway),
        Arc::new(LocalContextLoader::with_home_dir(home.path())),
    );

    use_case
        .execute(
            InitContextInput::new(project.path().to_string_lossy(), vec![Model::default()])
                .with_moderator(Model::default()),
        )
        .await
        .expect("/init should succeed");

    let prompts = prompts.lock().unwrap();
    assert!(prompts.iter().any(|p| p.contains("Demo project")));
    assert!(prompts.iter().all(|p| !p.contains(HOME_MARKER)));
    assert!(project.path().join(".quorum/context.md").is_file());
}
