//! Transport demultiplexer — message routing for concurrent Copilot CLI sessions.
//!
//! The Copilot CLI communicates over a **single TCP connection** using JSON-RPC 2.0,
//! but several features require **multiple sessions running concurrently**:
//!
//! | Feature | Concurrent sessions |
//! |---------|-------------------|
//! | **Solo mode** | 1 (+ 1 tool session if using Native Tool Use) |
//! | **Solo + `/discuss`** | Up to 7 (initial × 3 + review × 3 + synthesis) |
//! | **Ensemble Planning** | N² peak (N plan-generation + N×(N−1) voting) |
//! | **Agent + Tool Use** | 2 per model (main + tool-enabled session) |
//!
//! [`MessageRouter`] solves this by running a single background reader task that
//! owns the TCP read-half exclusively — no `Mutex` contention — and routes
//! incoming messages to the correct [`SessionChannel`] by `session_id`.
//!
//! See [docs/reference/transport.md](../../../../docs/reference/transport.md) for
//! the full design rationale and concurrency patterns.

use crate::copilot::error::{CopilotError, Result};
use crate::copilot::protocol::{
    CreateSessionParams, CreateSessionResult, ExternalToolResult, HandlePendingToolCallParams,
    HandlePermissionRequestParams, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    JsonRpcResponseOut, PermissionResult, ToolCallParams, ToolCallResult,
};
use crate::copilot::transport::{MessageKind, StreamingOutcome, classify_message};
use quorum_application::ports::conversation_logger::{
    ConversationEvent, ConversationLogger, NoConversationLogger,
};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

/// Timeout for `session.create` — waiting for the JSON-RPC response
/// (which carries `result.sessionId`).
///
/// The Copilot CLI typically replies within ~1.5s. This cap protects
/// against pathological hangs without punishing slow first-boots. We do
/// **not** wait for the `session.start` notification — session_id comes
/// back in the response envelope directly, so there is nothing to
/// correlate against the notification.
const SESSION_CREATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Decide how to respond to a `permission.requested` event from Copilot CLI.
///
/// The CLI side hands us the `kind` of the requested action (from the
/// `permissionRequest.kind` field of the event) and blocks the tool loop
/// until we reply via `session.permissions.handlePendingPermissionRequest`.
///
/// This router-level policy runs **before** any higher-level HiL or Lua
/// hook, so it should be conservative but non-blocking: pick an
/// `approved` / `denied-*` variant synchronously from the event kind alone.
fn decide_permission_result(kind: &str) -> PermissionResult {
    match kind {
        // Read-only actions — no side effects, safe to auto-approve.
        "read" | "url" => PermissionResult::Approved,

        // `shell` is needed by ensemble planning to run git/grep/ls for
        // context gathering, and the Copilot CLI's internal skills are
        // forwarded as `custom-tool` permission requests. Approved here
        // until per-command HiL wiring lands.
        "shell" | "custom-tool" => PermissionResult::Approved,

        // Mutating side effects on the user's environment / external
        // systems. Deny with feedback so the LLM knows to take another
        // path instead of retrying the same action.
        "write" | "mcp" => PermissionResult::DeniedInteractivelyByUser {
            feedback: Some(format!(
                "Permission kind '{kind}' is blocked at the router level. \
                 Use read-only tools (read_file, grep_search, glob_search) \
                 or surface the change to the user for manual application."
            )),
        },

        // Unknown future kinds — deny conservatively so a new CLI version
        // can't surprise us with unreviewed side-effecting actions.
        _ => PermissionResult::DeniedInteractivelyByUser {
            feedback: Some(format!(
                "Unknown permission kind '{kind}' was denied by the default \
                 router policy. This kind is not recognised by the current \
                 quorum version."
            )),
        },
    }
}

/// Decide a `permission.requested` event of a session that may use only the
/// tools passed to it ([`SessionPermissions::PassedToolsOnly`], #388).
///
/// Approves only a `custom-tool` request whose tool name is one of
/// `passed_tools`. Every other request is denied: the other kinds (`read`,
/// `url`, `shell`, `write`, `mcp` and unknown ones), and a `custom-tool`
/// request without a tool name or for a tool that was not passed.
fn decide_passed_tools_permission(
    kind: &str,
    tool_name: Option<&str>,
    passed_tools: &[String],
) -> PermissionResult {
    match (kind, tool_name) {
        ("custom-tool", Some(name)) if passed_tools.iter().any(|t| t == name) => {
            PermissionResult::Approved
        }
        _ => PermissionResult::DeniedInteractivelyByUser {
            feedback: Some(format!(
                "Permission kind '{kind}' (tool '{}') is blocked: this session \
                 may use only the tools passed to it.",
                tool_name.unwrap_or("unknown")
            )),
        },
    }
}

/// Decide a `permission.requested` event of a session: with the session's
/// passed tools when it was created with [`SessionPermissions::PassedToolsOnly`]
/// ([`decide_passed_tools_permission`]), and with the default policy
/// ([`decide_permission_result`]) otherwise.
fn decide_session_permission(
    kind: &str,
    tool_name: Option<&str>,
    passed_tools: Option<&[String]>,
) -> PermissionResult {
    match passed_tools {
        Some(allowed) => decide_passed_tools_permission(kind, tool_name, allowed),
        None => decide_permission_result(kind),
    }
}

/// How [`MessageRouter::create_session`] sets up the permission handling of a
/// new session, right after `session.create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPermissions {
    /// Send `session.permissions.setApproveAll` with `enabled: true`, and go
    /// on even if it fails. A `permission.requested` event that still arrives
    /// is answered by [`decide_permission_result`].
    ApproveAll,
    /// Send `session.permissions.setRequired` with `required: true` instead
    /// of `setApproveAll`, so that the CLI turns every permission prompt into
    /// a `permission.requested` event, and approve only the `custom-tool`
    /// requests for `allowed_tools` ([`decide_passed_tools_permission`]).
    /// Session creation fails when `setRequired` fails: without it, the CLI
    /// denies every passed tool without asking (#388).
    PassedToolsOnly {
        /// Names of the tools whose `custom-tool` requests are approved.
        allowed_tools: Vec<String>,
    },
}

/// The request that sets up a new session's permission handling, sent right
/// after `session.create`: `setApproveAll` for [`SessionPermissions::ApproveAll`]
/// and `setRequired` (without `providerId`) for
/// [`SessionPermissions::PassedToolsOnly`]. Exactly one of the two is sent.
pub(crate) fn permission_setup_request(
    session_id: &str,
    permissions: &SessionPermissions,
) -> JsonRpcRequest {
    match permissions {
        SessionPermissions::ApproveAll => JsonRpcRequest::new(
            "session.permissions.setApproveAll",
            Some(serde_json::json!({
                "sessionId": session_id,
                "enabled": true,
            })),
        ),
        SessionPermissions::PassedToolsOnly { .. } => JsonRpcRequest::new(
            "session.permissions.setRequired",
            Some(serde_json::json!({
                "sessionId": session_id,
                "required": true,
            })),
        ),
    }
}

/// Check the outcome of `session.permissions.setRequired`: `None` when it
/// timed out.
///
/// Every failure is an error: an error response, a result whose `success` is
/// not `true`, a failed request and a timeout. Unlike `setApproveAll`, a
/// failure is not tolerated, because the CLI would then deny every passed
/// tool and a review would go on without being able to read anything (#388).
fn check_set_required_outcome(
    session_id: &str,
    outcome: Option<Result<JsonRpcResponse>>,
) -> Result<()> {
    let response = match outcome {
        None => {
            return Err(CopilotError::Timeout(format!(
                "session.permissions.setRequired timed out ({session_id})"
            )));
        }
        Some(Err(e)) => return Err(e),
        Some(Ok(response)) => response,
    };
    if let Some(err) = response.error {
        return Err(CopilotError::RpcError {
            code: err.code,
            message: format!(
                "session.permissions.setRequired failed ({session_id}): {}",
                err.message
            ),
        });
    }
    let success = response
        .result
        .as_ref()
        .and_then(|r| r.get("success"))
        .and_then(|v| v.as_bool());
    if success != Some(true) {
        return Err(CopilotError::UnexpectedResponse(format!(
            "session.permissions.setRequired did not succeed ({session_id}): {:?}",
            response.result
        )));
    }
    Ok(())
}

/// Allowed tool names of every session created with
/// [`SessionPermissions::PassedToolsOnly`], keyed by session id. The reader
/// loop looks a session up here to pick the policy for its
/// `permission.requested` events.
///
/// A row is never removed: when the session's channel is dropped (or its
/// `setRequired` failed), [`clear_passed_tools`] empties the list instead.
/// The adapter sends no RPC that ends the session on the CLI side, so the
/// session lives on there with `required: true` and may still send
/// permission requests; an empty list denies them all, whereas a missing
/// row would fall back to the broad default policy. Rows stay, with empty
/// lists, until the process ends.
type PermissionPolicies = Arc<std::sync::RwLock<HashMap<String, Vec<String>>>>;

/// Register the tools a session may use ([`SessionPermissions::PassedToolsOnly`]).
fn register_passed_tools(policies: &PermissionPolicies, session_id: &str, tools: Vec<String>) {
    policies
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_string(), tools);
}

/// Empty the tool list of a registered session, keeping its row so that its
/// later permission requests are all denied. A session that was never
/// registered gets no row.
fn clear_passed_tools(policies: &PermissionPolicies, session_id: &str) {
    if let Some(tools) = policies
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(session_id)
    {
        tools.clear();
    }
}

/// The tools a session may use, or `None` for a session that was never
/// registered (it keeps the default policy).
fn lookup_passed_tools(policies: &PermissionPolicies, session_id: &str) -> Option<Vec<String>> {
    policies
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned()
}

/// Routing table: session id -> sender of that session's channel.
type RouteTable = std::sync::RwLock<HashMap<String, mpsc::UnboundedSender<RoutedMessage>>>;

/// In-flight `session.create` calls: request id -> route sender that the
/// reader loop moves into the [`RouteTable`] when the response arrives.
type PendingCreationTable = std::sync::RwLock<HashMap<u64, mpsc::UnboundedSender<RoutedMessage>>>;

/// Remove a session's route and empty its passed-tools list.
///
/// The one cleanup of a session's rows, shared by
/// [`MessageRouter::deregister_session`] and [`SessionRowsGuard`].
fn remove_session_rows(routes: &RouteTable, policies: &PermissionPolicies, session_id: &str) {
    let mut routes = routes.write().unwrap_or_else(|e| e.into_inner());
    if routes.remove(session_id).is_some() {
        debug!("Router: deregistered session {}", session_id);
    }
    clear_passed_tools(policies, session_id);
}

/// Drop guard that cleans up a new session's rows when
/// [`MessageRouter::create_session`] stops before it hands the session to a
/// [`SessionChannel`] (#390).
///
/// `create_session` places it as soon as it learns the session id, before it
/// sends the permission setup request (`setRequired` or `setApproveAll`).
/// If the future is dropped while that request is in flight (a vote task
/// aborted by `JoinSet::abort_all`, for example), or the setup fails, the
/// guard does what [`MessageRouter::deregister_session`] does: it removes
/// the session's route and empties its passed-tools list.
///
/// `create_session` disarms it after building the [`SessionChannel`] and
/// before returning it; from then on the channel's `Drop` cleans up. The
/// order (build, disarm, return) leaves no moment in which neither owns the
/// cleanup.
///
/// **Gap not covered:** the reader loop registers the route when it
/// processes the `session.create` response, before `create_session` receives
/// that response. If the future is dropped in between, `create_session` does
/// not yet know the session id, so no guard exists. What stays is the
/// session's route, whose receiver is gone: events for the session are
/// dropped, and a `tool.call` for it is sent into the closed channel instead
/// of being rejected. No passed-tools row exists yet. The route stays until
/// the reader loop ends.
struct SessionRowsGuard<'a> {
    routes: &'a RouteTable,
    policies: &'a PermissionPolicies,
    session_id: &'a str,
    armed: bool,
}

impl<'a> SessionRowsGuard<'a> {
    fn new(routes: &'a RouteTable, policies: &'a PermissionPolicies, session_id: &'a str) -> Self {
        Self {
            routes,
            policies,
            session_id,
            armed: true,
        }
    }

    /// Stop the guard from cleaning up. Call only after the
    /// [`SessionChannel`] that takes over the cleanup has been built.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for SessionRowsGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            remove_session_rows(self.routes, self.policies, self.session_id);
        }
    }
}

/// Drop guard that removes a `session.create` call's row from the
/// [`PendingCreationTable`] when [`MessageRouter::create_session`] stops
/// before it receives the response (#390).
///
/// Without it, a future dropped while waiting for the response would leave
/// the row behind, and the reader loop would later move the row's sender
/// into the route table: a route with no receiver.
///
/// The removal does nothing when the row is already gone. The reader loop
/// removes the row when the response arrives, before it delivers the
/// response, so once `create_session` holds the response, dropping this
/// guard is a no-op. The guard only helps when the dropped side removes the
/// row before the reader loop takes it; see [`SessionRowsGuard`] for the gap
/// after that.
struct PendingCreationGuard<'a> {
    pending: &'a PendingCreationTable,
    request_id: u64,
}

impl Drop for PendingCreationGuard<'_> {
    fn drop(&mut self) {
        self.pending
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.request_id);
    }
}

