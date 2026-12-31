//! Copilot session management.
//!
//! Provides [`CopilotSession`] which implements
//! [`LlmSession`] for
//! maintaining a conversation with a specific LLM model through the Copilot CLI.
//!
//! # Feature support
//!
//! A single `CopilotSession` encapsulates one LLM conversation. Depending on
//! the feature, sessions are used differently:
//!
//! | Feature | Session usage |
//! |---------|--------------|
//! | **Solo mode** | [`send`](CopilotSession) for text Q&A |
//! | **Quorum Discussion** | Multiple sessions in parallel, each with its own [`SessionChannel`] |
//! | **Ensemble Planning** | N plan-generation + N×(N−1) voting sessions |
//! | **Native Tool Use** | [`send_with_tools`](CopilotSession) creates a second tool-enabled session internally |
//! | **Agent System** | Multi-turn loop: `send_with_tools` → execute → [`send_tool_results`](CopilotSession) → repeat |
//!
//! # Tool session lifecycle
//!
//! When [`send_with_tools`](CopilotSession) is called, a **separate** Copilot
//! session is created with tool definitions attached. This tool session is
//! stored internally so that subsequent calls to
//! [`send_tool_results`](CopilotSession) can reuse the same session and
//! channel for the multi-turn tool-use loop.

use crate::copilot::error::{CopilotError, Result};
use crate::copilot::protocol::{
    CopilotToolDefinition, CreateSessionParams, JsonRpcRequest, JsonRpcResponseOut, SendParams,
    SessionEventOptions, SystemMessageConfig, SystemMessageMode, ToolCallResult,
};
use crate::copilot::router::{MessageRouter, SessionChannel, SessionPermissions};
use crate::copilot::transport::StreamingOutcome;
use async_trait::async_trait;
use quorum_application::ports::llm_gateway::{
    GatewayError, LlmSession, StreamObserver, ToolResultMessage,
};
use quorum_domain::Model;
use quorum_domain::session::response::{ContentBlock, LlmResponse, StopReason};
use quorum_domain::util::truncate_str;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, trace, warn};

/// Internal state for a tool-enabled session (**Native Tool Use**).
///
/// Created by [`CopilotSession::create_tool_session_and_send`] when the
/// application layer calls [`send_with_tools`](LlmSession::send_with_tools).
/// Holds its own [`SessionChannel`] so that the multi-turn tool-call loop
/// can continue reading from the same session across multiple
/// [`send_tool_results`](LlmSession::send_tool_results) calls.
struct ToolSessionState {
    /// Session ID for the tool-enabled session (re-created with tools).
    #[allow(dead_code)]
    session_id: String,
    /// Dedicated channel for the tool-enabled session.
    channel: SessionChannel,
    /// Pending `tool.call` request awaiting our response.
    pending_tool_call: Option<PendingToolCall>,
}

/// A pending tool invocation awaiting our result.
///
/// Copilot CLI delivers tool calls through two distinct mechanisms depending
/// on how the tool was registered and the CLI version:
///
/// - `Legacy` — built-in tools (and pre-1.0.25 user tools) arrive as a
///   JSON-RPC `tool.call` request; the reply is a JSON-RPC response with the
///   matching numeric id.
/// - `External` — user-defined tools on Copilot CLI 1.0.25+ arrive as
///   `external_tool.requested` session events; the reply is an outgoing
///   `session.tools.handlePendingToolCall` RPC keyed by a UUID string.
///
/// The variant determines which [`MessageRouter`](super::router::MessageRouter)
/// method `send_tool_results` dispatches to.
enum PendingToolCall {
    /// Legacy `tool.call` — respond via `send_response(JsonRpcResponseOut)`.
    Legacy { request_id: u64 },
    /// CLI 1.0.25+ `external_tool.requested` — respond via
    /// `respond_to_external_tool(session_id, request_id, result)`.
    External {
        session_id: String,
        request_id: String,
    },
}

/// An active conversation session with a specific Copilot model.
///
/// Implements [`LlmSession`] for use with the application layer.
/// Each instance holds its own [`SessionChannel`] for receiving routed
/// messages from the [`MessageRouter`], ensuring complete isolation from
/// other concurrent sessions.
///
/// # Feature support
///
/// - **Text Q&A** (Solo, Quorum, Ensemble): [`send`](LlmSession::send) /
///   [`ask_streaming`](Self::ask_streaming)
/// - **Native Tool Use**: [`send_with_tools`](LlmSession::send_with_tools)
///   creates an internal tool session; [`send_tool_results`](LlmSession::send_tool_results)
///   continues the multi-turn loop.
/// - **Cancellation**: [`ask_with_cancellation`](Self::ask_with_cancellation)
///   for user-interruptible Quorum Discussion phases.
pub struct CopilotSession {
    router: Arc<MessageRouter>,
    session_id: String,
    channel: Mutex<SessionChannel>,
    model: Model,
    system_prompt: Option<String>,
    tool_session: Mutex<Option<ToolSessionState>>,
    /// How `send_with_tools` builds the tool session, decided from the
    /// session's [`SessionKind`] by [`tool_session_kind`].
    tool_session_kind: ToolSessionKind,
    /// Optional observer that receives each streaming text chunk.
    /// Injected at construction time via [`new_with_observer`](Self::new_with_observer),
    /// immutable thereafter (no Mutex needed).
    stream_observer: Option<StreamObserver>,
}