/// A message routed to a specific session's channel.
///
/// The background reader task classifies every incoming JSON-RPC message
/// (via [`classify_message`]) and wraps session-relevant ones in this enum
/// before sending them through the per-session `mpsc` channel.
#[derive(Debug)]
pub enum RoutedMessage {
    /// A `session.event` notification (delta, message, idle, etc.).
    ///
    /// Used by **all features** — every LLM response is delivered as session
    /// events followed by `session.idle`: the `assistant.message_delta`
    /// chunks of the text (only to a session created with
    /// `events.streaming`) and the whole `assistant.message` of each turn.
    SessionEvent {
        event_type: String,
        event: serde_json::Value,
    },
    /// An incoming `tool.call` request from the CLI.
    ///
    /// Used by **Native Tool Use** and the **Agent System** — the LLM decides
    /// to invoke a tool, and the CLI forwards the request to us for execution.
    ///
    /// **Legacy path** — CLI 1.0.25 now uses `external_tool.requested` events
    /// for user-defined tools (see [`ExternalToolCall`](Self::ExternalToolCall));
    /// this path is retained for built-in tools and backwards compatibility.
    ToolCall {
        request_id: u64,
        params: ToolCallParams,
    },
    /// An `external_tool.requested` session event from CLI 1.0.25+.
    ///
    /// User-defined tools (registered via `session.create`'s `tools` field)
    /// are invoked through this path instead of the legacy `tool.call` RPC.
    /// The `request_id` is a **UUID string** (not a JSON-RPC numeric id);
    /// the response must be sent via
    /// [`MessageRouter::respond_to_external_tool`].
    ExternalToolCall {
        /// UUID string — correlates the CLI's `external_tool.requested` with
        /// our `session.tools.handlePendingToolCall` reply.
        request_id: String,
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        arguments: serde_json::Value,
    },
}

/// Try to extract text content from a session event's data payload.
///
/// Handles multiple possible JSON structures that the Copilot CLI
/// may use for events like `assistant.turn_end`:
///
/// - `{ "data": { "content": "text" } }` — string content
/// - `{ "data": { "content": [{ "type": "text", "text": "..." }] } }` — content blocks array
/// - `{ "data": { "message": { "content": "text" } } }` — nested message
/// - `{ "data": { "text": "..." } }` — direct text field
fn extract_event_text(event: &serde_json::Value) -> Option<String> {
    let data = event.get("data")?;

    // Path 1: data.content as string
    if let Some(s) = data.get("content").and_then(|c| c.as_str())
        && !s.is_empty()
    {
        return Some(s.to_string());
    }

    // Path 2: data.content as array of content blocks
    if let Some(arr) = data.get("content").and_then(|c| c.as_array()) {
        let mut text = String::new();
        for block in arr {
            if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
        }
        if !text.is_empty() {
            return Some(text);
        }
    }

    // Path 3: data.message.content as string
    if let Some(s) = data
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        && !s.is_empty()
    {
        return Some(s.to_string());
    }

    // Path 4: data.text as string
    if let Some(s) = data.get("text").and_then(|t| t.as_str())
        && !s.is_empty()
    {
        return Some(s.to_string());
    }

    None
}

/// Names and fields of the session events that carry the assistant's text in
/// streamed chunks, as the Copilot CLI's `schemas/session-events.schema.json`
/// defines them (checked against Copilot CLI 1.0.122 — #366).
///
/// [`ResponseText::handle_event`] is the only reader of these names: when the
/// schema changes, change them here.
mod stream_event {
    /// A chunk of the assistant's message. The CLI sends it only to a session
    /// created with `events.streaming: true`.
    pub(super) const MESSAGE_DELTA: &str = "assistant.message_delta";
    /// A chunk of the model's reasoning, which is not part of the message.
    pub(super) const REASONING_DELTA: &str = "assistant.reasoning_delta";
    /// Sent before the first chunk of a message. Carries no text.
    pub(super) const MESSAGE_START: &str = "assistant.message_start";
    /// The cumulative byte count of a streamed response. Carries no text.
    pub(super) const STREAMING_DELTA: &str = "assistant.streaming_delta";
    /// The field of a delta's `data` that holds its text chunk.
    pub(super) const DELTA_CONTENT: &str = "deltaContent";
    /// The envelope field that only the events of a sub-agent carry.
    pub(super) const AGENT_ID: &str = "agentId";
}

/// The assistant's text of one response, which a read loop of
/// [`SessionChannel`] builds from the session events until `session.idle`.
///
/// The three read loops hand every session event to
/// [`handle_event`](Self::handle_event) first, so they take the text from the
/// same events in the same way.
///
/// The text of each turn comes from its `assistant.message_delta` chunks.
/// When no chunk arrived in the turn (a session created without
/// `events.streaming`, or a CLI that does not stream), it comes from the
/// whole `assistant.message`, or else from `assistant.turn_end`. A turn whose
/// chunks arrived ignores its whole message, and a turn whose text came from
/// its whole message ignores the text of its `assistant.turn_end`, so the
/// text is never doubled.
///
/// The text and turns of a sub-agent (events carrying `agentId`) are not part
/// of this session's response: they change neither the text nor the state of
/// the current turn.
#[derive(Debug)]
struct ResponseText {
    /// The prefix of the log lines, naming the read loop.
    label: &'static str,
    content: String,
    /// Bytes of the current turn's text that arrived as deltas.
    turn_delta_bytes: usize,
    /// Whether the current turn's text came from a whole message.
    turn_has_whole_message: bool,
}

impl ResponseText {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            content: String::new(),
            turn_delta_bytes: 0,
            turn_has_whole_message: false,
        }
    }

    /// Bytes of text collected so far.
    fn len(&self) -> usize {
        self.content.len()
    }

    fn into_content(self) -> String {
        self.content
    }

    /// Handle `event` if it carries the assistant's text or delimits a turn,
    /// passing each new piece of text to `on_chunk`.
    ///
    /// Returns `false` for any other event, which the read loop handles.
    fn handle_event(
        &mut self,
        event_type: &str,
        event: &serde_json::Value,
        on_chunk: &mut impl FnMut(&str),
    ) -> bool {
        match event_type {
            // The text and turns of a sub-agent are not part of this
            // session's response.
            stream_event::MESSAGE_DELTA
            | "assistant.message"
            | "assistant.message.completed"
            | "assistant.turn_start"
            | "assistant.turn_end"
                if event.get(stream_event::AGENT_ID).is_some() =>
            {
                trace!("{}: sub-agent {} ignored", self.label, event_type);
            }
            stream_event::MESSAGE_DELTA => self.on_message_delta(event, on_chunk),
            "assistant.message" | "assistant.message.completed" => {
                self.on_whole_message(event, on_chunk)
            }
            "assistant.turn_start" => {
                self.turn_delta_bytes = 0;
                self.turn_has_whole_message = false;
            }
            "assistant.turn_end" => self.on_turn_end(event, on_chunk),
            // Reasoning is not part of the message, and the other two carry no text.
            stream_event::REASONING_DELTA
            | stream_event::MESSAGE_START
            | stream_event::STREAMING_DELTA => {
                trace!("{}: {}", self.label, event_type);
            }
            _ => return false,
        }
        true
    }

    fn push(&mut self, text: &str, on_chunk: &mut impl FnMut(&str)) {
        on_chunk(text);
        self.content.push_str(text);
    }

    fn on_message_delta(&mut self, event: &serde_json::Value, on_chunk: &mut impl FnMut(&str)) {
        let chunk = event
            .get("data")
            .and_then(|data| data.get(stream_event::DELTA_CONTENT))
            .and_then(|content| content.as_str());
        match chunk {
            Some(chunk) => {
                if !chunk.is_empty() {
                    self.push(chunk, on_chunk);
                    self.turn_delta_bytes += chunk.len();
                }
            }
            None => {
                let size = serde_json::to_string(event).map(|s| s.len()).unwrap_or(0);
                debug!(
                    "{}: delta with unexpected format ({} bytes)",
                    self.label, size
                );
                trace!(
                    "{}: delta with unexpected format: {}",
                    self.label,
                    serde_json::to_string(event).unwrap_or_default()
                );
            }
        }
    }

    fn on_whole_message(&mut self, event: &serde_json::Value, on_chunk: &mut impl FnMut(&str)) {
        // Use the whole message only when no deltas were received for this turn.
        // Unlike checking self.content.is_empty(), using turn_delta_bytes
        // allows content accumulation across multiple turns.
        if self.turn_delta_bytes == 0
            && let Some(data) = event.get("data")
            && let Some(content) = data.get("content").and_then(|c| c.as_str())
            && !content.is_empty()
        {
            self.push(content, on_chunk);
            self.turn_has_whole_message = true;
        }
    }

    fn on_turn_end(&mut self, event: &serde_json::Value, on_chunk: &mut impl FnMut(&str)) {
        // Fallback: extract content from turn_end when the turn received
        // neither deltas nor the text of a whole message
        if self.turn_delta_bytes == 0
            && !self.turn_has_whole_message
            && let Some(text) = extract_event_text(event)
        {
            debug!(
                "{}: turn_end fallback content ({} bytes)",
                self.label,
                text.len()
            );
            self.push(&text, on_chunk);
        }
        debug!(
            "{}: assistant.turn_end (turn_deltas: {}, total: {} bytes)",
            self.label,
            self.turn_delta_bytes,
            self.content.len()
        );
    }
}

/// A per-session channel for receiving routed messages.
///
/// Each [`CopilotSession`](super::session::CopilotSession) owns a
/// `SessionChannel` for its lifetime. When dropped, the session is
/// automatically deregistered from the router via [`Drop`].
///
/// # Feature usage
///
/// - **Solo / Quorum Discussion**: one channel per session, reading text via
///   [`read_streaming`](Self::read_streaming).
/// - **Native Tool Use**: the tool-enabled session uses
///   [`read_streaming_for_tools`](Self::read_streaming_for_tools) to detect
///   `tool.call` requests interleaved with text deltas.
/// - **Quorum Discussion with cancellation**: long-running parallel sessions
///   use [`read_streaming_with_cancellation`](Self::read_streaming_with_cancellation).
pub struct SessionChannel {
    rx: mpsc::UnboundedReceiver<RoutedMessage>,
    session_id: String,
    router: Arc<MessageRouter>,
    conversation_logger: Arc<dyn ConversationLogger>,
    /// Maps `toolCallId` → `toolName` from `tool.execution_start` events,
    /// used to resolve the tool name when `tool.execution_complete` arrives.
    tool_names: HashMap<String, String>,
}

/// Extract tool name directly from event fields (without toolCallId correlation).
///
/// Tries multiple field paths for robustness:
/// 1. Top-level `toolName` (Copilot CLI standard)
/// 2. Top-level `name`
/// 3. `data.toolName`
/// 4. `data.name`
/// 5. `data.tool.name` (nested structure)
fn extract_tool_name_from_event(event: &serde_json::Value) -> Option<&str> {
    let data = event.get("data");
    event
        .get("toolName")
        .and_then(|v| v.as_str())
        .or_else(|| event.get("name").and_then(|v| v.as_str()))
        .or_else(|| {
            data.and_then(|d| {
                d.get("toolName")
                    .and_then(|v| v.as_str())
                    .or_else(|| d.get("name").and_then(|v| v.as_str()))
                    .or_else(|| {
                        d.get("tool")
                            .and_then(|t| t.get("name"))
                            .and_then(|v| v.as_str())
                    })
            })
        })
}

/// Extract `data.toolCallId` from a tool event.
fn extract_tool_call_id(event: &serde_json::Value) -> Option<&str> {
    event
        .get("data")
        .and_then(|d| d.get("toolCallId"))
        .and_then(|v| v.as_str())
}

/// Parse an `external_tool.requested` event into a routable message.
///
/// Returns `None` when any required field (`requestId`, `toolCallId`,
/// `toolName`, `arguments`) is missing so the caller can fall back to the
/// generic `SessionEvent` routing.  `session_id` is passed in rather than
/// pulled from the event because the outer routing layer already tracks it.
fn parse_external_tool_requested(
    session_id: &str,
    event: &serde_json::Value,
) -> Option<RoutedMessage> {
    let data = event.get("data")?;
    let request_id = data.get("requestId").and_then(|v| v.as_str())?.to_string();
    let tool_call_id = data.get("toolCallId").and_then(|v| v.as_str())?.to_string();
    let tool_name = data.get("toolName").and_then(|v| v.as_str())?.to_string();
    let arguments = data
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Some(RoutedMessage::ExternalToolCall {
        request_id,
        session_id: session_id.to_string(),
        tool_call_id,
        tool_name,
        arguments,
    })
}

impl SessionChannel {
    /// Record tool name from a `tool.execution_start` event for later correlation.
    ///
    /// The Copilot CLI sends `toolName` in the start event but not in the
    /// complete event. We store `toolCallId → toolName` so that
    /// `log_internal_tool_execution()` can resolve the name on completion.
    fn record_tool_start(&mut self, event: &serde_json::Value) {
        if let (Some(call_id), Some(name)) = (
            extract_tool_call_id(event),
            extract_tool_name_from_event(event),
        ) {
            self.tool_names
                .insert(call_id.to_string(), name.to_string());
        }
    }

    /// Resolve tool name for a `tool.execution_complete` event.
    ///
    /// Priority:
    /// 1. `data.toolCallId` → look up in `tool_names` map (from start event)
    /// 2. Direct field extraction from the event itself (fallback)
    /// 3. `"unknown"` if nothing matches
    fn resolve_tool_name(&self, event: &serde_json::Value) -> String {
        // First: try toolCallId correlation from start events
        if let Some(call_id) = extract_tool_call_id(event)
            && let Some(name) = self.tool_names.get(call_id)
        {
            return name.clone();
        }
        // Fallback: direct field extraction
        extract_tool_name_from_event(event)
            .unwrap_or("unknown")
            .to_string()
    }

    /// Log a Copilot CLI internal tool execution event to the conversation logger.
    ///
    /// Extracts tool name, output size, and status from the `tool.execution_complete`
    /// event and records it as an `internal_tool_complete` conversation event.
    fn log_internal_tool_execution(&mut self, event: &serde_json::Value) {
        let data = event.get("data");
        let tool_name = self.resolve_tool_name(event);
        // Clean up the toolCallId mapping after resolution
        if let Some(call_id) = extract_tool_call_id(event) {
            self.tool_names.remove(call_id);
        }
        let mut payload = serde_json::json!({
            "session_id": self.session_id,
            "tool": tool_name,
            "source": "copilot_cli",
        });
        // Try top-level result/output first, then data.result/output
        let result = event
            .get("result")
            .or_else(|| event.get("output"))
            .or_else(|| data.and_then(|d| d.get("result").or_else(|| d.get("output"))));
        if let Some(r) = result {
            let size = serde_json::to_string(r).map(|s| s.len()).unwrap_or(0);
            payload["output_bytes"] = serde_json::json!(size);
        }
        // Try top-level status first, then data.status
        let status = event
            .get("status")
            .and_then(|v| v.as_str())
            .or_else(|| data.and_then(|d| d.get("status").and_then(|v| v.as_str())));
        if let Some(s) = status {
            payload["status"] = serde_json::json!(s);
        }
        self.conversation_logger
            .log(ConversationEvent::new("internal_tool_complete", payload));
    }

    /// Receive the next routed message, blocking until one arrives.
    ///
    /// Returns [`CopilotError::RouterStopped`] if the background reader task
    /// has ended (e.g. TCP disconnection or Copilot CLI crash).
    pub async fn recv(&mut self) -> Result<RoutedMessage> {
        self.rx.recv().await.ok_or(CopilotError::RouterStopped)
    }

    /// Read streaming session events until `session.idle`, calling `on_chunk`
    /// for each text delta.
    ///
    /// Used by **Solo mode**, **Quorum Discussion**, and **Ensemble Planning**
    /// for regular text-only LLM responses. Tool calls arriving during this
    /// read are logged as warnings and ignored.
    pub async fn read_streaming(&mut self, mut on_chunk: impl FnMut(&str)) -> Result<String> {
        let mut text = ResponseText::new("Stream");

        loop {
            let msg = self.recv().await?;
            match msg {
                RoutedMessage::SessionEvent { event_type, event } => {
                    if text.handle_event(&event_type, &event, &mut on_chunk) {
                        continue;
                    }
                    match event_type.as_str() {
                        "session.idle" => {
                            debug!("Session idle, streaming complete ({} bytes)", text.len());
                            return Ok(text.into_content());
                        }
                        "session.error" => {
                            let error_msg = event
                                .get("data")
                                .and_then(|d| d.get("message"))
                                .and_then(|m| m.as_str())
                                .unwrap_or("Unknown session error");
                            warn!("Session error: {}", error_msg);
                            return Err(CopilotError::RpcError {
                                code: -1,
                                message: error_msg.to_string(),
                            });
                        }
                        // Known informational events
                        "pending_messages.modified"
                        | "user.message"
                        | "session.usage_info"
                        | "assistant.usage"
                        | "assistant.reasoning"
                        | "tool.execution_partial_result"
                        | "permission.requested"
                        | "permission.completed" => {
                            trace!("Stream: {}", event_type);
                        }
                        "tool.execution_start" => {
                            self.record_tool_start(&event);
                            trace!("Stream: tool.execution_start");
                        }
                        "tool.execution_complete" => {
                            let size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
                            debug!("Stream: tool.execution_complete ({} bytes)", size);
                            trace!(
                                "Stream: tool.execution_complete: {}",
                                serde_json::to_string(&event).unwrap_or_default()
                            );
                            self.log_internal_tool_execution(&event);
                        }
                        other => {
                            let size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
                            debug!("Stream: unhandled event '{}' ({} bytes)", other, size);
                            trace!(
                                "Stream: unhandled event '{}': {}",
                                other,
                                serde_json::to_string(&event).unwrap_or_default()
                            );
                        }
                    }
                }
                RoutedMessage::ToolCall { request_id, params } => {
                    warn!(
                        "Unexpected tool.call in read_streaming: {}, rejecting",
                        params.tool_name
                    );
                    let result =
                        ToolCallResult::error("Tool not available in this session context");
                    let response = JsonRpcResponseOut::new(request_id, result.into_rpc_value());
                    let _ = self.router.send_response(&response).await;
                }
                RoutedMessage::ExternalToolCall {
                    request_id,
                    session_id,
                    tool_name,
                    ..
                } => {
                    warn!(
                        "Unexpected external_tool.requested in read_streaming: {}, rejecting",
                        tool_name
                    );
                    let _ = self
                        .router
                        .respond_to_external_tool(
                            &session_id,
                            &request_id,
                            Err("Tool not available in this session context".to_string()),
                        )
                        .await;
                }
            }
        }
    }

    /// Read streaming events until `session.idle` **or** `tool.call`.
    ///
    /// Returns [`StreamingOutcome::Idle`] when the LLM finishes responding, or
    /// [`StreamingOutcome::ToolCall`] when the LLM requests tool execution.
    ///
    /// Used by **Native Tool Use** and the **Agent System** — the multi-turn
    /// loop in [`CopilotSession::send_with_tools`](super::session::CopilotSession)
    /// and [`send_tool_results`](super::session::CopilotSession) relies on
    /// this to detect when the LLM wants a tool invoked.
    pub async fn read_streaming_for_tools(
        &mut self,
        mut on_chunk: impl FnMut(&str),
    ) -> Result<StreamingOutcome> {
        let mut text = ResponseText::new("Tool stream");

        loop {
            let msg = self.recv().await?;
            match msg {
                RoutedMessage::SessionEvent { event_type, event } => {
                    if text.handle_event(&event_type, &event, &mut on_chunk) {
                        continue;
                    }
                    match event_type.as_str() {
                        "tool.execution_complete" => {
                            let size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
                            debug!("Tool stream: tool.execution_complete ({} bytes)", size);
                            trace!(
                                "Tool stream: tool.execution_complete: {}",
                                serde_json::to_string(&event).unwrap_or_default()
                            );
                            self.log_internal_tool_execution(&event);
                        }
                        "session.error" => {
                            let error_msg = event
                                .get("data")
                                .and_then(|d| d.get("message"))
                                .and_then(|m| m.as_str())
                                .unwrap_or("Unknown session error");
                            warn!("Tool stream: session error: {}", error_msg);
                            return Err(CopilotError::RpcError {
                                code: -1,
                                message: error_msg.to_string(),
                            });
                        }
                        "session.idle" => {
                            debug!("Tool stream: session idle ({} bytes collected)", text.len());
                            return Ok(StreamingOutcome::Idle(text.into_content()));
                        }
                        // Known informational events
                        "pending_messages.modified"
                        | "user.message"
                        | "session.usage_info"
                        | "assistant.usage"
                        | "assistant.reasoning"
                        | "tool.execution_partial_result"
                        | "permission.requested"
                        | "permission.completed" => {
                            trace!("Tool stream: {}", event_type);
                        }
                        "tool.execution_start" => {
                            self.record_tool_start(&event);
                            trace!("Tool stream: tool.execution_start");
                        }
                        other => {
                            let size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
                            debug!("Tool stream: unhandled event '{}' ({} bytes)", other, size);
                            trace!(
                                "Tool stream: unhandled event '{}': {}",
                                other,
                                serde_json::to_string(&event).unwrap_or_default()
                            );
                        }
                    }
                }
                RoutedMessage::ToolCall { request_id, params } => {
                    debug!(
                        "Tool call received: {} (request_id={})",
                        params.tool_name, request_id
                    );
                    return Ok(StreamingOutcome::ToolCall {
                        text_so_far: text.into_content(),
                        request_id,
                        params,
                    });
                }
                RoutedMessage::ExternalToolCall {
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
                    return Ok(StreamingOutcome::ExternalToolCall {
                        text_so_far: text.into_content(),
                        request_id,
                        session_id,
                        tool_call_id,
                        tool_name,
                        arguments,
                    });
                }
            }
        }
    }

    /// Read streaming events with cancellation support.
    ///
    /// Behaves like [`read_streaming`](Self::read_streaming) but can be
    /// aborted via a [`CancellationToken`]. Used by **Quorum Discussion**
    /// where a user may cancel a long-running parallel discussion.
    pub async fn read_streaming_with_cancellation(
        &mut self,
        mut on_chunk: impl FnMut(&str),
        cancellation: CancellationToken,
    ) -> Result<String> {
        let mut text = ResponseText::new("Stream");

        loop {
            if cancellation.is_cancelled() {
                return Err(CopilotError::Cancelled);
            }

            let msg = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(CopilotError::Cancelled);
                }
                msg = self.rx.recv() => {
                    msg.ok_or(CopilotError::RouterStopped)?
                }
            };

            match msg {
                RoutedMessage::SessionEvent { event_type, event } => {
                    if text.handle_event(&event_type, &event, &mut on_chunk) {
                        continue;
                    }
                    match event_type.as_str() {
                        "session.idle" => {
                            debug!("Session idle, streaming complete ({} bytes)", text.len());
                            return Ok(text.into_content());
                        }
                        "session.error" => {
                            let error_msg = event
                                .get("data")
                                .and_then(|d| d.get("message"))
                                .and_then(|m| m.as_str())
                                .unwrap_or("Unknown session error");
                            warn!("Session error: {}", error_msg);
                            return Err(CopilotError::RpcError {
                                code: -1,
                                message: error_msg.to_string(),
                            });
                        }
                        "pending_messages.modified"
                        | "user.message"
                        | "session.usage_info"
                        | "assistant.usage"
                        | "assistant.reasoning"
                        | "tool.execution_partial_result"
                        | "permission.requested"
                        | "permission.completed" => {
                            trace!("Stream: {}", event_type);
                        }
                        "tool.execution_start" => {
                            self.record_tool_start(&event);
                            trace!("Stream: tool.execution_start");
                        }
                        "tool.execution_complete" => {
                            let size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
                            debug!("Stream: tool.execution_complete ({} bytes)", size);
                            trace!(
                                "Stream: tool.execution_complete: {}",
                                serde_json::to_string(&event).unwrap_or_default()
                            );
                            self.log_internal_tool_execution(&event);
                        }
                        other => {
                            let size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
                            debug!("Stream: unhandled event '{}' ({} bytes)", other, size);
                            trace!(
                                "Stream: unhandled event '{}': {}",
                                other,
                                serde_json::to_string(&event).unwrap_or_default()
                            );
                        }
                    }
                }
                RoutedMessage::ToolCall { request_id, params } => {
                    warn!(
                        "Unexpected tool.call in read_streaming_with_cancellation: {}, rejecting",
                        params.tool_name
                    );
                    let result =
                        ToolCallResult::error("Tool not available in this session context");
                    let response = JsonRpcResponseOut::new(request_id, result.into_rpc_value());
                    let _ = self.router.send_response(&response).await;
                }
                RoutedMessage::ExternalToolCall {
                    request_id,
                    session_id,
                    tool_name,
                    ..
                } => {
                    warn!(
                        "Unexpected external_tool.requested in read_streaming_with_cancellation: {}, rejecting",
                        tool_name
                    );
                    let _ = self
                        .router
                        .respond_to_external_tool(
                            &session_id,
                            &request_id,
                            Err("Tool not available in this session context".to_string()),
                        )
                        .await;
                }
            }
        }
    }

    /// Returns the session ID associated with this channel.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl Drop for SessionChannel {
    fn drop(&mut self) {
        self.router.deregister_session(&self.session_id);
    }
}

/// Central message router that demultiplexes a single TCP connection
/// across multiple concurrent Copilot sessions.
///
/// # Responsibilities
///
/// 1. **Spawn** the Copilot CLI process and establish a TCP connection.
/// 2. **Own** the TCP read-half in a background [`tokio::spawn`] task — no
///    `Mutex` on the reader, eliminating cross-session contention.
/// 3. **Route** incoming JSON-RPC messages by `session_id` to per-session
///    [`SessionChannel`]s via `mpsc::UnboundedSender`.
/// 4. **Correlate** request–response pairs via `oneshot` channels (used by
///    [`request`](Self::request)) — this includes `session.create`, whose
///    response envelope carries `result.sessionId` directly.
///
/// # Session creation
///
/// `session.create` is a plain JSON-RPC request–response: the response
/// body contains `result.sessionId`, which we register in [`routes`](Self)
/// before returning the [`SessionChannel`] to the caller.
///
/// The `session.start` **notification** that the CLI also emits is
/// informational only (lifecycle hook) — we no longer use it for session
/// identification. Earlier versions of this router correlated callers to
/// the notification via a FIFO queue, which broke when Copilot CLI
/// v1.0.25 began processing `session.create` requests in parallel and
/// emitting `session.start` events out-of-order. The response-based
/// path is order-independent and handles CLI error responses (e.g.
/// "Model X is not available") surfaced as [`CopilotError::InvalidModel`].
///
/// # Feature usage
///
/// Every feature that talks to an LLM goes through this router:
/// - **Solo mode**: 1 session
/// - **Quorum Discussion**: 3–7 parallel sessions (initial + review + synthesis)
/// - **Ensemble Planning**: N² sessions at peak (plan generation + voting)
/// - **Native Tool Use**: 2 sessions per model (main + tool-enabled)
pub struct MessageRouter {
    /// Background reader task handle.
    _reader_handle: JoinHandle<()>,