/// The kind of session a constructor creates, with its system prompt, which
/// decides the `session.create` parameters that [`session_params`] builds.
///
/// A text-only session always carries a system prompt: without one there would
/// be no `systemMessage` to replace the CLI's default system prompt with, and a
/// session without tools would inherit the default prompt that encourages tool
/// use (#349).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionKind<'a> {
    /// [`CopilotSession::new_with_system_prompt`]: built-in tools available.
    BuiltInTools(Option<&'a str>),
    /// [`CopilotSession::new_with_observer`]: built-in tools disabled for the
    /// session itself, which `send()` uses (Quorum Discussion). The system
    /// prompt is still appended to the default, because `send_with_tools()`
    /// (e.g. `create_plan` in Ensemble Planning) passes the same prompt to a
    /// separate tool session, which `create_tool_session_and_send` creates
    /// without `availableTools`, so built-in tools stay available there.
    /// The session asks the CLI for streamed deltas, so that the observer
    /// receives the response chunk by chunk (#366).
    Streaming(Option<&'a str>),
    /// [`CopilotSession::new_text_only`]: no tools at all, so the system prompt
    /// replaces the default one that encourages tool use (#349).
    TextOnly(&'a str),
    /// [`CopilotSession::new_passed_tools_only`]: the session itself is like
    /// `TextOnly` (`availableTools: []`, system prompt replacing the default
    /// one), and `send_with_tools()` creates a tool session that can use only
    /// the passed tools ([`ToolSessionKind::PassedToolsOnly`], #388).
    PassedToolsOnly(&'a str),
}

/// How `send_with_tools()` builds the separate tool session of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolSessionKind {
    /// The CLI's built-in tools stay available next to the passed ones (no
    /// `availableTools`), the system prompt is appended to the default one,
    /// and permissions are auto-approved (`setApproveAll`).
    WithBuiltInTools,
    /// Only the passed tools are available (`availableTools` lists them as
    /// `custom:<name>`, which matches a tool passed in `tools` or registered
    /// by a custom agent but no built-in or MCP tool of the same name, while
    /// a bare name matches built-in, MCP and passed tools alike — #395), the
    /// system prompt replaces the default one, and only the passed tools'
    /// permission requests are approved (#388).
    PassedToolsOnly,
}

/// The tool session that a session of `kind` creates in `send_with_tools()`.
fn tool_session_kind(kind: SessionKind<'_>) -> ToolSessionKind {
    match kind {
        SessionKind::BuiltInTools(_) | SessionKind::Streaming(_) | SessionKind::TextOnly(_) => {
            ToolSessionKind::WithBuiltInTools
        }
        SessionKind::PassedToolsOnly(_) => ToolSessionKind::PassedToolsOnly,
    }
}

/// The permission handling of a session of `kind` itself.
///
/// The session of the passed-tools-only kind is given no tool to approve:
/// `send()` has no tools.
fn session_permissions(kind: SessionKind<'_>) -> SessionPermissions {
    match kind {
        SessionKind::BuiltInTools(_) | SessionKind::Streaming(_) | SessionKind::TextOnly(_) => {
            SessionPermissions::ApproveAll
        }
        SessionKind::PassedToolsOnly(_) => SessionPermissions::PassedToolsOnly {
            allowed_tools: Vec::new(),
        },
    }
}

/// The `availableTools` entry that selects the passed tool `name`.
///
/// `custom:<name>` matches a tool passed in `tools` or a tool registered by
/// a custom agent, and no built-in or MCP tool of the same name; a bare name
/// would also select a built-in or MCP tool of the same name (the SDK bundled
/// with Copilot CLI 1.0.122, `types.d.ts` and `toolSet.d.ts`). Quorum's
/// `session.create` registers no custom agent, so here the entry selects only
/// the passed tool. Copilot CLI 1.0.122 accepted it with gpt-6.2-sol,
/// grok-4.7 and gemini-4-carbon: the passed tool stayed callable, its
/// permission request still named it without the prefix, and
/// `session.tools.getCurrentMetadata` listed only it (#395). Neither a
/// same-named built-in or MCP tool nor a session with custom-agent tools was
/// tried.
fn passed_tool_selector(name: &str) -> String {
    format!("custom:{name}")
}

/// The permission handling of a tool session of `kind` that was passed
/// `tools`.
///
/// The allowed names stay bare (not [`passed_tool_selector`]): the CLI's
/// `permission.requested` events name a passed tool without the `custom:`
/// prefix (#395).
fn tool_session_permissions(
    kind: ToolSessionKind,
    tools: &[CopilotToolDefinition],
) -> SessionPermissions {
    match kind {
        ToolSessionKind::WithBuiltInTools => SessionPermissions::ApproveAll,
        ToolSessionKind::PassedToolsOnly => SessionPermissions::PassedToolsOnly {
            allowed_tools: tools.iter().map(|t| t.name.clone()).collect(),
        },
    }
}

/// The `events` option of `session.create` for a session whose response is
/// read for a [`StreamObserver`] or not.
///
/// A session with an observer asks the CLI for `assistant.message_delta`
/// events, so the observer receives each chunk as the model writes it (#366).
/// A session without one omits `events`: its caller waits for the whole
/// response anyway, so its `session.create` stays as it was.
fn stream_events(has_observer: bool) -> Option<SessionEventOptions> {
    has_observer.then_some(SessionEventOptions { streaming: true })
}

/// Build the `session.create` parameters for a session constructor.
fn session_params(model: &Model, kind: SessionKind<'_>) -> CreateSessionParams {
    let (system_prompt, mode, available_tools, has_observer) = match kind {
        SessionKind::BuiltInTools(prompt) => (prompt, SystemMessageMode::Append, None, false),
        SessionKind::Streaming(prompt) => (prompt, SystemMessageMode::Append, Some(vec![]), true),
        SessionKind::TextOnly(prompt) | SessionKind::PassedToolsOnly(prompt) => (
            Some(prompt),
            SystemMessageMode::Replace,
            Some(vec![]),
            false,
        ),
    };

    CreateSessionParams {
        model: Some(model.to_string()),
        system_prompt: system_prompt.map(str::to_string),
        system_message: system_prompt.map(|content| SystemMessageConfig {
            mode,
            content: content.to_string(),
        }),
        tools: None,
        available_tools,
        events: stream_events(has_observer),
    }
}

/// Build the `session.create` parameters for the tool session that
/// [`CopilotSession::create_tool_session_and_send`] creates.
///
/// A [`ToolSessionKind::WithBuiltInTools`] tool session keeps the CLI's
/// built-in tools next to the passed ones (no `availableTools`) and appends
/// the system prompt to the default one. A [`ToolSessionKind::PassedToolsOnly`]
/// tool session sends `availableTools` with the passed tools as
/// `custom:<name>` ([`passed_tool_selector`], #395), so the built-in and MCP
/// tools are not available, and replaces the default system prompt (#388).
/// It asks for streamed deltas when the session that creates it has an
/// observer, which receives the tool session's chunks too.
fn tool_session_params(
    model: &Model,
    system_prompt: Option<&str>,
    tools: Vec<CopilotToolDefinition>,
    has_observer: bool,
    kind: ToolSessionKind,
) -> CreateSessionParams {
    let (mode, available_tools) = match kind {
        ToolSessionKind::WithBuiltInTools => (SystemMessageMode::Append, None),
        ToolSessionKind::PassedToolsOnly => (
            SystemMessageMode::Replace,
            Some(
                tools
                    .iter()
                    .map(|t| passed_tool_selector(&t.name))
                    .collect(),
            ),
        ),
    };
    CreateSessionParams {
        model: Some(model.to_string()),
        system_prompt: system_prompt.map(str::to_string),
        system_message: system_prompt.map(|content| SystemMessageConfig {
            mode,
            content: content.to_string(),
        }),
        tools: Some(tools),
        available_tools,
        events: stream_events(has_observer),
    }
}

impl CopilotSession {
    /// Create a new session with the specified model.
    ///
    /// Delegates to [`MessageRouter::create_session`] which handles the
    /// `session.create` → `session.start` handshake internally.
    pub async fn new(router: Arc<MessageRouter>, model: Model) -> Result<Self> {
        Self::new_with_system_prompt(router, model, None).await
    }

    /// Create a new session with a system prompt
    pub async fn new_with_system_prompt(
        router: Arc<MessageRouter>,
        model: Model,
        system_prompt: Option<String>,
    ) -> Result<Self> {
        info!("Creating session with model: {}", model);

        let kind = SessionKind::BuiltInTools(system_prompt.as_deref());
        let params = session_params(&model, kind);
        let tool_session_kind = tool_session_kind(kind);

        let (session_id, channel) = router
            .create_session(params, session_permissions(kind))
            .await?;
        debug!("Session created: {}", session_id);

        Ok(Self {
            router,
            session_id,
            channel: Mutex::new(channel),
            model,
            system_prompt,
            tool_session: Mutex::new(None),
            tool_session_kind,
            stream_observer: None,
        })
    }

    /// Create a new session with a stream observer for real-time chunk delivery.
    ///
    /// The observer receives each text chunk as it arrives from the LLM,
    /// enabling per-model live streaming in the TUI. The session asks the CLI
    /// for streamed deltas (`events.streaming`), without which the CLI sends
    /// each message only once, whole, at the end of the turn (#366).
    ///
    /// Sends `availableTools: []` to disable Copilot CLI built-in tools in
    /// this session, so a model answering through `send()` (the three phases
    /// of Quorum Discussion) cannot execute commands. `send_with_tools()`
    /// does not use this session: it creates a separate tool session without
    /// `availableTools`, so in Ensemble Planning the built-in tools stay
    /// available next to the passed tools. The observer receives the chunks
    /// of both sessions, and the system prompt is appended to the CLI's
    /// default one because the tool session reuses it.
    pub async fn new_with_observer(
        router: Arc<MessageRouter>,
        model: Model,
        system_prompt: Option<String>,
        observer: StreamObserver,
    ) -> Result<Self> {
        info!("Creating streaming session with model: {}", model);

        let kind = SessionKind::Streaming(system_prompt.as_deref());
        let params = session_params(&model, kind);
        let tool_session_kind = tool_session_kind(kind);

        let (session_id, channel) = router
            .create_session(params, session_permissions(kind))
            .await?;
        debug!("Streaming session created: {}", session_id);

        Ok(Self {
            router,
            session_id,
            channel: Mutex::new(channel),
            model,
            system_prompt,
            tool_session: Mutex::new(None),
            tool_session_kind,
            stream_observer: Some(observer),
        })
    }

    /// Create a text-only session that disables all Copilot CLI built-in tools.
    ///
    /// Sends `availableTools: []` to the CLI, preventing the model from
    /// executing any tools (file operations, `gh` commands, subagents, etc.).
    /// Used for review sessions where the model should only produce text.
    ///
    /// The system prompt is sent with `mode: "replace"`, so the CLI's default
    /// system prompt (which encourages tool use and carries the user's custom
    /// instructions) is not part of the session (#349).
    pub async fn new_text_only(
        router: Arc<MessageRouter>,
        model: Model,
        system_prompt: String,
    ) -> Result<Self> {
        info!("Creating text-only session with model: {}", model);

        let kind = SessionKind::TextOnly(&system_prompt);
        let params = session_params(&model, kind);
        let tool_session_kind = tool_session_kind(kind);

        let (session_id, channel) = router
            .create_session(params, session_permissions(kind))
            .await?;
        debug!("Text-only session created: {}", session_id);

        Ok(Self {
            router,
            session_id,
            channel: Mutex::new(channel),
            model,
            system_prompt: Some(system_prompt),
            tool_session: Mutex::new(None),
            tool_session_kind,
            stream_observer: None,
        })
    }

    /// Create a session whose `send_with_tools()` can use only the tools
    /// passed to each call (#388).
    ///
    /// The session itself is like [`new_text_only`](Self::new_text_only):
    /// `availableTools: []` and the system prompt with `mode: "replace"`, so
    /// `send()` has no tools. The tool session that `send_with_tools()`
    /// creates sends `availableTools` with the passed tools as
    /// `custom:<name>` (#395), which leaves out the CLI's built-in and MCP
    /// tools (by the bundled SDK's types, even one with the name of a passed
    /// tool), and replaces the default system prompt too.
    ///
    /// Both sessions send `session.permissions.setRequired` instead of
    /// `setApproveAll`, and approve only `custom-tool` permission requests for
    /// the passed tools ([`SessionPermissions::PassedToolsOnly`]); creating
    /// either session fails when `setRequired` fails.
    ///
    /// Checked with Copilot CLI 1.0.122 only; whether later versions keep
    /// treating these options the same way has not been checked.
    pub async fn new_passed_tools_only(
        router: Arc<MessageRouter>,
        model: Model,
        system_prompt: String,
    ) -> Result<Self> {
        info!("Creating passed-tools-only session with model: {}", model);

        let kind = SessionKind::PassedToolsOnly(&system_prompt);
        let params = session_params(&model, kind);
        let tool_session_kind = tool_session_kind(kind);

        let (session_id, channel) = router
            .create_session(params, session_permissions(kind))
            .await?;
        debug!("Passed-tools-only session created: {}", session_id);

        Ok(Self {
            router,
            session_id,
            channel: Mutex::new(channel),
            model,
            system_prompt: Some(system_prompt),
            tool_session: Mutex::new(None),
            tool_session_kind,
            stream_observer: None,
        })
    }

    /// Returns the Copilot session ID.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Sends a prompt and waits for the complete response.
    ///
    /// If a stream observer was injected at construction time, each chunk
    /// is forwarded to it for real-time display.
    pub async fn ask(&self, content: &str) -> Result<String> {
        let observer = self.stream_observer.clone();
        self.ask_streaming(content, move |chunk| {
            if let Some(ref obs) = observer {
                obs(chunk);
            }
        })
        .await
    }

    /// Sends a prompt and streams the response, calling `on_chunk` for each piece.
    pub async fn ask_streaming<F>(&self, content: &str, on_chunk: F) -> Result<String>
    where
        F: FnMut(&str),
    {
        debug!("Sending to session {}: {}", self.session_id, content);

        let params = SendParams {
            session_id: self.session_id.clone(),
            prompt: content.to_string(),
        };

        let request = JsonRpcRequest::new("session.send", Some(serde_json::to_value(&params)?));

        let response = self.router.request(&request).await?;

        if let Some(error) = response.error {
            return Err(CopilotError::RpcError {
                code: error.code,
                message: error.message,
            });
        }

        debug!("session.send response: {:?}", response.result);

        let mut channel = self.channel.lock().await;
        let content = channel.read_streaming(on_chunk).await?;

        Ok(content)
    }

    /// Sends a prompt with cancellation support
    pub async fn ask_with_cancellation(
        &self,
        content: &str,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Result<String> {
        self.ask_streaming_with_cancellation(content, |_| {}, cancellation)
            .await
    }

    /// Sends a prompt and streams the response with cancellation support
    pub async fn ask_streaming_with_cancellation<F>(
        &self,
        content: &str,
        on_chunk: F,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        if cancellation.is_cancelled() {
            return Err(CopilotError::Cancelled);
        }

        debug!("Sending to session {}: {}", self.session_id, content);

        let params = SendParams {
            session_id: self.session_id.clone(),
            prompt: content.to_string(),
        };

        let request = JsonRpcRequest::new("session.send", Some(serde_json::to_value(&params)?));

        let response = self.router.request(&request).await?;

        if let Some(error) = response.error {
            return Err(CopilotError::RpcError {
                code: error.code,
                message: error.message,
            });
        }

        debug!("session.send response: {:?}", response.result);

        let mut channel = self.channel.lock().await;
        let content = channel
            .read_streaming_with_cancellation(on_chunk, cancellation)
            .await?;

        Ok(content)
    }

    /// Create a tool-enabled session and send the initial prompt.
    ///
    /// Called by the [`LlmSession::send_with_tools`] implementation.
    /// This creates a **new** Copilot session with tool definitions attached,
    /// sends the prompt, and reads the streaming response. If the LLM
    /// returns a `tool.call`, the tool session is stashed in
    /// [`ToolSessionState`] so that [`send_tool_results`](LlmSession::send_tool_results)
    /// can continue the conversation on the same session.
    ///
    /// # Native Tool Use flow
    ///
    /// ```text
    /// send_with_tools(prompt, tools)
    ///   └─ create_tool_session_and_send()
    ///        ├─ router.create_session(params_with_tools)
    ///        ├─ router.request(session.send)
    ///        └─ tool_channel.read_streaming_for_tools()
    ///             ├─ Idle → return text response
    ///             └─ ToolCall → stash channel + return ToolUse response
    /// ```
    async fn create_tool_session_and_send(
        &self,
        content: &str,
        tools: &[serde_json::Value],
    ) -> std::result::Result<LlmResponse, GatewayError> {
        let copilot_tools: Vec<CopilotToolDefinition> = tools
            .iter()
            .filter_map(CopilotToolDefinition::from_api_tool)
            .collect();

        debug!(
            "Tool conversion: {}/{} tools converted ({})",
            copilot_tools.len(),
            tools.len(),
            copilot_tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );

        for tool in &copilot_tools {
            let size = serde_json::to_string(tool).map(|s| s.len()).unwrap_or(0);
            debug!("Tool definition '{}': {} bytes", tool.name, size);
        }

        if copilot_tools.is_empty() {
            warn!("No valid tools converted, falling back to text-only session");
            let text = self
                .ask(content)
                .await
                .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;
            return Ok(LlmResponse::from_text(text));
        }

        // Create a new session with tools
        let permissions = tool_session_permissions(self.tool_session_kind, &copilot_tools);
        let params = tool_session_params(
            &self.model,
            self.system_prompt.as_deref(),
            copilot_tools,
            self.stream_observer.is_some(),
            self.tool_session_kind,
        );

        let payload_size = serde_json::to_string(&params).map(|s| s.len()).unwrap_or(0);
        debug!("session.create payload: {} bytes", payload_size);

        let (tool_session_id, mut tool_channel) = self
            .router
            .create_session(params, permissions)
            .await
            .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;

        debug!("Tool session created: {}", tool_session_id);

        // Send the prompt
        debug!(
            "Tool session prompt (first ~500 chars): {}",
            truncate_str(content, 500)
        );
        let send_params = SendParams {
            session_id: tool_session_id.clone(),
            prompt: content.to_string(),
        };

        let send_request = JsonRpcRequest::new(
            "session.send",
            Some(
                serde_json::to_value(&send_params)
                    .map_err(|e| GatewayError::RequestFailed(e.to_string()))?,
            ),
        );

        let response = self
            .router
            .request(&send_request)
            .await
            .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;

        if let Some(error) = response.error {
            return Err(GatewayError::RequestFailed(format!(
                "RPC error ({}): {}",
                error.code, error.message
            )));
        }

        // Read streaming and build response — forward chunks to observer if present
        let observer = self.stream_observer.clone();
        let outcome = tool_channel
            .read_streaming_for_tools(move |chunk| {
                if let Some(ref obs) = observer {
                    obs(chunk);
                }
            })
            .await
            .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;

        self.build_response_from_outcome(outcome, tool_session_id, tool_channel)
            .await
    }

    /// Build an [`LlmResponse`] from a streaming outcome, stashing tool session
    /// state when a tool call is received.
    ///
    /// Maps [`StreamingOutcome::Idle`] to a text response with
    /// [`StopReason::EndTurn`], and [`StreamingOutcome::ToolCall`] to a
    /// [`ContentBlock::ToolUse`] response with [`StopReason::ToolUse`] while
    /// saving the channel for the next [`send_tool_results`](LlmSession::send_tool_results).
    async fn build_response_from_outcome(
        &self,
        outcome: StreamingOutcome,
        tool_session_id: String,
        tool_channel: SessionChannel,
    ) -> std::result::Result<LlmResponse, GatewayError> {
        match outcome {
            StreamingOutcome::Idle(text) => {
                debug!("Tool session idle, text response received");
                // Channel drops here — session deregistered automatically
                Ok(LlmResponse {
                    content: vec![ContentBlock::Text(text)],
                    stop_reason: Some(StopReason::EndTurn),
                    model: Some(self.model.to_string()),
                })
            }
            StreamingOutcome::ToolCall {
                text_so_far,
                request_id,
                params,
            } => {
                debug!(
                    "Tool call received: {} (request_id={})",
                    params.tool_name, request_id
                );

                // Stash the tool session state (including channel) for
                // send_tool_results() to use later
                {
                    let mut tool_session = self.tool_session.lock().await;
                    *tool_session = Some(ToolSessionState {
                        session_id: tool_session_id,
                        channel: tool_channel,
                        pending_tool_call: Some(PendingToolCall::Legacy { request_id }),
                    });
                }

                Ok(build_tool_use_response(
                    text_so_far,
                    params.tool_call_id,
                    params.tool_name,
                    params.arguments,
                    self.model.to_string(),
                ))
            }
            StreamingOutcome::ExternalToolCall {
                text_so_far,
                request_id,
                session_id,
                tool_call_id,
                tool_name,
                arguments,
            } => {
                debug!(
                    "External tool call received: {} (request_id={})",
                    tool_name, request_id
                );

                {
                    let mut tool_session = self.tool_session.lock().await;
                    *tool_session = Some(ToolSessionState {
                        session_id: tool_session_id,
                        channel: tool_channel,
                        pending_tool_call: Some(PendingToolCall::External {
                            session_id,
                            request_id,
                        }),
                    });
                }

                Ok(build_tool_use_response(
                    text_so_far,
                    tool_call_id,
                    tool_name,
                    arguments,
                    self.model.to_string(),
                ))
            }
        }
    }
}

/// Assemble an [`LlmResponse`] that carries any pre-tool-call text followed
/// by a [`ContentBlock::ToolUse`] block.
///
/// Shared between the legacy `tool.call` path and the CLI 1.0.25+
/// `external_tool.requested` path, which only differ in how the reply is
/// sent back (see [`PendingToolCall`]).
fn build_tool_use_response(
    text_so_far: String,
    tool_call_id: String,
    tool_name: String,
    arguments: serde_json::Value,
    model: String,
) -> LlmResponse {
    let mut content = Vec::new();
    if !text_so_far.is_empty() {
        content.push(ContentBlock::Text(text_so_far));
    }
    let input = if let Some(obj) = arguments.as_object() {
        obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    } else {
        std::collections::HashMap::new()
    };
    content.push(ContentBlock::ToolUse {
        id: tool_call_id,
        name: tool_name,
        input,
    });
    LlmResponse {
        content,
        stop_reason: Some(StopReason::ToolUse),
        model: Some(model),
    }
}

/// Map a batch of tool-execution results into the single `Result<String, String>`
/// that `session.tools.handlePendingToolCall` expects for CLI 1.0.25+ external
/// tools. Only the first message is considered because a single
/// `external_tool.requested` event corresponds to exactly one tool call.
///
/// - rejected → `Err("Tool rejected: ...")` so the LLM sees a distinct message
/// - error    → `Err(output)`
/// - success  → `Ok(output)`
/// - empty    → `Ok("")` (keeps the turn alive rather than stalling the LLM)
fn tool_results_to_external_outcome(
    results: &[ToolResultMessage],
) -> std::result::Result<String, String> {
    match results.first() {
        Some(r) if r.is_rejected => Err(format!("Tool rejected: {}", r.output)),
        Some(r) if r.is_error => Err(r.output.clone()),
        Some(r) => Ok(r.output.clone()),
        None => Ok(String::new()),
    }
}

#[async_trait]
impl LlmSession for CopilotSession {
    fn model(&self) -> &Model {
        &self.model
    }

    async fn send(&self, content: &str) -> std::result::Result<String, GatewayError> {
        self.ask(content)
            .await
            .map_err(|e| GatewayError::RequestFailed(e.to_string()))
    }

    // send_streaming: uses default impl (delegates to send())

    async fn send_with_tools(
        &self,
        content: &str,
        tools: &[serde_json::Value],
    ) -> std::result::Result<LlmResponse, GatewayError> {
        self.create_tool_session_and_send(content, tools).await
    }

    async fn send_tool_results(
        &self,
        results: &[ToolResultMessage],
    ) -> std::result::Result<LlmResponse, GatewayError> {
        // Get the pending tool call state
        let mut tool_session_guard = self.tool_session.lock().await;
        let state = tool_session_guard.as_mut().ok_or_else(|| {
            GatewayError::RequestFailed(
                "No tool session active — call send_with_tools() first".to_string(),
            )
        })?;

        let pending = state.pending_tool_call.take().ok_or_else(|| {
            GatewayError::RequestFailed("No pending tool call to respond to".to_string())
        })?;

        let first = results.first();
        let first_tool_name = first.map(|r| r.tool_name.as_str()).unwrap_or("unknown");
        let first_output_bytes = first.map(|r| r.output.len()).unwrap_or(0);

        // Dispatch by pending variant: legacy `tool.call` goes back as a
        // JSON-RPC response, while CLI 1.0.25+ `external_tool.requested`
        // needs `session.tools.handlePendingToolCall` with the UUID.
        match pending {
            PendingToolCall::Legacy { request_id } => {
                let tool_result = match first {
                    Some(r) if r.is_rejected => ToolCallResult::rejected(&r.output),
                    Some(r) if r.is_error => ToolCallResult::error(&r.output),
                    Some(r) => ToolCallResult::success(&r.output),
                    None => ToolCallResult::success(""),
                };
                let result_type = tool_result.result_type.clone();
                let response = JsonRpcResponseOut::new(request_id, tool_result.into_rpc_value());
                let response_json = serde_json::to_string(&response).unwrap_or_default();

                self.router
                    .send_response(&response)
                    .await
                    .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;

                debug!(
                    "Tool result sent for request_id={}: tool={}, type={}, output_bytes={}",
                    request_id, first_tool_name, result_type, first_output_bytes,
                );
                trace!(
                    "Tool result payload for request_id={}: {}",
                    request_id,
                    truncate_str(&response_json, 2048),
                );
            }
            PendingToolCall::External {
                session_id,
                request_id,
            } => {
                let outcome = tool_results_to_external_outcome(results);

                self.router
                    .respond_to_external_tool(&session_id, &request_id, outcome)
                    .await
                    .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;

                debug!(
                    "External tool result sent for request_id={}: tool={}, output_bytes={}",
                    request_id, first_tool_name, first_output_bytes,
                );
            }
        }

        // Read the next streaming response — forward chunks to observer if present
        let observer = self.stream_observer.clone();
        let outcome = state
            .channel
            .read_streaming_for_tools(move |chunk| {
                if let Some(ref obs) = observer {
                    obs(chunk);
                }
            })
            .await
            .map_err(|e| GatewayError::RequestFailed(e.to_string()))?;

        match outcome {
            StreamingOutcome::Idle(text) => {
                debug!("Tool session idle, text response received");
                Ok(LlmResponse {
                    content: vec![ContentBlock::Text(text)],
                    stop_reason: Some(StopReason::EndTurn),
                    model: Some(self.model.to_string()),
                })
            }
            StreamingOutcome::ToolCall {
                text_so_far,
                request_id: new_request_id,
                params,
            } => {
                debug!(
                    "Tool call received: {} (request_id={})",
                    params.tool_name, new_request_id
                );
                state.pending_tool_call = Some(PendingToolCall::Legacy {
                    request_id: new_request_id,
                });
                Ok(build_tool_use_response(
                    text_so_far,
                    params.tool_call_id,
                    params.tool_name,
                    params.arguments,
                    self.model.to_string(),
                ))
            }
            StreamingOutcome::ExternalToolCall {
                text_so_far,
                request_id: new_request_id,
                session_id: new_session_id,
                tool_call_id,
                tool_name,
                arguments,
            } => {
                debug!(
                    "External tool call received: {} (request_id={})",
                    tool_name, new_request_id
                );
                state.pending_tool_call = Some(PendingToolCall::External {
                    session_id: new_session_id,
                    request_id: new_request_id,
                });
                Ok(build_tool_use_response(
                    text_so_far,
                    tool_call_id,
                    tool_name,
                    arguments,
                    self.model.to_string(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copilot::router::permission_setup_request;

    fn msg(output: &str, is_error: bool, is_rejected: bool) -> ToolResultMessage {
        ToolResultMessage {
            tool_use_id: "call_x".to_string(),
            tool_name: "create_plan".to_string(),
            output: output.to_string(),
            is_error,
            is_rejected,
        }
    }

    #[test]
    fn text_only_session_replaces_default_system_prompt() {
        // #349: the CLI's default system prompt encourages tool use and carries
        // the user's custom instructions; a session without tools must not
        // inherit it.
        let params = session_params(
            &Model::ClaudeSonnet55,
            SessionKind::TextOnly("review prompt"),
        );

        let json = serde_json::to_value(&params).unwrap();
        assert_eq!(json["model"], "claude-sonnet-5.5");
        assert_eq!(json["systemMessage"]["mode"], "replace");
        assert_eq!(json["systemMessage"]["content"], "review prompt");
        assert_eq!(json["availableTools"], serde_json::json!([]));
        assert!(json.get("tools").is_none());
    }

    #[test]
    fn streaming_session_keeps_appending_to_default_system_prompt() {
        // Streaming sessions may receive tools through send_with_tools()
        // (create_plan in Ensemble Planning), so they keep the default prompt.
        let params = session_params(
            &Model::ClaudeSonnet55,
            SessionKind::Streaming(Some("planning prompt")),
        );

        let json = serde_json::to_value(&params).unwrap();
        assert_eq!(json["systemMessage"]["mode"], "append");
        assert_eq!(json["availableTools"], serde_json::json!([]));
    }

    #[test]
    fn built_in_tools_session_appends_and_keeps_cli_tools() {
        let params = session_params(
            &Model::ClaudeSonnet55,
            SessionKind::BuiltInTools(Some("agent prompt")),
        );

        let json = serde_json::to_value(&params).unwrap();
        assert_eq!(json["systemMessage"]["mode"], "append");
        assert!(json.get("availableTools").is_none());
    }

    /// The top-level keys of the `session.create` JSON, sorted.
    fn top_level_keys(params: &CreateSessionParams) -> Vec<String> {
        let json = serde_json::to_value(params).unwrap();
        let mut keys: Vec<String> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn streaming_session_asks_for_deltas_in_events() {
        // #366: the session read for an observer asks the CLI for
        // `assistant.message_delta` events, nested in `events`.
        let params = session_params(
            &Model::ClaudeSonnet55,
            SessionKind::Streaming(Some("planning prompt")),
        );

        let json = serde_json::to_value(&params).unwrap();
        assert_eq!(json["events"], serde_json::json!({ "streaming": true }));
        assert!(json.get("streaming").is_none());
        assert_eq!(json["availableTools"], serde_json::json!([]));
    }

    #[test]
    fn sessions_without_observer_keep_their_session_create_json() {
        // #366: a session without an observer does not ask for deltas, so its
        // `session.create` JSON has the same keys as before.
        let cases = [
            (
                SessionKind::BuiltInTools(Some("agent prompt")),
                vec!["model", "systemMessage", "systemPrompt"],
            ),
            (
                SessionKind::TextOnly("review prompt"),
                vec!["availableTools", "model", "systemMessage", "systemPrompt"],
            ),
        ];
        for (kind, expected) in cases {
            let params = session_params(&Model::ClaudeSonnet55, kind);
            assert_eq!(params.events, None, "{kind:?}");
            assert_eq!(top_level_keys(&params), expected, "{kind:?}");
        }
    }

    fn create_plan_tool() -> CopilotToolDefinition {
        CopilotToolDefinition {
            name: "create_plan".to_string(),
            description: "Create a plan".to_string(),
            parameters: serde_json::json!({ "type": "object" }),
            overrides_built_in_tool: false,
        }
    }

    #[test]
    fn tool_session_of_observed_session_asks_for_deltas() {
        // #366: the observer of a streaming session also receives the chunks
        // of the tool session that send_with_tools() creates.
        let params = tool_session_params(
            &Model::ClaudeSonnet55,
            Some("planning prompt"),
            vec![create_plan_tool()],
            true,
            tool_session_kind(SessionKind::Streaming(Some("planning prompt"))),
        );

        let json = serde_json::to_value(&params).unwrap();
        assert_eq!(json["events"], serde_json::json!({ "streaming": true }));
        assert!(json.get("streaming").is_none());
        assert_eq!(json["systemMessage"]["mode"], "append");
        assert_eq!(json["tools"][0]["name"], "create_plan");
        // Built-in tools stay available next to the passed tools.
        assert!(json.get("availableTools").is_none());
    }

    #[test]
    fn tool_session_without_observer_keeps_its_session_create_json() {
        let params = tool_session_params(
            &Model::ClaudeSonnet55,
            Some("agent prompt"),
            vec![create_plan_tool()],
            false,
            tool_session_kind(SessionKind::BuiltInTools(Some("agent prompt"))),
        );

        assert_eq!(params.events, None);
        assert_eq!(
            top_level_keys(&params),
            vec!["model", "systemMessage", "systemPrompt", "tools"]
        );

        let without_prompt = tool_session_params(
            &Model::ClaudeSonnet55,
            None,
            vec![create_plan_tool()],
            false,
            tool_session_kind(SessionKind::BuiltInTools(None)),
        );
        assert_eq!(top_level_keys(&without_prompt), vec!["model", "tools"]);
    }

    #[test]
    fn session_without_system_prompt_omits_system_message() {
        // Only the kinds that may omit the system prompt are covered here:
        // SessionKind::TextOnly requires one, so a text-only session always
        // sends a "replace" systemMessage (#349).
        for kind in [
            SessionKind::BuiltInTools(None),
            SessionKind::Streaming(None),
        ] {
            let params = session_params(&Model::ClaudeSonnet55, kind);

            let json = serde_json::to_value(&params).unwrap();
            assert!(json.get("systemMessage").is_none(), "{kind:?}");
            assert!(json.get("systemPrompt").is_none(), "{kind:?}");
        }
    }

    #[test]
    fn external_outcome_success() {
        let results = vec![msg("plan saved", false, false)];
        assert_eq!(
            tool_results_to_external_outcome(&results),
            Ok("plan saved".to_string())
        );
    }

    #[test]
    fn external_outcome_error_maps_to_err() {
        let results = vec![msg("boom", true, false)];
        assert_eq!(
            tool_results_to_external_outcome(&results),
            Err("boom".to_string())
        );
    }

    #[test]
    fn external_outcome_rejected_is_prefixed() {
        let results = vec![msg("user said no", false, true)];
        // Rejection deserves a distinct prefix so the LLM can distinguish
        // "I declined" from "the tool crashed".
        assert_eq!(
            tool_results_to_external_outcome(&results),
            Err("Tool rejected: user said no".to_string())
        );
    }

    #[test]
    fn external_outcome_empty_is_ok_empty() {
        // An empty results slice shouldn't stall the turn — send Ok("") to
        // let the LLM continue reasoning with a blank tool response.
        let results: Vec<ToolResultMessage> = vec![];
        assert_eq!(
            tool_results_to_external_outcome(&results),
            Ok(String::new())
        );
    }

    #[test]
    fn external_outcome_rejected_beats_error() {
        // Guard the precedence: if both flags somehow got set, rejected wins
        // because it carries more user-intent than a generic error.
        let results = vec![msg("weird", true, true)];
        assert_eq!(
            tool_results_to_external_outcome(&results),
            Err("Tool rejected: weird".to_string())
        );
    }

    fn passed_tool(name: &str) -> CopilotToolDefinition {
        CopilotToolDefinition {
            name: name.to_string(),
            description: format!("{name} tool"),
            parameters: serde_json::json!({ "type": "object" }),
            overrides_built_in_tool: true,
        }
    }

    #[test]
    fn passed_tools_only_session_keeps_its_session_create_json() {
        // #388: the session itself (used by send()) has no tools, like a
        // text-only session.
        let params = session_params(
            &Model::ClaudeSonnet55,
            SessionKind::PassedToolsOnly("review prompt"),
        );

        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            serde_json::json!({
                "model": "claude-sonnet-5.5",
                "systemPrompt": "review prompt",
                "systemMessage": { "mode": "replace", "content": "review prompt" },
                "availableTools": [],
            })
        );
    }

    #[test]
    fn passed_tools_only_tool_session_keeps_its_session_create_json() {
        // #388: the tool session lists the passed tools in availableTools,
        // which leaves out the CLI's built-in and MCP tools, and replaces the
        // default system prompt. #395: each entry is `custom:<name>`, which
        // the SDK bundled with Copilot CLI 1.0.122 documents as matching a
        // tool passed in `tools` or registered by a custom agent, and not a
        // built-in or MCP tool of the same name.
        let kind = tool_session_kind(SessionKind::PassedToolsOnly("review prompt"));
        let params = tool_session_params(
            &Model::ClaudeSonnet55,
            Some("review prompt"),
            vec![passed_tool("read_file"), passed_tool("grep_search")],
            false,
            kind,
        );

        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            serde_json::json!({
                "model": "claude-sonnet-5.5",
                "systemPrompt": "review prompt",
                "systemMessage": { "mode": "replace", "content": "review prompt" },
                "tools": [
                    {
                        "name": "read_file",
                        "description": "read_file tool",
                        "parameters": { "type": "object" },
                        "overridesBuiltInTool": true,
                    },
                    {
                        "name": "grep_search",
                        "description": "grep_search tool",
                        "parameters": { "type": "object" },
                        "overridesBuiltInTool": true,
                    },
                ],
                "availableTools": ["custom:read_file", "custom:grep_search"],
            })
        );
    }

    #[test]
    fn only_passed_tools_only_sessions_send_set_required() {
        // #388: both sessions of the passed-tools-only kind send setRequired
        // and not setApproveAll; the three other kinds, and their tool
        // sessions, send setApproveAll and not setRequired.
        let tools = [passed_tool("read_file"), passed_tool("grep_search")];
        let method =
            |permissions: &SessionPermissions| permission_setup_request("s", permissions).method;

        for kind in [
            SessionKind::BuiltInTools(Some("prompt")),
            SessionKind::Streaming(Some("prompt")),
            SessionKind::TextOnly("prompt"),
        ] {
            let session = session_permissions(kind);
            let tool_session = tool_session_permissions(tool_session_kind(kind), &tools);
            assert_eq!(session, SessionPermissions::ApproveAll, "{kind:?}");
            assert_eq!(tool_session, SessionPermissions::ApproveAll, "{kind:?}");
            assert_eq!(method(&session), "session.permissions.setApproveAll");
            assert_eq!(method(&tool_session), "session.permissions.setApproveAll");
        }

        let kind = SessionKind::PassedToolsOnly("prompt");
        let session = session_permissions(kind);
        let tool_session = tool_session_permissions(tool_session_kind(kind), &tools);
        assert_eq!(
            session,
            SessionPermissions::PassedToolsOnly {
                allowed_tools: vec![]
            }
        );
        // #395: the allowed names stay bare while availableTools uses
        // `custom:<name>`: a permission request names the passed tool
        // without the prefix.
        assert_eq!(
            tool_session,
            SessionPermissions::PassedToolsOnly {
                allowed_tools: vec!["read_file".to_string(), "grep_search".to_string()]
            }
        );
        for permissions in [&session, &tool_session] {
            let request = permission_setup_request("s", permissions);
            assert_eq!(request.method, "session.permissions.setRequired");
            // No providerId: a direct host requirement.
            assert_eq!(
                request.params,
                Some(serde_json::json!({ "sessionId": "s", "required": true }))
            );
        }
    }
}