    /// Session-specific event channels (session_id -> sender).
    ///
    /// Uses `std::sync::RwLock` (not `tokio::sync::RwLock`) so that
    /// [`deregister_session`](Self::deregister_session) can be called
    /// synchronously from [`SessionChannel::drop`]. The lock is only held
    /// briefly for HashMap insert/remove, so blocking is negligible.
    routes: Arc<std::sync::RwLock<HashMap<String, mpsc::UnboundedSender<RoutedMessage>>>>,

    /// Request-response correlation (request_id -> oneshot sender).
    pending_responses: Arc<RwLock<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>,

    /// In-flight `session.create` calls (request_id -> mpsc sender).
    ///
    /// Holds the route tx for each pending `session.create` so the reader
    /// loop can register `routes[session_id] = tx` **atomically** with
    /// response delivery — before the next notification iteration can run.
    /// This closes the race where `session.start` (or any early event) is
    /// emitted before `create_session()` has learnt its session_id from
    /// the response and would otherwise arrive at a still-empty routes map.
    pending_session_creations:
        Arc<std::sync::RwLock<HashMap<u64, mpsc::UnboundedSender<RoutedMessage>>>>,

    /// Writer (serialized writes, independent of reader).
    ///
    /// Wrapped in `Arc` so the background reader loop can also send error
    /// responses for orphaned `tool.call` requests (sessions already dropped).
    writer: Arc<Mutex<BufWriter<OwnedWriteHalf>>>,

    /// Copilot CLI child process (killed on Drop to prevent orphans).
    child: Child,

    /// Conversation logger for recording internal tool executions.
    conversation_logger: Arc<dyn ConversationLogger>,

    /// Permission policy of the sessions that may use only the tools passed
    /// to them (#388). Shared with the reader loop.
    permission_policies: PermissionPolicies,
}

impl MessageRouter {
    /// Spawn the Copilot CLI (`copilot --server`) and build the router.
    ///
    /// Called by [`CopilotLlmGateway::new`](super::gateway::CopilotLlmGateway::new)
    /// during application startup. The returned `Arc<Self>` is shared by all
    /// [`CopilotSession`](super::session::CopilotSession)s.
    pub async fn spawn() -> Result<Arc<Self>> {
        Self::spawn_internal("copilot", Arc::new(NoConversationLogger), None).await
    }

    /// Spawn with a custom command (useful for testing).
    pub async fn spawn_with_command(cmd: &str) -> Result<Arc<Self>> {
        Self::spawn_internal(cmd, Arc::new(NoConversationLogger), None).await
    }

    /// Spawn with a conversation logger for recording internal tool executions.
    ///
    /// `working_dir` sets the CLI process's working directory. The Copilot CLI
    /// resolves relative paths from its built-in tools (e.g. `write_file`)
    /// against this directory — without it, files land in the CLI's own
    /// session-state directory (`~/.local/state/.copilot/session-state/…`, #240).
    pub async fn spawn_with_logger(
        logger: Arc<dyn ConversationLogger>,
        working_dir: Option<&str>,
    ) -> Result<Arc<Self>> {
        Self::spawn_internal("copilot", logger, working_dir).await
    }

    /// Internal spawn implementation shared by all public constructors.
    async fn spawn_internal(
        cmd: &str,
        conversation_logger: Arc<dyn ConversationLogger>,
        working_dir: Option<&str>,
    ) -> Result<Arc<Self>> {
        debug!("Spawning Copilot CLI: {} --server", cmd);

        let mut cmd = Command::new(cmd);
        cmd.arg("--server")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        if let Some(dir) = working_dir {
            debug!("Copilot CLI working directory: {}", dir);
            cmd.current_dir(dir);
        }

        // Linux: request kernel to send SIGTERM to child when parent dies.
        // This catches cases where Drop doesn't run (SIGKILL, OOM kill).
        #[cfg(target_os = "linux")]
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }

        let mut child = cmd.spawn()?;

        // Read stdout to get the port number
        let stdout = child.stdout.take().ok_or_else(|| {
            CopilotError::SpawnError(std::io::Error::other("Failed to capture stdout"))
        })?;

        let mut stdout_reader = BufReader::new(stdout);
        let mut line = String::new();

        let port: u16 = loop {
            line.clear();
            let bytes_read = stdout_reader.read_line(&mut line).await?;
            if bytes_read == 0 {
                return Err(CopilotError::UnexpectedResponse(
                    "Copilot CLI exited without announcing port".into(),
                ));
            }

            let trimmed = line.trim();
            debug!("Copilot CLI output: {}", trimmed);

            if let Some(port_str) = trimmed.strip_prefix("CLI server listening on port ") {
                match port_str.trim().parse::<u16>() {
                    Ok(p) => break p,
                    Err(_) => {
                        return Err(CopilotError::UnexpectedResponse(format!(
                            "Failed to parse port number: {}",
                            port_str
                        )));
                    }
                }
            }
        };

        info!("Copilot CLI listening on port {}, connecting...", port);

        let stream = TcpStream::connect(format!("127.0.0.1:{}", port)).await?;
        let (read_half, write_half) = stream.into_split();

        let routes: Arc<std::sync::RwLock<HashMap<String, mpsc::UnboundedSender<RoutedMessage>>>> =
            Arc::new(std::sync::RwLock::new(HashMap::new()));
        let pending_responses: Arc<RwLock<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let pending_session_creations: Arc<
            std::sync::RwLock<HashMap<u64, mpsc::UnboundedSender<RoutedMessage>>>,
        > = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let writer = Arc::new(Mutex::new(BufWriter::new(write_half)));
        let permission_policies: PermissionPolicies =
            Arc::new(std::sync::RwLock::new(HashMap::new()));

        let routes_bg = Arc::clone(&routes);
        let pending_bg = Arc::clone(&pending_responses);
        let pending_creations_bg = Arc::clone(&pending_session_creations);
        let writer_bg = Arc::clone(&writer);
        let policies_bg = Arc::clone(&permission_policies);

        let reader_handle = tokio::spawn(async move {
            Self::reader_loop(
                read_half,
                routes_bg,
                pending_bg,
                pending_creations_bg,
                writer_bg,
                policies_bg,
            )
            .await;
        });

        let router = Arc::new(Self {
            _reader_handle: reader_handle,
            routes,
            pending_responses,
            pending_session_creations,
            writer,
            child,
            conversation_logger,
            permission_policies,
        });

        Ok(router)
    }

    /// Background reader loop — single owner of the TCP read half.
    ///
    /// Runs indefinitely until the TCP connection closes or an I/O error
    /// occurs. Each incoming JSON-RPC message is classified by
    /// [`classify_message`] and dispatched:
    ///
    /// - **Response** → `pending_responses` oneshot (request correlation,
    ///   including `session.create` responses that carry `result.sessionId`)
    /// - **Notification (all)** → `routes[session_id]` → [`SessionChannel`]
    ///   (including `session.start`, which is just informational — the
    ///   session_id is already known from the `session.create` response)
    /// - **IncomingRequest `tool.call`** → `routes[session_id]` → [`SessionChannel`]
    ///
    /// When the loop exits, all senders are dropped so that receivers observe
    /// `None` / `RecvError`, which propagates as [`CopilotError::RouterStopped`].
    async fn reader_loop(
        read_half: OwnedReadHalf,
        routes: Arc<std::sync::RwLock<HashMap<String, mpsc::UnboundedSender<RoutedMessage>>>>,
        pending_responses: Arc<RwLock<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>,
        pending_session_creations: Arc<
            std::sync::RwLock<HashMap<u64, mpsc::UnboundedSender<RoutedMessage>>>,
        >,
        writer: Arc<Mutex<BufWriter<OwnedWriteHalf>>>,
        permission_policies: PermissionPolicies,
    ) {
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        loop {
            // Read Content-Length header
            let content_length: usize =
                match Self::read_content_length(&mut reader, &mut line).await {
                    Ok(len) => len,
                    Err(e) => {
                        warn!("Reader loop: failed to read content length: {}", e);
                        break;
                    }
                };

            // Skip empty line after headers
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => {
                        warn!("Reader loop: connection closed during header skip");
                        return;
                    }
                    Ok(_) => {
                        if line.trim().is_empty() {
                            break;
                        }
                    }
                    Err(e) => {
                        warn!("Reader loop: read error during header skip: {}", e);
                        return;
                    }
                }
            }

            // Read exact content length
            let mut body = vec![0u8; content_length];
            if let Err(e) = reader.read_exact(&mut body).await {
                warn!("Reader loop: failed to read body: {}", e);
                break;
            }

            let body_str = String::from_utf8_lossy(&body);
            trace!("Router received: {}", body_str);

            let json_value: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    warn!("Router: failed to parse JSON: {} — {}", e, body_str);
                    continue;
                }
            };

            match classify_message(&json_value) {
                // Response to a request we sent
                MessageKind::Response => {
                    if let Some(id) = json_value.get("id").and_then(|v| v.as_u64()) {
                        let response: JsonRpcResponse = match serde_json::from_value(json_value) {
                            Ok(r) => r,
                            Err(e) => {
                                warn!("Router: failed to parse response: {}", e);
                                continue;
                            }
                        };

                        // If this is a `session.create` response, register the
                        // route BEFORE delivering to the oneshot. This closes
                        // the race where a subsequent notification iteration
                        // would see an empty routes map and drop the event.
                        let creation_tx = {
                            let mut pending = pending_session_creations
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
                            pending.remove(&id)
                        };
                        if let Some(tx) = creation_tx
                            && let Some(result) = response.result.as_ref()
                        {
                            if let Some(sid) = result.get("sessionId").and_then(|v| v.as_str()) {
                                let mut routes_w =
                                    routes.write().unwrap_or_else(|e| e.into_inner());
                                routes_w.insert(sid.to_string(), tx);
                                debug!(
                                    "Router: route pre-registered for session {} \
                                     (before response delivery)",
                                    sid
                                );
                            } else {
                                debug!(
                                    "Router: session.create response id={} \
                                     missing result.sessionId — tx dropped",
                                    id
                                );
                            }
                            // Error responses: tx is simply dropped; caller
                            // will get the error via oneshot below and treat
                            // the session as never-created.
                        }

                        let sender = {
                            let mut pending = pending_responses.write().await;
                            pending.remove(&id)
                        };
                        if let Some(tx) = sender {
                            let _ = tx.send(response);
                        } else {
                            debug!("Router: no pending receiver for response id={}", id);
                        }
                    }
                }

                // Incoming request (e.g. tool.call)
                MessageKind::IncomingRequest { id } => {
                    if let Some(method) = json_value.get("method").and_then(|v| v.as_str()) {
                        if method == "tool.call" {
                            let params: ToolCallParams = match json_value
                                .get("params")
                                .and_then(|p| serde_json::from_value(p.clone()).ok())
                            {
                                Some(p) => p,
                                None => {
                                    warn!("Router: failed to parse tool.call params (id={})", id);
                                    continue;
                                }
                            };

                            let session_id = params.session_id.clone();
                            let routed = {
                                let routes_read = routes.read().unwrap_or_else(|e| e.into_inner());
                                if let Some(tx) = routes_read.get(&session_id) {
                                    let _ = tx.send(RoutedMessage::ToolCall {
                                        request_id: id,
                                        params,
                                    });
                                    true
                                } else {
                                    false
                                }
                            };
                            if !routed {
                                // Session already deregistered (e.g. timeout) — reject
                                // the tool.call so the CLI doesn't hang waiting.
                                warn!(
                                    "Router: no route for tool.call session_id={}, rejecting",
                                    session_id
                                );
                                let result = ToolCallResult::error(
                                    "Session no longer active (timed out or completed)",
                                );
                                let response = JsonRpcResponseOut::new(id, result.into_rpc_value());
                                if let Ok(json) = serde_json::to_string(&response) {
                                    let header = format!("Content-Length: {}\r\n\r\n", json.len());
                                    let mut w = writer.lock().await;
                                    let _ = w.write_all(header.as_bytes()).await;
                                    let _ = w.write_all(json.as_bytes()).await;
                                    let _ = w.flush().await;
                                }
                            }
                        } else {
                            debug!("Router: ignoring incoming request method={}", method);
                        }
                    }
                }

                // Notification (session.event, etc.)
                MessageKind::Notification => {
                    let notification: JsonRpcNotification = match serde_json::from_value(json_value)
                    {
                        Ok(n) => n,
                        Err(e) => {
                            warn!("Router: failed to parse notification: {}", e);
                            continue;
                        }
                    };

                    if notification.method == "session.event" {
                        if let Some(params) = notification.params {
                            // Try to extract session_id and event
                            let session_id = params
                                .get("sessionId")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());

                            let event = params.get("event").cloned();

                            if let (Some(sid), Some(ev)) = (session_id, event) {
                                let event_type = ev
                                    .get("type")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("")
                                    .to_string();

                                // Auto-respond to permission requests so the
                                // CLI's built-in skills (shell / write / read /
                                // mcp / url / custom-tool) don't block waiting
                                // for a handler we never had wired up.
                                if event_type == "permission.requested" {
                                    let passed_tools =
                                        lookup_passed_tools(&permission_policies, &sid);
                                    Self::handle_permission_request(
                                        &sid,
                                        &ev,
                                        passed_tools.as_deref(),
                                        Arc::clone(&writer),
                                    );
                                    // Fall through so the event still reaches
                                    // the session channel for observability.
                                }

                                // Route to session channel.  User-defined tool
                                // invocations (CLI 1.0.25+) arrive as
                                // `external_tool.requested` events and are
                                // promoted to a dedicated RoutedMessage variant
                                // so callers can dispatch them distinctly from
                                // the legacy `tool.call` path.
                                let routed_message = if event_type == "external_tool.requested" {
                                    parse_external_tool_requested(&sid, &ev).unwrap_or_else(|| {
                                        RoutedMessage::SessionEvent {
                                            event_type: event_type.clone(),
                                            event: ev.clone(),
                                        }
                                    })
                                } else {
                                    RoutedMessage::SessionEvent {
                                        event_type: event_type.clone(),
                                        event: ev,
                                    }
                                };

                                let routes_read = routes.read().unwrap_or_else(|e| e.into_inner());
                                if let Some(tx) = routes_read.get(&sid) {
                                    let _ = tx.send(routed_message);
                                } else {
                                    debug!(
                                        "Router: no route for session_id={}, dropping event type={}",
                                        sid, event_type
                                    );
                                }
                            } else {
                                debug!("Router: session.event without sessionId/event");
                            }
                        }
                    } else {
                        trace!(
                            "Router: ignoring notification method={}",
                            notification.method
                        );
                    }
                }
            }
        }

        // Reader ended — drop all senders so receivers get None
        info!("Router: reader loop ended, closing all session channels");
        {
            let mut routes_w = routes.write().unwrap_or_else(|e| e.into_inner());
            routes_w.clear();
        }
        {
            let mut pending_w = pending_responses.write().await;
            pending_w.clear();
        }
        {
            let mut creations_w = pending_session_creations
                .write()
                .unwrap_or_else(|e| e.into_inner());
            creations_w.clear();
        }
    }

    /// Helper: read the Content-Length header value.
    async fn read_content_length(
        reader: &mut BufReader<OwnedReadHalf>,
        line: &mut String,
    ) -> Result<usize> {
        loop {
            line.clear();
            let bytes_read = reader.read_line(line).await?;
            if bytes_read == 0 {
                return Err(CopilotError::TransportClosed);
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            if let Some(len_str) = trimmed.strip_prefix("Content-Length:")
                && let Ok(len) = len_str.trim().parse::<usize>()
            {
                return Ok(len);
            }
        }
    }

    /// Create a new Copilot session and return its ID + channel.
    ///
    /// Multiple `session.create` calls run in **parallel** without any
    /// router-level serialization: each call sends a JSON-RPC request
    /// and awaits its own response (correlated by request `id`). The
    /// response carries `result.sessionId` directly, so there is no
    /// dependency on the order of subsequent `session.start` events —
    /// which the CLI (≥ 1.0.25) emits out-of-order under parallel load.
    ///
    /// Surfaces CLI error responses (e.g. `"Model X is not available"`)
    /// as [`CopilotError::InvalidModel`] so callers can distinguish
    /// configuration mistakes from transport faults.
    ///
    /// Called by [`CopilotSession::new`](super::session::CopilotSession::new)
    /// for the main session, and again by
    /// [`CopilotSession::create_tool_session_and_send`](super::session::CopilotSession)
    /// when Native Tool Use needs a separate tool-enabled session.
    ///
    /// `permissions` decides which request follows `session.create`
    /// (`setApproveAll` or `setRequired`) and which policy answers the
    /// session's `permission.requested` events; see [`SessionPermissions`].
    pub async fn create_session(
        self: &Arc<Self>,
        params: CreateSessionParams,
        permissions: SessionPermissions,
    ) -> Result<(String, SessionChannel)> {
        let params_value = serde_json::to_value(&params)?;
        let params_size = serde_json::to_string(&params_value)
            .map(|s| s.len())
            .unwrap_or(0);
        debug!("session.create params ({} bytes)", params_size);
        trace!(
            "session.create params: {}",
            serde_json::to_string(&params_value).unwrap_or_default()
        );
        let request = JsonRpcRequest::new("session.create", Some(params_value));
        let request_id = request.id;

        // Pre-register the route sender keyed by request_id. When the reader
        // loop receives the session.create response, it will move this tx
        // into routes[session_id] **before** delivering the response — so by
        // the time we get the sessionId back here, any events already
        // received for that session are safely routed to our channel.
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut pending = self
                .pending_session_creations
                .write()
                .unwrap_or_else(|e| e.into_inner());
            pending.insert(request_id, tx);
        }
        // Reclaims the pre-registered tx if we stop before the response
        // arrives: on timeout, on a failed request, or when this future is
        // dropped (#390).
        let creation_guard = PendingCreationGuard {
            pending: &self.pending_session_creations,
            request_id,
        };

        let response =
            match tokio::time::timeout(SESSION_CREATE_TIMEOUT, self.request(&request)).await {
                Ok(res) => res,
                Err(_) => {
                    // Timeout: `creation_guard` reclaims the pre-registered tx.
                    return Err(CopilotError::Timeout(
                        "session.create timed out waiting for response".into(),
                    ));
                }
            };
        // On a failed request, `creation_guard` reclaims the pre-registered tx.
        let response = response?;

        // The reader loop removed the pre-registered tx before delivering the
        // response (and moved it into the route table if the response carries
        // a sessionId), so dropping the guard here is defensive only.
        drop(creation_guard);

        if let Some(err) = response.error {
            // Copilot CLI surfaces unknown / deprecated model names as
            // messages like `Model "gemini-3.1-pro-preview" is not available`.
            // Surface a dedicated variant so the caller can show a clear
            // "fix your config" hint instead of a generic transport error.
            if err.message.contains("not available") || err.message.contains("not supported") {
                return Err(CopilotError::InvalidModel(err.message));
            }
            return Err(CopilotError::RpcError {
                code: err.code,
                message: err.message,
            });
        }

        let result_value = response.result.ok_or_else(|| {
            CopilotError::UnexpectedResponse("session.create response missing result field".into())
        })?;
        let result: CreateSessionResult = serde_json::from_value(result_value)?;
        let session_id = result.session_id;
        debug!("Router: session created: {}", session_id);

        // From here until the SessionChannel exists, this guard cleans up the
        // session's route (and passed-tools list) if we fail or are dropped
        // (#390).
        let rows_guard =
            SessionRowsGuard::new(&self.routes, &self.permission_policies, &session_id);

        // Copilot CLI 1.0.65+ starts sessions with permission request
        // events disabled, so custom-tool calls are denied outright
        // ("Permission denied and could not request permission from user")
        // before `external_tool.requested` is ever emitted. Quorum runs its
        // own risk-based review + HiL before any tool call reaches the CLI,
        // so enable auto-approval — the same policy our
        // `permission.requested` auto-responder applies on older CLIs.
        // CLIs without this RPC return an error response, which we tolerate.
        //
        // A session that may use only the passed tools sends `setRequired`
        // instead (#388), so that each passed tool's permission prompt
        // reaches `decide_passed_tools_permission` as a
        // `permission.requested` event.
        let setup = permission_setup_request(&session_id, &permissions);
        match &permissions {
            SessionPermissions::PassedToolsOnly { allowed_tools } => {
                // Register the policy before `setRequired`, so no permission
                // request of this session can arrive without it.
                register_passed_tools(
                    &self.permission_policies,
                    &session_id,
                    allowed_tools.clone(),
                );
                let outcome = tokio::time::timeout(SESSION_CREATE_TIMEOUT, self.request(&setup))
                    .await
                    .ok();
                if let Err(e) = check_set_required_outcome(&session_id, outcome) {
                    warn!("Router: {}", e);
                    // `rows_guard` removes the route and empties the list.
                    return Err(e);
                }
                debug!("Router: permissions.setRequired enabled ({})", session_id);
            }
            SessionPermissions::ApproveAll => {
                self.send_approve_all(&session_id, &setup).await;
            }
        }

        // Route registration was already done by the reader loop when it
        // processed the response — we just construct the SessionChannel
        // that owns the receiver end of the channel we pre-registered.

        let channel = SessionChannel {
            rx,
            session_id: session_id.clone(),
            router: Arc::clone(self),
            conversation_logger: Arc::clone(&self.conversation_logger),
            tool_names: HashMap::new(),
        };
        // The channel's Drop owns the cleanup now; disarm only after it is
        // built so that one of the two always does.
        rows_guard.disarm();

        Ok((session_id, channel))
    }

    /// Send `session.permissions.setApproveAll` for a new session created with
    /// [`SessionPermissions::ApproveAll`], and go on even if it fails: CLIs
    /// without this RPC return an error response, which we tolerate.
    async fn send_approve_all(&self, session_id: &str, approve_all: &JsonRpcRequest) {
        match tokio::time::timeout(SESSION_CREATE_TIMEOUT, self.request(approve_all)).await {
            Ok(Ok(resp)) => {
                if let Some(err) = resp.error {
                    debug!(
                        "Router: permissions.setApproveAll unsupported ({}): {}",
                        session_id, err.message
                    );
                } else {
                    debug!("Router: permissions.setApproveAll enabled ({})", session_id);
                }
            }
            Ok(Err(e)) => {
                warn!(
                    "Router: permissions.setApproveAll failed ({}): {}",
                    session_id, e
                );
            }
            Err(_) => {
                warn!(
                    "Router: permissions.setApproveAll timed out ({})",
                    session_id
                );
            }
        }
    }

    /// Send a JSON-RPC request and wait for the correlated response.
    ///
    /// Uses a `oneshot` channel: the request ID is registered in
    /// `pending_responses`, and the background reader task fulfils it
    /// when the matching response arrives.
    ///
    /// Used by [`CopilotSession::ask_streaming`](super::session::CopilotSession)
    /// for `session.send` and similar request–response pairs.
    pub async fn request(&self, request: &JsonRpcRequest) -> Result<JsonRpcResponse> {
        let (tx, rx) = oneshot::channel();
        let request_id = request.id;

        {
            let mut pending = self.pending_responses.write().await;
            pending.insert(request_id, tx);
        }

        if let Err(e) = self.send_request(request).await {
            // Clean up the pending entry to prevent leaks
            let mut pending = self.pending_responses.write().await;
            pending.remove(&request_id);
            return Err(e);
        }

        rx.await.map_err(|_| CopilotError::RouterStopped)
    }

    /// Send a JSON-RPC request without waiting for a response (fire-and-forget).
    ///
    /// Used for `session.create` where the response is an asynchronous
    /// `session.start` event rather than a direct JSON-RPC response.
    pub async fn send_request(&self, request: &JsonRpcRequest) -> Result<()> {
        let request_json = serde_json::to_string(request)?;
        trace!("Router sending: {}", request_json);

        write_frame(&self.writer, request_json.as_bytes()).await?;
        Ok(())
    }

    /// Send a JSON-RPC response (SDK → CLI), returning tool execution results.
    ///
    /// Used by **Native Tool Use** — after the agent executes a tool,
    /// [`CopilotSession::send_tool_results`](super::session::CopilotSession)
    /// calls this to deliver the result back to the CLI-side LLM.
    pub async fn send_response(&self, response: &JsonRpcResponseOut) -> Result<()> {
        let response_json = serde_json::to_string(response)?;
        trace!("Router sending response: {}", response_json);

        write_frame(&self.writer, response_json.as_bytes()).await?;
        Ok(())
    }

    /// Reply to an `external_tool.requested` event via
    /// `session.tools.handlePendingToolCall` (Copilot CLI 1.0.25+).
    ///
    /// `result` is `Ok(text)` for a successful tool execution — the string is
    /// fed back to the LLM verbatim — or `Err(message)` to signal failure via
    /// the CLI's `error` field.  The RPC is sent with a fresh request id and
    /// the `{success: true}` response is awaited to surface transport errors
    /// early; the outgoing `external_tool.completed` event then unblocks the
    /// LLM.
    pub async fn respond_to_external_tool(
        &self,
        session_id: &str,
        request_id: &str,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        let (tool_result, error) = match result {
            Ok(text) => (Some(ExternalToolResult::Text(text)), None),
            Err(message) => (None, Some(message)),
        };
        let params = HandlePendingToolCallParams {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
            result: tool_result,
            error,
        };
        let params_value = serde_json::to_value(&params)?;
        let request =
            JsonRpcRequest::new("session.tools.handlePendingToolCall", Some(params_value));
        let response = self.request(&request).await?;
        if let Some(err) = response.error {
            warn!(
                "session.tools.handlePendingToolCall rejected (request_id={}): code={} message={}",
                request_id, err.code, err.message
            );
            return Err(CopilotError::RpcError {
                code: err.code,
                message: err.message,
            });
        }
        debug!(
            "external tool responded: session_id={} request_id={}",
            session_id, request_id
        );
        Ok(())
    }

    /// Respond to a `permission.requested` session event.
    ///
    /// Parses `data.requestId` and `data.permissionRequest.kind` from the
    /// event body, runs [`decide_permission_result`], and spawns a task
    /// that writes `session.permissions.handlePendingPermissionRequest` on
    /// the shared writer. The reply is fire-and-forget because the CLI
    /// answers with a plain response we don't need to correlate — and the
    /// subsequent `permission.completed` event confirms the outcome.
    ///
    /// Called from the reader loop (static context), hence an associated
    /// function that takes the writer by `Arc` instead of `&self`.
    fn handle_permission_request(
        session_id: &str,
        event: &serde_json::Value,
        passed_tools: Option<&[String]>,
        writer: Arc<Mutex<BufWriter<OwnedWriteHalf>>>,
    ) {
        let data = match event.get("data") {
            Some(d) => d,
            None => {
                warn!("permission.requested without data field");
                return;
            }
        };
        let request_id = match data.get("requestId").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => {
                warn!("permission.requested without data.requestId");
                return;
            }
        };
        let kind = data
            .get("permissionRequest")
            .and_then(|pr| pr.get("kind"))
            .and_then(|k| k.as_str())
            .unwrap_or("unknown")
            .to_string();

        // A session created with `SessionPermissions::PassedToolsOnly` has
        // its own policy (#388); every other session keeps the default one.
        let tool_name = data
            .get("permissionRequest")
            .and_then(|pr| pr.get("toolName"))
            .and_then(|v| v.as_str());
        let result = decide_session_permission(&kind, tool_name, passed_tools);
        info!(
            "permission.requested session={} kind={} request_id={} → {:?}",
            session_id, kind, request_id, result
        );

        let params = HandlePermissionRequestParams {
            session_id: session_id.to_string(),
            request_id,
            result,
        };
        let params_value = match serde_json::to_value(&params) {
            Ok(v) => v,
            Err(e) => {
                warn!("Failed to serialize permission response: {}", e);
                return;
            }
        };
        let request = JsonRpcRequest::new(
            "session.permissions.handlePendingPermissionRequest",
            Some(params_value),
        );

        tokio::spawn(async move {
            let json = match serde_json::to_string(&request) {
                Ok(s) => s,
                Err(e) => {
                    warn!("Failed to serialize permission RPC: {}", e);
                    return;
                }
            };
            let header = format!("Content-Length: {}\r\n\r\n", json.len());
            let mut w = writer.lock().await;
            if let Err(e) = w.write_all(header.as_bytes()).await {
                warn!("Failed to write permission header: {}", e);
                return;
            }
            if let Err(e) = w.write_all(json.as_bytes()).await {
                warn!("Failed to write permission body: {}", e);
                return;
            }
            if let Err(e) = w.flush().await {
                warn!("Failed to flush permission response: {}", e);
            }
        });
    }

    /// Deregister a session from the routing table.
    ///
    /// Automatically called by [`SessionChannel::drop`] — callers do not
    /// normally need to invoke this directly.
    pub fn deregister_session(&self, session_id: &str) {
        remove_session_rows(&self.routes, &self.permission_policies, session_id);
    }
}

/// Write `body` as one `Content-Length` framed message to the shared
/// `writer`, and flush it.
///
/// The caller's future may be dropped at any `.await`: the headless review
/// drops a vote at its deadline and the moderator at its timeout (#405).
/// Written in the caller's future, a frame dropped partway would leave half
/// a frame on the connection every session shares, and the CLI would then
/// misread the boundaries of every later frame. So:
///
/// - Nothing is written until the caller holds the writer's lock: a caller
///   dropped while it waits for the lock writes no byte, and its message
///   never reaches the CLI later.
/// - Once the lock is held, the whole frame and the lock go to a task of
///   their own, which writes and flushes the frame to its last byte even if
///   the caller is dropped (dropping a `JoinHandle` detaches the task; it
///   does not abort it). No other frame gets in between, as the task holds
///   the lock until the frame is flushed.
/// - The caller waits for that task, so a write error reaches the caller
///   while it waits, and the frames one caller sends in turn keep their
///   order.
async fn write_frame<W>(writer: &Arc<Mutex<W>>, body: &[u8]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body);

    let mut guard = Arc::clone(writer).lock_owned().await;
    let write = tokio::spawn(async move {
        guard.write_all(&frame).await?;
        guard.flush().await
    });
    match write.await {
        Ok(result) => result,
        Err(join_error) => Err(std::io::Error::other(join_error)),
    }
}

impl Drop for MessageRouter {
    fn drop(&mut self) {
        debug!("MessageRouter dropping, killing copilot-cli child process");
        let _ = self.child.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied_feedback(result: PermissionResult) -> String {
        match result {
            PermissionResult::DeniedInteractivelyByUser { feedback } => feedback.unwrap(),
            other => panic!("expected DeniedInteractivelyByUser, got {other:?}"),
        }
    }

    #[test]
    fn passed_tools_policy_approves_only_custom_tool_for_a_passed_tool() {
        // #388: a session that may use only the passed tools approves the
        // custom-tool requests for those tools and denies everything else.
        let passed = vec!["read_file".to_string(), "grep_search".to_string()];
        for name in ["read_file", "grep_search"] {
            assert!(
                matches!(
                    decide_passed_tools_permission("custom-tool", Some(name), &passed),
                    PermissionResult::Approved
                ),
                "{name}"
            );
        }
        for (kind, tool_name) in [
            ("custom-tool", Some("bash")),
            ("custom-tool", None),
            ("read", Some("read_file")),
            ("read", None),
            ("url", None),
            ("shell", None),
            ("write", None),
            ("mcp", None),
            ("zz-yy-xx", None),
        ] {
            let feedback =
                denied_feedback(decide_passed_tools_permission(kind, tool_name, &passed));
            assert!(feedback.contains(kind), "{kind}: {feedback}");
        }
        // The session itself is given no tool, so it approves nothing.
        denied_feedback(decide_passed_tools_permission(
            "custom-tool",
            Some("read_file"),
            &[],
        ));
    }

    #[test]
    fn session_without_passed_tools_policy_keeps_the_default_answers() {
        // #388 adds a policy for one session kind only: every other session
        // still gets exactly the answers of `decide_permission_result`.
        let kinds = [
            "read",
            "url",
            "shell",
            "custom-tool",
            "write",
            "mcp",
            "zz-yy-xx",
        ];
        for kind in kinds {
            assert_eq!(
                format!(
                    "{:?}",
                    decide_session_permission(kind, Some("read_file"), None)
                ),
                format!("{:?}", decide_permission_result(kind)),
                "{kind}"
            );
        }
        let approved: Vec<&str> = kinds
            .into_iter()
            .filter(|kind| {
                matches!(
                    decide_session_permission(kind, None, None),
                    PermissionResult::Approved
                )
            })
            .collect();
        assert_eq!(approved, vec!["read", "url", "shell", "custom-tool"]);

        // With a policy, the same requests follow the passed-tools policy.
        let passed = vec!["read_file".to_string()];
        let approved: Vec<&str> = kinds
            .into_iter()
            .filter(|kind| {
                matches!(
                    decide_session_permission(kind, Some("read_file"), Some(&passed)),
                    PermissionResult::Approved
                )
            })
            .collect();
        assert_eq!(approved, vec!["custom-tool"]);
    }

    #[test]
    fn cleared_session_denies_every_permission_request() {
        // A session's row stays after its channel is dropped, with an empty
        // list, because the CLI-side session lives on with required: true.
        let policies: PermissionPolicies = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let decide = |kind: &str, session_id: &str| {
            decide_session_permission(
                kind,
                Some("read_file"),
                lookup_passed_tools(&policies, session_id).as_deref(),
            )
        };

        register_passed_tools(&policies, "s", vec!["read_file".to_string()]);
        assert!(matches!(
            decide("custom-tool", "s"),
            PermissionResult::Approved
        ));

        clear_passed_tools(&policies, "s");
        denied_feedback(decide("custom-tool", "s"));
        denied_feedback(decide("shell", "s"));

        // A session that was never registered keeps the default answers,
        // and clearing it does not give it a row.
        clear_passed_tools(&policies, "other");
        assert!(lookup_passed_tools(&policies, "other").is_none());
        for kind in [
            "read",
            "url",
            "shell",
            "custom-tool",
            "write",
            "mcp",
            "zz-yy-xx",
        ] {
            assert_eq!(
                format!("{:?}", decide(kind, "other")),
                format!("{:?}", decide_permission_result(kind)),
                "{kind}"
            );
        }
    }

    #[test]
    fn set_required_failure_fails_session_creation() {
        // #388: `create_session` returns this check's error, so every kind of
        // setRequired failure makes the session creation fail.
        let response = |result: Option<serde_json::Value>,
                        error: Option<crate::copilot::protocol::RpcError>| {
            Some(Ok(JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: Some(1),
                result,
                error,
            }))
        };
        assert!(
            check_set_required_outcome(
                "s",
                response(Some(serde_json::json!({ "success": true })), None)
            )
            .is_ok()
        );

        let error_response = response(
            None,
            Some(crate::copilot::protocol::RpcError {
                code: -32601,
                message: "Method not found".to_string(),
                data: None,
            }),
        );
        assert!(matches!(
            check_set_required_outcome("s", error_response),
            Err(CopilotError::RpcError { code: -32601, .. })
        ));
        for result in [
            Some(serde_json::json!({ "success": false })),
            Some(serde_json::json!({})),
            None,
        ] {
            assert!(
                matches!(
                    check_set_required_outcome("s", response(result.clone(), None)),
                    Err(CopilotError::UnexpectedResponse(_))
                ),
                "{result:?}"
            );
        }
        assert!(matches!(
            check_set_required_outcome("s", Some(Err(CopilotError::RouterStopped))),
            Err(CopilotError::RouterStopped)
        ));
        assert!(matches!(
            check_set_required_outcome("s", None),
            Err(CopilotError::Timeout(_))
        ));
    }

    #[test]
    fn permission_policy_matches_intent() {
        assert!(matches!(
            decide_permission_result("read"),
            PermissionResult::Approved
        ));
        assert!(matches!(
            decide_permission_result("url"),
            PermissionResult::Approved
        ));
        assert!(matches!(
            decide_permission_result("shell"),
            PermissionResult::Approved
        ));
        assert!(matches!(
            decide_permission_result("custom-tool"),
            PermissionResult::Approved
        ));

        let result = decide_permission_result("write");
        if let PermissionResult::DeniedInteractivelyByUser { feedback } = result {
            assert!(feedback.unwrap().contains("write"));
        } else {
            panic!("expected DeniedInteractivelyByUser, got {:?}", result);
        }
        let result = decide_permission_result("mcp");
        if let PermissionResult::DeniedInteractivelyByUser { feedback } = result {
            assert!(feedback.unwrap().contains("mcp"));
        } else {
            panic!("expected DeniedInteractivelyByUser, got {:?}", result);
        }
        let result = decide_permission_result("zz-yy-xx");
        if let PermissionResult::DeniedInteractivelyByUser { feedback } = result {
            assert!(feedback.unwrap().contains("zz-yy-xx"));
        } else {
            panic!("expected DeniedInteractivelyByUser, got {:?}", result);
        }
    }

    #[test]
    fn extract_text_from_string_content() {
        let event = serde_json::json!({
            "type": "assistant.turn_end",
            "data": { "content": "Hello world" }
        });
        assert_eq!(extract_event_text(&event).as_deref(), Some("Hello world"));
    }

    #[test]
    fn extract_text_from_content_blocks_array() {
        let event = serde_json::json!({
            "type": "assistant.turn_end",
            "data": {
                "content": [
                    { "type": "text", "text": "First block" },
                    { "type": "text", "text": "Second block" }
                ]
            }
        });
        assert_eq!(
            extract_event_text(&event).as_deref(),
            Some("First block\nSecond block")
        );
    }

    #[test]
    fn extract_text_from_message_content() {
        let event = serde_json::json!({
            "type": "assistant.turn_end",
            "data": {
                "message": { "role": "assistant", "content": "Nested content" }
            }
        });
        assert_eq!(
            extract_event_text(&event).as_deref(),
            Some("Nested content")
        );
    }

    #[test]
    fn extract_text_from_data_text() {
        let event = serde_json::json!({
            "type": "assistant.turn_end",
            "data": { "text": "Direct text" }
        });
        assert_eq!(extract_event_text(&event).as_deref(), Some("Direct text"));
    }

    #[test]
    fn extract_text_returns_none_for_empty() {
        let event = serde_json::json!({
            "type": "assistant.turn_end",
            "data": { "content": "" }
        });
        assert!(extract_event_text(&event).is_none());
    }

    #[test]
    fn extract_text_returns_none_for_no_data() {
        let event = serde_json::json!({
            "type": "assistant.turn_end"
        });
        assert!(extract_event_text(&event).is_none());
    }

    #[test]
    fn extract_text_skips_non_text_blocks() {
        let event = serde_json::json!({
            "type": "assistant.turn_end",
            "data": {
                "content": [
                    { "type": "tool_use", "name": "create_plan", "input": {} },
                    { "type": "text", "text": "Here is the plan." }
                ]
            }
        });
        assert_eq!(
            extract_event_text(&event).as_deref(),
            Some("Here is the plan.")
        );
    }

    // Tests for extract_tool_name_from_event (Issue #181)

    #[test]
    fn extract_tool_name_from_top_level_tool_name() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "toolName": "apply_patch",
            "result": {}
        });
        assert_eq!(extract_tool_name_from_event(&event), Some("apply_patch"));
    }

    #[test]
    fn extract_tool_name_from_top_level_name() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "name": "read_file",
            "result": {}
        });
        assert_eq!(extract_tool_name_from_event(&event), Some("read_file"));
    }

    #[test]
    fn extract_tool_name_from_data_tool_name() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": {
                "toolName": "shell",
                "result": "output"
            }
        });
        assert_eq!(extract_tool_name_from_event(&event), Some("shell"));
    }

    #[test]
    fn extract_tool_name_from_data_name() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": {
                "name": "grep_search",
                "output": "found"
            }
        });
        assert_eq!(extract_tool_name_from_event(&event), Some("grep_search"));
    }

    #[test]
    fn extract_tool_name_from_nested_tool_name() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": {
                "tool": { "name": "web_fetch" },
                "result": {}
            }
        });
        assert_eq!(extract_tool_name_from_event(&event), Some("web_fetch"));
    }

    #[test]
    fn extract_tool_name_returns_none_for_missing() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": { "result": "output" }
        });
        assert_eq!(extract_tool_name_from_event(&event), None);
    }

    #[test]
    fn extract_tool_name_prefers_top_level_over_data() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "toolName": "top_level_tool",
            "data": { "toolName": "data_tool" }
        });
        assert_eq!(extract_tool_name_from_event(&event), Some("top_level_tool"));
    }

    // Tests for extract_tool_call_id

    #[test]
    fn extract_tool_call_id_from_data() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": { "toolCallId": "call_abc123" }
        });
        assert_eq!(extract_tool_call_id(&event), Some("call_abc123"));
    }

    #[test]
    fn extract_tool_call_id_returns_none_when_missing() {
        let event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": { "result": "output" }
        });
        assert_eq!(extract_tool_call_id(&event), None);
    }

    // Tests for toolCallId correlation (real Copilot CLI event structure)
    //
    // These tests verify the start→complete correlation logic using
    // the HashMap directly, since SessionChannel requires a live
    // MessageRouter with TCP connections.

    #[test]
    fn tool_call_id_correlation_start_then_complete() {
        // Real Copilot CLI flow: start has toolName, complete does not
        let mut tool_names: HashMap<String, String> = HashMap::new();

        let start_event = serde_json::json!({
            "type": "tool.execution_start",
            "data": {
                "toolCallId": "call_FRQIX6oZmZJYkbqJqZBuZREq",
                "toolName": "read_file",
                "arguments": { "path": "/home/user/Cargo.toml" }
            }
        });

        // Simulate record_tool_start
        if let (Some(call_id), Some(name)) = (
            extract_tool_call_id(&start_event),
            extract_tool_name_from_event(&start_event),
        ) {
            tool_names.insert(call_id.to_string(), name.to_string());
        }

        // Simulate resolve_tool_name for complete event
        let complete_event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": {
                "toolCallId": "call_FRQIX6oZmZJYkbqJqZBuZREq",
                "result": { "content": "file contents..." },
                "success": true
            }
        });
        let call_id = extract_tool_call_id(&complete_event).unwrap();
        let resolved = tool_names
            .get(call_id)
            .map(|s| s.as_str())
            .or_else(|| extract_tool_name_from_event(&complete_event))
            .unwrap_or("unknown");
        assert_eq!(resolved, "read_file");
    }

    #[test]
    fn tool_call_id_correlation_unknown_without_start() {
        let tool_names: HashMap<String, String> = HashMap::new();

        let complete_event = serde_json::json!({
            "type": "tool.execution_complete",
            "data": {
                "toolCallId": "call_unknown",
                "result": { "content": "output" },
                "success": true
            }
        });
        let call_id = extract_tool_call_id(&complete_event).unwrap();
        let resolved = tool_names
            .get(call_id)
            .map(|s| s.as_str())
            .or_else(|| extract_tool_name_from_event(&complete_event))
            .unwrap_or("unknown");
        assert_eq!(resolved, "unknown");
    }

    #[test]
    fn tool_call_id_correlation_multiple_tools() {
        let mut tool_names: HashMap<String, String> = HashMap::new();

        // Two different tool starts
        let start_a = serde_json::json!({
            "data": { "toolCallId": "call_aaa", "toolName": "read_file" }
        });
        let start_b = serde_json::json!({
            "data": { "toolCallId": "call_bbb", "toolName": "glob_search" }
        });
        for ev in [&start_a, &start_b] {
            if let (Some(id), Some(name)) =
                (extract_tool_call_id(ev), extract_tool_name_from_event(ev))
            {
                tool_names.insert(id.to_string(), name.to_string());
            }
        }

        // Complete events arrive in different order
        let complete_b = serde_json::json!({
            "data": { "toolCallId": "call_bbb", "success": true }
        });
        let complete_a = serde_json::json!({
            "data": { "toolCallId": "call_aaa", "success": true }
        });

        let resolve = |ev: &serde_json::Value| -> String {
            extract_tool_call_id(ev)
                .and_then(|id| tool_names.get(id))
                .map(|s| s.to_string())
                .or_else(|| extract_tool_name_from_event(ev).map(|s| s.to_string()))
                .unwrap_or_else(|| "unknown".to_string())
        };

        assert_eq!(resolve(&complete_b), "glob_search");
        assert_eq!(resolve(&complete_a), "read_file");
    }

    #[test]
    fn tool_call_id_real_copilot_cli_events() {
        // Test with actual Copilot CLI event shapes captured from logs
        let mut tool_names: HashMap<String, String> = HashMap::new();

        let start = serde_json::json!({
            "type": "tool.execution_start",
            "id": "f9ac3120-246a-4851-b8fe-15b2eec6a565",
            "parentId": "66cb6507-efae-418f-a699-54723cec5b6e",
            "timestamp": "2026-03-03T15:46:05.901Z",
            "data": {
                "toolCallId": "call_FRQIX6oZmZJYkbqJqZBuZREq",
                "toolName": "read_file",
                "arguments": { "path": "/home/archie/workspace/copilot-quorum/Cargo.toml" }
            }
        });
        if let (Some(id), Some(name)) = (
            extract_tool_call_id(&start),
            extract_tool_name_from_event(&start),
        ) {
            tool_names.insert(id.to_string(), name.to_string());
        }

        let complete = serde_json::json!({
            "type": "tool.execution_complete",
            "id": "27e1f6a6-6ba4-4dfb-bbcc-d7b83a22e251",
            "parentId": "2439aafc-200e-440c-8f8a-5596f4279521",
            "timestamp": "2026-03-03T15:38:43.412Z",
            "data": {
                "interactionId": "ce472ca8-5fb6-45c0-ad9d-b20d3e1628f7",
                "model": "gpt-5.3-codex",
                "result": { "content": "[workspace]...", "detailedContent": "[workspace]..." },
                "success": true,
                "toolCallId": "call_FRQIX6oZmZJYkbqJqZBuZREq"
            }
        });
        let call_id = extract_tool_call_id(&complete).unwrap();
        let resolved = tool_names
            .get(call_id)
            .map(|s| s.as_str())
            .or_else(|| extract_tool_name_from_event(&complete))
            .unwrap_or("unknown");
        assert_eq!(resolved, "read_file");

        // Also verify that extract_tool_name_from_event finds nothing in the complete event
        assert_eq!(extract_tool_name_from_event(&complete), None);
    }

    #[test]
    fn parse_external_tool_requested_happy_path() {
        let event = serde_json::json!({
            "type": "external_tool.requested",
            "data": {
                "requestId": "req-uuid-123",
                "toolCallId": "call_abc",
                "toolName": "create_plan",
                "arguments": { "objective": "ship it", "tasks": [] }
            }
        });
        let routed = parse_external_tool_requested("sess-1", &event).expect("parse ok");
        match routed {
            RoutedMessage::ExternalToolCall {
                request_id,
                session_id,
                tool_call_id,
                tool_name,
                arguments,
            } => {
                assert_eq!(request_id, "req-uuid-123");
                assert_eq!(session_id, "sess-1");
                assert_eq!(tool_call_id, "call_abc");
                assert_eq!(tool_name, "create_plan");
                assert_eq!(arguments["objective"], "ship it");
            }
            other => panic!("expected ExternalToolCall, got {:?}", other),
        }
    }

    #[test]
    fn parse_external_tool_requested_missing_fields() {
        // ケース1: requestId が無い
        let event_no_request_id = serde_json::json!({
            "type": "external_tool.requested",
            "data": {
                "toolCallId": "call_abc",
                "toolName": "create_plan",
                "arguments": {}
            }
        });
        assert!(parse_external_tool_requested("sess-1", &event_no_request_id).is_none());

        // ケース2: arguments はオプショナル — 欠損時は Value::Null にフォールバック
        let event_no_args = serde_json::json!({
            "type": "external_tool.requested",
            "data": {
                "requestId": "req-123",
                "toolCallId": "call_abc",
                "toolName": "create_plan"
            }
        });
        match parse_external_tool_requested("sess-1", &event_no_args) {
            Some(RoutedMessage::ExternalToolCall { arguments, .. }) => {
                assert_eq!(arguments, serde_json::Value::Null);
            }
            other => panic!(
                "expected Some(ExternalToolCall) with Null args, got {:?}",
                other
            ),
        }

        // ケース3: data自体が無い
        let event_no_data = serde_json::json!({
            "type": "external_tool.requested",
        });

        assert!(parse_external_tool_requested("sess-1", &event_no_data).is_none())
    }

    // ==================== ResponseText (#366) ====================
    //
    // The three read loops of SessionChannel hand every session event to
    // ResponseText::handle_event first, so these tests cover the text
    // handling of all three loops.

    /// Feed `events` to a fresh [`ResponseText`], asserting that it handles
    /// each one, and return the chunks passed to the observer and the text.
    fn feed(events: &[(&str, serde_json::Value)]) -> (Vec<String>, String) {
        let mut text = ResponseText::new("Test");
        let mut chunks = Vec::new();
        for (event_type, event) in events {
            let handled = text.handle_event(event_type, event, &mut |chunk: &str| {
                chunks.push(chunk.to_string())
            });
            assert!(handled, "{event_type} must be handled by ResponseText");
        }
        (chunks, text.into_content())
    }

    fn turn_start() -> (&'static str, serde_json::Value) {
        (
            "assistant.turn_start",
            serde_json::json!({ "type": "assistant.turn_start", "data": { "turnId": "0" } }),
        )
    }

    fn turn_end() -> (&'static str, serde_json::Value) {
        (
            "assistant.turn_end",
            serde_json::json!({ "type": "assistant.turn_end", "data": { "turnId": "0" } }),
        )
    }

    fn message_start() -> (&'static str, serde_json::Value) {
        (
            stream_event::MESSAGE_START,
            serde_json::json!({
                "type": stream_event::MESSAGE_START,
                "ephemeral": true,
                "data": { "messageId": "m1" }
            }),
        )
    }

    /// An `assistant.message_delta` event in the form Copilot CLI 1.0.122 sends.
    fn message_delta(chunk: &str) -> (&'static str, serde_json::Value) {
        (
            stream_event::MESSAGE_DELTA,
            serde_json::json!({
                "type": stream_event::MESSAGE_DELTA,
                "ephemeral": true,
                "data": { "messageId": "m1", "deltaContent": chunk }
            }),
        )
    }

    fn streaming_delta(total: usize) -> (&'static str, serde_json::Value) {
        (
            stream_event::STREAMING_DELTA,
            serde_json::json!({
                "type": stream_event::STREAMING_DELTA,
                "ephemeral": true,
                "data": { "totalResponseSizeBytes": total }
            }),
        )
    }

    fn reasoning_delta(chunk: &str) -> (&'static str, serde_json::Value) {
        (
            stream_event::REASONING_DELTA,
            serde_json::json!({
                "type": stream_event::REASONING_DELTA,
                "ephemeral": true,
                "data": { "reasoningId": "r1", "deltaContent": chunk }
            }),
        )
    }

    fn whole_message(content: &str) -> (&'static str, serde_json::Value) {
        (
            "assistant.message",
            serde_json::json!({
                "type": "assistant.message",
                "data": { "messageId": "m1", "content": content, "toolRequests": [] }
            }),
        )
    }

    #[test]
    fn deltas_reach_observer_and_whole_message_is_not_doubled() {
        let (chunks, text) = feed(&[
            turn_start(),
            message_start(),
            streaming_delta(3),
            message_delta("Hel"),
            streaming_delta(5),
            message_delta("lo"),
            whole_message("Hello"),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["Hel", "lo"]);
        assert_eq!(text, "Hello");
    }

    #[test]
    fn turn_without_deltas_passes_whole_message_once() {
        // A session created without `events.streaming`, or a CLI that does
        // not stream, sends each message only whole.
        let (chunks, text) = feed(&[turn_start(), whole_message("Hello"), turn_end()]);

        assert_eq!(chunks, vec!["Hello"]);
        assert_eq!(text, "Hello");
    }

    #[test]
    fn reasoning_deltas_stay_out_of_message_text() {
        let (chunks, text) = feed(&[
            turn_start(),
            reasoning_delta("Thinking about "),
            reasoning_delta("the answer"),
            message_start(),
            message_delta("Hi"),
            whole_message("Hi"),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["Hi"]);
        assert_eq!(text, "Hi");
    }

    #[test]
    fn reasoning_deltas_do_not_count_as_message_deltas() {
        // A turn whose only deltas are reasoning still takes its text from
        // the whole message.
        let (chunks, text) = feed(&[
            turn_start(),
            reasoning_delta("Thinking"),
            whole_message("Hi"),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["Hi"]);
        assert_eq!(text, "Hi");
    }

    #[test]
    fn text_accumulates_across_turns_with_and_without_deltas() {
        let (chunks, text) = feed(&[
            turn_start(),
            message_delta("First. "),
            whole_message("First. "),
            turn_end(),
            turn_start(),
            whole_message("Second."),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["First. ", "Second."]);
        assert_eq!(text, "First. Second.");
    }

    #[test]
    fn turn_end_text_is_the_fallback_when_turn_has_no_message() {
        let turn_end_with_text = (
            "assistant.turn_end",
            serde_json::json!({ "type": "assistant.turn_end", "data": { "content": "Late" } }),
        );
        let (chunks, text) = feed(&[turn_start(), turn_end_with_text]);

        assert_eq!(chunks, vec!["Late"]);
        assert_eq!(text, "Late");
    }

    #[test]
    fn sub_agent_deltas_are_ignored() {
        let sub_agent_delta = (
            stream_event::MESSAGE_DELTA,
            serde_json::json!({
                "type": stream_event::MESSAGE_DELTA,
                "ephemeral": true,
                "agentId": "sub-1",
                "data": { "messageId": "s1", "deltaContent": "from a sub-agent" }
            }),
        );
        let (chunks, text) = feed(&[
            turn_start(),
            sub_agent_delta,
            message_delta("Main"),
            whole_message("Main"),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["Main"]);
        assert_eq!(text, "Main");
    }

    /// The same event as sent by a sub-agent, which carries `agentId` in the
    /// envelope (`schemas/session-events.schema.json` of Copilot CLI 1.0.122).
    fn from_sub_agent(
        (event_type, mut event): (&'static str, serde_json::Value),
    ) -> (&'static str, serde_json::Value) {
        event[stream_event::AGENT_ID] = serde_json::json!("sub-1");
        (event_type, event)
    }

    #[test]
    fn sub_agent_turn_does_not_reset_the_parent_turn() {
        // A sub-agent's turn_start must not make the parent's whole message
        // look like the message of a turn without deltas.
        let (chunks, text) = feed(&[
            turn_start(),
            message_delta("Main"),
            from_sub_agent(turn_start()),
            from_sub_agent(message_delta("Child")),
            from_sub_agent(whole_message("Child")),
            from_sub_agent(turn_end()),
            whole_message("Main"),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["Main"]);
        assert_eq!(text, "Main");
    }

    #[test]
    fn sub_agent_whole_message_stays_out_of_turn_without_deltas() {
        // A session created without `events.streaming` receives no deltas, so
        // a sub-agent's whole message must not be taken as the parent's text.
        let (chunks, text) = feed(&[
            turn_start(),
            from_sub_agent(turn_start()),
            from_sub_agent(whole_message("Child")),
            from_sub_agent(turn_end()),
            whole_message("Main"),
            turn_end(),
        ]);

        assert_eq!(chunks, vec!["Main"]);
        assert_eq!(text, "Main");
    }

    #[test]
    fn turn_end_text_is_not_added_after_whole_message() {
        let turn_end_with_text = (
            "assistant.turn_end",
            serde_json::json!({ "type": "assistant.turn_end", "data": { "content": "Hello" } }),
        );
        let (chunks, text) = feed(&[turn_start(), whole_message("Hello"), turn_end_with_text]);

        assert_eq!(chunks, vec!["Hello"]);
        assert_eq!(text, "Hello");
    }

    #[test]
    fn other_events_are_left_to_the_read_loop() {
        let mut text = ResponseText::new("Test");
        let mut chunks: Vec<String> = Vec::new();
        for event_type in [
            "session.idle",
            "session.error",
            "tool.execution_start",
            "assistant.reasoning",
        ] {
            let event = serde_json::json!({ "type": event_type, "data": { "content": "x" } });
            let handled = text.handle_event(event_type, &event, &mut |chunk: &str| {
                chunks.push(chunk.to_string())
            });
            assert!(!handled, "{event_type} must be left to the read loop");
        }
        assert!(chunks.is_empty());
        assert_eq!(text.len(), 0);
    }

    // ==================== #390: cleanup when session creation is dropped ====================

    fn route_table() -> Arc<RouteTable> {
        Arc::new(std::sync::RwLock::new(HashMap::new()))
    }

    fn has_route(routes: &RouteTable, session_id: &str) -> bool {
        routes.read().unwrap().contains_key(session_id)
    }

    #[tokio::test]
    async fn dropped_creation_clears_route_and_passed_tools() {
        // #390 path A: `create_session` is dropped while it waits for the
        // `setRequired` response of a session that may use only the passed
        // tools. The route goes away and the list stays, empty.
        let routes = route_table();
        let policies: PermissionPolicies = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn({
            let routes = Arc::clone(&routes);
            let policies = Arc::clone(&policies);
            async move {
                let session_id = "s".to_string();
                let (tx, _rx) = mpsc::unbounded_channel();
                routes.write().unwrap().insert(session_id.clone(), tx);
                let _guard = SessionRowsGuard::new(&routes, &policies, &session_id);
                register_passed_tools(&policies, &session_id, vec!["read_file".to_string()]);
                ready_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        ready_rx.await.unwrap();
        assert!(has_route(&routes, "s"));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        assert!(!has_route(&routes, "s"));
        assert_eq!(lookup_passed_tools(&policies, "s"), Some(vec![]));
    }

    #[tokio::test]
    async fn dropped_approve_all_creation_clears_route_without_adding_a_policy() {
        // #390 path A for the other kinds: dropped while waiting for the
        // `setApproveAll` response. The route goes away, and the session
        // keeps the default policy (no row is added).
        let routes = route_table();
        let policies: PermissionPolicies = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn({
            let routes = Arc::clone(&routes);
            let policies = Arc::clone(&policies);
            async move {
                let session_id = "s".to_string();
                let (tx, _rx) = mpsc::unbounded_channel();
                routes.write().unwrap().insert(session_id.clone(), tx);
                let _guard = SessionRowsGuard::new(&routes, &policies, &session_id);
                ready_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        ready_rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        assert!(!has_route(&routes, "s"));
        assert!(lookup_passed_tools(&policies, "s").is_none());
    }

    #[tokio::test]
    async fn disarmed_guard_leaves_rows_to_the_session_channel() {
        // After `create_session` has built the SessionChannel and disarmed
        // the guard, a drop of the task does not clean up: the channel's
        // Drop owns the cleanup from then on.
        let routes = route_table();
        let policies: PermissionPolicies = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn({
            let routes = Arc::clone(&routes);
            let policies = Arc::clone(&policies);
            async move {
                let session_id = "s".to_string();
                let (tx, _rx) = mpsc::unbounded_channel();
                routes.write().unwrap().insert(session_id.clone(), tx);
                let guard = SessionRowsGuard::new(&routes, &policies, &session_id);
                register_passed_tools(&policies, &session_id, vec!["read_file".to_string()]);
                guard.disarm();
                ready_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        ready_rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        assert!(has_route(&routes, "s"));
        assert_eq!(
            lookup_passed_tools(&policies, "s"),
            Some(vec!["read_file".to_string()])
        );
    }

    #[tokio::test]
    async fn dropped_creation_reclaims_pending_session_creation() {
        // #390 path B: `create_session` is dropped while it waits for the
        // `session.create` response, before the reader loop has taken the
        // pre-registered tx. The row goes away, so a late response finds no
        // tx and registers no route. Other calls' rows stay.
        let pending: Arc<PendingCreationTable> = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let (other_tx, _other_rx) = mpsc::unbounded_channel();
        pending.write().unwrap().insert(2, other_tx);
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn({
            let pending = Arc::clone(&pending);
            async move {
                let (tx, _rx) = mpsc::unbounded_channel();
                pending.write().unwrap().insert(1, tx);
                let _guard = PendingCreationGuard {
                    pending: &pending,
                    request_id: 1,
                };
                ready_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        ready_rx.await.unwrap();
        assert!(pending.read().unwrap().contains_key(&1));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        let pending = pending.read().unwrap();
        assert!(!pending.contains_key(&1));
        assert!(pending.contains_key(&2));
    }

    #[test]
    fn pending_creation_guard_is_a_no_op_once_the_reader_took_the_row() {
        // The reader loop removes the row before delivering the response;
        // dropping the guard afterwards changes nothing.
        let pending: PendingCreationTable = std::sync::RwLock::new(HashMap::new());
        let (other_tx, _other_rx) = mpsc::unbounded_channel();
        pending.write().unwrap().insert(2, other_tx);
        drop(PendingCreationGuard {
            pending: &pending,
            request_id: 1,
        });
        let pending = pending.read().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key(&2));
    }

    // ==================== write_frame ====================

    /// The test's own limit around each frame test, so a write that hangs
    /// fails the test instead of stopping `cargo test`.
    const FRAME_TEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// The capacity of the pipe the frame tests write into: small, so a
    /// large frame fits in neither the pipe nor the `BufWriter`.
    const PIPE_CAPACITY: usize = 64;

    /// The default capacity of `tokio::io::BufWriter` (8 KiB), which the
    /// router's writer has (`BufWriter::new` in `MessageRouter::spawn_internal`).
    const BUF_WRITER_CAPACITY: usize = 8 * 1024;

    /// `body` as the router frames it.
    fn frame(body: &[u8]) -> Vec<u8> {
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(body);
        frame
    }

    /// A frame body larger than the `BufWriter` and the pipe together, so
    /// writing it has to wait for the reader partway.
    fn large_body() -> Vec<u8> {
        vec![b'a'; BUF_WRITER_CAPACITY + PIPE_CAPACITY + 1024]
    }

    /// Poll `fut` once; `true` when it is still pending.
    async fn poll_once<F: std::future::Future + ?Sized>(fut: &mut std::pin::Pin<Box<F>>) -> bool {
        std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending())).await
    }

    /// Write frame `body` with `write_frame`, then shut the writer down while
    /// `server` reads everything, and return the bytes `server` read. The
    /// write and the read run together: the write is not awaited first.
    async fn write_and_read_all(
        writer: &Arc<Mutex<BufWriter<tokio::io::DuplexStream>>>,
        server: &mut tokio::io::DuplexStream,
        body: &[u8],
    ) -> Vec<u8> {
        let write = async {
            write_frame(writer, body).await.expect("writing the frame");
            writer.lock().await.shutdown().await.expect("shutting down");
        };
        let read = async {
            let mut bytes = Vec::new();
            server.read_to_end(&mut bytes).await.expect("reading");
            bytes
        };
        let ((), bytes) = tokio::join!(write, read);
        bytes
    }

    // A frame whose caller is dropped partway through writing it (the vote
    // deadline and the moderator's timeout drop such callers) is still
    // written to its last byte, so the next frame follows a whole frame and
    // the CLI reads the frame boundaries right.
    #[tokio::test]
    async fn write_frame_finishes_the_frame_of_a_caller_dropped_partway() {
        tokio::time::timeout(FRAME_TEST_LIMIT, async {
            let (client, mut server) = tokio::io::duplex(PIPE_CAPACITY);
            let writer = Arc::new(Mutex::new(BufWriter::new(client)));
            let body_a = large_body();
            let body_b = br#"{"frame":"b"}"#.to_vec();

            // Start writing frame A: it waits partway, the pipe being full.
            let mut write_a = Box::pin(write_frame(&writer, &body_a));
            assert!(
                poll_once(&mut write_a).await,
                "writing frame A did not wait"
            );
            // Let a write that runs apart from the caller fill the pipe too.
            tokio::task::yield_now().await;
            drop(write_a);

            let bytes = write_and_read_all(&writer, &mut server, &body_b).await;

            let mut expected = frame(&body_a);
            expected.extend_from_slice(&frame(&body_b));
            assert!(
                bytes == expected,
                "read {} bytes, expected frame A ({} bytes) then frame B ({} bytes)",
                bytes.len(),
                frame(&body_a).len(),
                frame(&body_b).len()
            );
        })
        .await
        .expect("the frame test did not finish within its limit");
    }

    // A frame whose caller is dropped while it waits for the writer is not
    // written at all: a request the caller gave up on does not reach the
    // CLI later.
    #[tokio::test]
    async fn write_frame_writes_nothing_for_a_caller_dropped_before_writing() {
        tokio::time::timeout(FRAME_TEST_LIMIT, async {
            let (client, mut server) = tokio::io::duplex(PIPE_CAPACITY);
            let writer = Arc::new(Mutex::new(BufWriter::new(client)));
            let body_a = large_body();
            let body_b = br#"{"frame":"b"}"#.to_vec();

            let held = writer.lock().await;
            let mut write_a = Box::pin(write_frame(&writer, &body_a));
            assert!(
                poll_once(&mut write_a).await,
                "writing frame A did not wait for the writer"
            );
            tokio::task::yield_now().await;
            drop(write_a);
            drop(held);

            let bytes = write_and_read_all(&writer, &mut server, &body_b).await;

            assert!(
                bytes == frame(&body_b),
                "read {} bytes, expected frame B only ({} bytes)",
                bytes.len(),
                frame(&body_b).len()
            );
        })
        .await
        .expect("the frame test did not finish within its limit");
    }

    // A write that fails while the caller waits returns the error to the
    // caller.
    #[tokio::test]
    async fn write_frame_returns_a_write_error_to_its_caller() {
        tokio::time::timeout(FRAME_TEST_LIMIT, async {
            let (client, server) = tokio::io::duplex(PIPE_CAPACITY);
            drop(server);
            let writer = Arc::new(Mutex::new(BufWriter::new(client)));

            let error = write_frame(&writer, br#"{"frame":"a"}"#)
                .await
                .expect_err("writing to a closed pipe succeeded");

            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        })
        .await
        .expect("the frame test did not finish within its limit");
    }
}
