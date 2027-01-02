//! Tool domain entities
//!
//! Core entities for the **Tool System**: definitions, invocations, and the
//! tool registry with alias resolution support.
//!
//! See the [module-level documentation](super) for an architectural overview.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Risk level of a tool operation, used by the **Quorum review system** to
/// determine whether multi-model consensus is required before execution.
///
/// This is the core safety mechanism in the agent's tool execution pipeline:
/// high-risk tools are reviewed by the Quorum before running, while low-risk
/// tools (including web tools) execute immediately.
///
/// # Risk Classification
///
/// | Level | Operations | Review |
/// |-------|-----------|--------|
/// | [`Low`](Self::Low) | `read_file`, `glob_search`, `grep_search`, `web_fetch`, `web_search` | Direct execution |
/// | [`High`](Self::High) | `write_file`, `run_command` | Quorum consensus required |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    /// Low risk — read-only operations that don't modify state.
    ///
    /// Includes file reads, searches, and web tools (`web_fetch`, `web_search`).
    Low,
    /// High risk — operations that modify the local environment.
    ///
    /// Requires [Quorum review](crate::quorum) before execution in Ensemble mode.
    High,
}

impl RiskLevel {
    pub fn as_str(&self) -> &str {
        match self {
            RiskLevel::Low => "low",
            RiskLevel::High => "high",
        }
    }

    pub fn requires_quorum(&self) -> bool {
        matches!(self, RiskLevel::High)
    }
}

// Read-only commands that are safe to execute without Quorum review.
//
// These commands only observe the environment — they don't modify files,
// install packages, or change system state.
//
// Commands that *can* mutate state depending on flags (e.g. `sed -i`,
// `awk -i inplace`) or execute arbitrary programs (`xargs`, `node`,
// `python`, `make`) are intentionally excluded — High risk with HiL
// review is the safer default for those.
//
// Commands are organized into `SAFE_COMMAND_CATEGORIES` by domain:
// filesystem, text processing, system info, git, Rust toolchain, package
// managers, and other dev tools.

/// File system (read-only)
const SAFE_FS_COMMANDS: &[&str] = &[
    "ls", "pwd", "echo", "cat", "head", "tail", "wc", "find", "which", "type", "file", "stat",
    "tree", "realpath", "dirname", "basename", "du", "df",
];

/// Text processing (pure filters — no in-place mutation)
const SAFE_TEXT_COMMANDS: &[&str] = &["grep", "rg", "sort", "uniq", "cut", "tr", "diff", "jq"];

/// System info
const SAFE_SYSINFO_COMMANDS: &[&str] = &["date", "env", "printenv", "uname", "whoami", "id"];

/// Git (read-only)
const SAFE_GIT_COMMANDS: &[&str] = &[
    "git status",
    "git log",
    "git diff",
    "git show",
    "git branch",
    "git remote",
    "git tag",
    "git stash list",
    "git rev-parse",
    "git grep",
];

/// Rust toolchain (build/check — no system mutation)
const SAFE_RUST_COMMANDS: &[&str] = &[
    "cargo check",
    "cargo test",
    "cargo build",
    "cargo clippy",
    "cargo fmt",
    "cargo doc",
    "cargo bench",
    "rustc",
    "rustup show",
];

/// Package info (read-only queries)
const SAFE_PACKAGE_COMMANDS: &[&str] = &["npm test", "pip list", "pip show"];

/// Other dev tools (build/check only)
const SAFE_DEVTOOL_COMMANDS: &[&str] = &["go build", "go test", "go vet"];

/// Shell no-ops (chain terminators like `... || true`)
const SAFE_SHELL_NOOP_COMMANDS: &[&str] = &["true", "false"];

/// All safe command categories combined.
const SAFE_COMMAND_CATEGORIES: &[&[&str]] = &[
    SAFE_FS_COMMANDS,
    SAFE_TEXT_COMMANDS,
    SAFE_SYSINFO_COMMANDS,
    SAFE_GIT_COMMANDS,
    SAFE_RUST_COMMANDS,
    SAFE_PACKAGE_COMMANDS,
    SAFE_DEVTOOL_COMMANDS,
    SAFE_SHELL_NOOP_COMMANDS,
];

/// Global flags that don't change a command's effect on the environment.
///
/// Ignored when matching against multi-word safe commands, so
/// `git --no-pager log` matches the `git log` allowlist entry. Flags that
/// take inline values (e.g. `git -c name=value`) must NOT be listed here —
/// they can alter what the command executes.
const NEUTRAL_FLAGS: &[&str] = &["--no-pager"];

/// Extract the base command from a shell command string.
///
/// Skips leading environment variable assignments (e.g. `RUST_LOG=debug cargo test` → `cargo`).
/// Returns the first token that doesn't contain `=`.
fn extract_base_command(cmd: &str) -> &str {
    let trimmed = cmd.trim();
    for token in trimmed.split_whitespace() {
        if token.contains('=') && !token.starts_with('-') {
            // Env var assignment like RUST_LOG=debug — skip
            continue;
        }
        return token;
    }
    trimmed
}

/// Strip leading env var assignments from a command string.
///
/// `RUST_LOG=debug CI=true cargo test` → `cargo test`
fn strip_env_prefix(cmd: &str) -> &str {
    let trimmed = cmd.trim();
    let mut rest = trimmed;
    for token in trimmed.split_whitespace() {
        if token.contains('=') && !token.starts_with('-') {
            // Skip env var — advance past it + trailing whitespace
            rest = rest[token.len()..].trim_start();
        } else {
            break;
        }
    }
    rest
}

/// Check if a single command segment (no pipes/chains) matches a safe command.
fn is_segment_safe(segment: &str) -> bool {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return true;
    }

    // Strip env var prefixes for accurate command matching
    let cmd = strip_env_prefix(trimmed);
    if cmd.is_empty() {
        return true;
    }

    let base = extract_base_command(cmd);

    // Normalize for multi-word matching (neutral flags like `--no-pager`
    // are dropped so `git --no-pager log` matches `git log`)
    let normalized = cmd
        .split_whitespace()
        .filter(|token| !NEUTRAL_FLAGS.contains(token))
        .collect::<Vec<_>>()
        .join(" ");

    // Check multi-word safe commands first (e.g. "git status", "cargo test")
    for &safe in SAFE_COMMAND_CATEGORIES.iter().flat_map(|c| c.iter()) {
        if safe.contains(' ') {
            if normalized.starts_with(safe) {
                return true;
            }
        } else if base == safe {
            return true;
        }
    }

    false
}

/// Split a command string on unquoted shell operators (`&&`, `||`, `|`, `;`, `&`).
///
/// Characters inside single or double quotes, or escaped with a backslash,
/// are never treated as operators — so regex alternation like
/// `--grep='a\|b'` or `git grep "A\|B"` stays inside one segment (#252).
///
/// Unclosed quotes are tolerated: the rest of the string joins the current
/// segment, which is then judged by the allowlist as usual.
fn split_unquoted_operators(cmd: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = cmd.chars().peekable();
    let mut in_single_quote = false;
    let mut in_double_quote = false;

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double_quote => {
                in_single_quote = !in_single_quote;
                current.push(c);
            }
            '"' if !in_single_quote => {
                in_double_quote = !in_double_quote;
                current.push(c);
            }
            // Backslash escapes the next char (except inside single quotes,
            // where it is a literal character)
            '\\' if !in_single_quote => {
                current.push(c);
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            '|' | '&' | ';' if !in_single_quote && !in_double_quote => {
                // `||` / `&&` are a single operator — consume the second char
                if (c == '|' || c == '&') && chars.peek() == Some(&c) {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    segments.push(current);
    segments
}

/// Classify the risk level of a shell command dynamically.
///
/// Analyzes the command string to determine if it's safe (read-only) or
/// potentially dangerous (modifies state). Used by [`ActionReviewer`] to
/// skip Quorum review for harmless `run_command` calls like `ls`, `pwd`,
/// `cargo test`, etc.
///
/// # Rules
///
/// - Output redirects (`>`, `>>`) → High (file write)
/// - Command substitution (`$()`, backticks) → High (unpredictable)
/// - `sudo` → High
/// - Operator chains (`|`, `||`, `&&`, `;`, `&`): High if any segment is unsafe.
///   Splitting is quote-aware — `|` inside quotes (e.g. regex alternation in
///   `git log --grep='a\|b'`) is not treated as a pipe (#252)
/// - Single command: Low if in the safe list, High otherwise
///
/// # Examples
///
/// ```
/// use quorum_domain::tool::entities::{classify_command_risk, RiskLevel};
///
/// assert_eq!(classify_command_risk("ls -la"), RiskLevel::Low);
/// assert_eq!(classify_command_risk("pwd"), RiskLevel::Low);
/// assert_eq!(classify_command_risk("cargo test --workspace"), RiskLevel::Low);
/// assert_eq!(classify_command_risk("RUST_LOG=debug cargo test"), RiskLevel::Low);
/// assert_eq!(classify_command_risk("rm -rf /"), RiskLevel::High);
/// assert_eq!(classify_command_risk("echo hello > file.txt"), RiskLevel::High);
/// ```
pub fn classify_command_risk(command: &str) -> RiskLevel {
    let trimmed = command.trim();

    // Empty command is safe (no-op)
    if trimmed.is_empty() {
        return RiskLevel::Low;
    }

    // Output redirection → file write → High
    // Check for > or >> but not inside quotes (simple heuristic)
    if trimmed.contains(" > ")
        || trimmed.contains(" >> ")
        || trimmed.ends_with('>')
        || trimmed.contains(">>")
    {
        return RiskLevel::High;
    }

    // Command substitution → unpredictable → High
    if trimmed.contains("$(") || trimmed.contains('`') {
        return RiskLevel::High;
    }

    // sudo → always High
    if trimmed.starts_with("sudo ") || trimmed.contains(" sudo ") {
        return RiskLevel::High;
    }

    // Split on unquoted operators (&&, ||, |, ;, &) — every segment must be safe
    for segment in split_unquoted_operators(trimmed) {
        if !is_segment_safe(&segment) {
            return RiskLevel::High;
        }
    }

    RiskLevel::Low
}

impl std::fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Definition of a tool that can be used by the agent.
///
/// Each tool is registered in [`ToolSpec`] with a unique canonical name, a set of
/// typed parameters, and a [`RiskLevel`] that governs Quorum review requirements.
///
/// Tool definitions are created in the infrastructure layer (e.g. `file::read_file_definition()`,
/// `web::web_fetch_definition()`) and registered via [`ToolSpec::register`].
///
/// # Examples
///
/// ```
/// use quorum_domain::tool::entities::{ToolDefinition, ToolParameter, RiskLevel};
///
/// let tool = ToolDefinition::new("web_fetch", "Fetch a web page", RiskLevel::Low)
///     .with_parameter(ToolParameter::new("url", "The URL to fetch", true).with_type("string"))
///     .with_parameter(ToolParameter::new("max_length", "Max output bytes", false).with_type("number"));
///
/// assert!(!tool.is_high_risk());
/// assert_eq!(tool.parameters.len(), 2);
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Unique name of the tool (e.g., "read_file")
    pub name: String,
    /// Human-readable description
    pub description: String,
    /// Risk level of this tool
    pub risk_level: RiskLevel,
    /// Parameter specifications
    pub parameters: Vec<ToolParameter>,
    /// The review-read mark (#402): set only by
    /// [`Self::with_review_read_mark`]. Never serialized nor deserialized,
    /// so a definition read from outside never carries it.
    #[serde(skip)]
    review_read_mark: Option<ReviewReadMark>,
}

/// An argument that the record of a call in a review vote's tool report
/// ([`ToolCallRecord`](crate::quorum::ToolCallRecord), #396) can keep: one
/// variant per argument field of the record (#402).
///
/// A [`ReviewReadMark`] names the arguments of its tool's calls that the
/// record keeps, so a mark cannot name an argument the record has no field
/// for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordedToolArg {
    /// `path`, kept as a string
    Path,
    /// `pattern`, kept as a string
    Pattern,
    /// `base_dir`, kept as a string
    BaseDir,
    /// `file_pattern`, kept as a string
    FilePattern,
    /// `offset`, kept as an integer
    Offset,
    /// `limit`, kept as an integer
    Limit,
}

impl RecordedToolArg {
    /// The name a tool call passes the argument under, which is also the
    /// name of its field in the record's JSON
    pub fn name(self) -> &'static str {
        match self {
            RecordedToolArg::Path => "path",
            RecordedToolArg::Pattern => "pattern",
            RecordedToolArg::BaseDir => "base_dir",
            RecordedToolArg::FilePattern => "file_pattern",
            RecordedToolArg::Offset => "offset",
            RecordedToolArg::Limit => "limit",
        }
    }
}

/// The mark of a read-only tool that may be given to the voting models of a
/// headless `review` with read tools (`review.tools = read`, #402).
///
/// A vote is given every tool of the executor's [`ToolSpec`] that carries
/// this mark, in the order the spec registered them. The mark also names
/// the arguments of the tool's calls that the vote's tool report keeps, so
/// marking a tool cannot leave them out.
///
/// Only code can mark a tool, by calling
/// [`ToolDefinition::with_review_read_mark`]: the mark is not serialized,
/// and a Lua tool (`quorum.tools.register`) has no way to carry it. The
/// review refuses a marked tool whose risk level is
/// [`High`](RiskLevel::High), since the vote loop runs a given tool without
/// looking at its risk level or asking anyone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReadMark {
    recorded_args: Vec<RecordedToolArg>,
}

impl ReviewReadMark {
    /// The arguments of the tool's calls that a vote's tool report keeps
    pub fn recorded_args(&self) -> &[RecordedToolArg] {
        &self.recorded_args
    }
}

/// Parameter specification for a tool
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolParameter {
    /// Parameter name
    pub name: String,
    /// Parameter description
    pub description: String,
    /// Whether this parameter is required
    pub required: bool,
    /// Parameter type hint (e.g., "string", "path", "number")
    pub param_type: String,
}

impl ToolDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        risk_level: RiskLevel,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            risk_level,
            parameters: Vec::new(),
            review_read_mark: None,
        }
    }

    pub fn with_parameter(mut self, param: ToolParameter) -> Self {
        self.parameters.push(param);
        self
    }

    /// Mark this tool as one that a vote of a headless `review` with read
    /// tools is given (#402), keeping `recorded_args` of each of its calls
    /// in the vote's tool report. See [`ReviewReadMark`].
    pub fn with_review_read_mark(mut self, recorded_args: &[RecordedToolArg]) -> Self {
        self.review_read_mark = Some(ReviewReadMark {
            recorded_args: recorded_args.to_vec(),
        });
        self
    }

    /// The review-read mark of this tool, if it has one (#402)
    pub fn review_read_mark(&self) -> Option<&ReviewReadMark> {
        self.review_read_mark.as_ref()
    }

    pub fn is_high_risk(&self) -> bool {
        self.risk_level.requires_quorum()
    }
}

impl ToolParameter {
    pub fn new(name: impl Into<String>, description: impl Into<String>, required: bool) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            required,
            param_type: "string".to_string(),
        }
    }

    pub fn with_type(mut self, param_type: impl Into<String>) -> Self {
        self.param_type = param_type.into();
        self
    }
}

/// Registry of available tools.
///
/// `ToolSpec` stores [`ToolDefinition`]s by canonical name, in the order
/// they were registered (#402): every iterator returns them in that order.
/// Tools are passed to the LLM via the Native Tool Use API, which enforces
/// valid tool names — no alias resolution needed.
///
/// # Examples
///
/// ```
/// use quorum_domain::tool::entities::{ToolSpec, ToolDefinition, RiskLevel};
///
/// let spec = ToolSpec::new()
///     .register(ToolDefinition::new("run_command", "Run a shell command", RiskLevel::High));
///
/// assert!(spec.get("run_command").is_some());
/// assert_eq!(spec.tool_count(), 1);
/// ```
#[derive(Debug, Clone, Default)]
pub struct ToolSpec {
    /// In registration order; names are unique (see [`Self::register`])
    tools: Vec<ToolDefinition>,
}

impl ToolSpec {
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    /// Register a tool definition by its canonical name.
    ///
    /// This is the primary way to populate the tool registry. Tool definitions
    /// are typically created in the infrastructure layer and registered at startup.
    ///
    /// Registering a name again replaces its definition (the new one, with
    /// its own review-read mark or none) and keeps the position of the first
    /// registration (#402).
    pub fn register(mut self, tool: ToolDefinition) -> Self {
        match self.tools.iter_mut().find(|t| t.name == tool.name) {
            Some(slot) => *slot = tool,
            None => self.tools.push(tool),
        }
        self
    }

    /// Get a [`ToolDefinition`] by canonical name.
    pub fn get(&self, name: &str) -> Option<&ToolDefinition> {
        self.tools.iter().find(|t| t.name == name)
    }

    /// Iterate over all registered tool definitions, in registration order.
    pub fn all(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.tools.iter()
    }

    /// Iterate over all registered canonical tool names, in registration order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|t| t.name.as_str())
    }

    /// Iterate over tools that require Quorum review ([`RiskLevel::High`]),
    /// in registration order.
    pub fn high_risk_tools(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.tools.iter().filter(|t| t.is_high_risk())
    }

    /// Iterate over tools that execute directly without review
    /// ([`RiskLevel::Low`]), in registration order.
    pub fn low_risk_tools(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.tools.iter().filter(|t| !t.is_high_risk())
    }

    /// Get the number of registered tools.
    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }
}

/// A request to invoke a tool, extracted from an LLM response.
///
/// `ToolCall` is extracted from [`LlmResponse::tool_calls()`] via the
/// Native Tool Use API. The API guarantees valid tool names.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Name of the tool to call (canonical name, guaranteed valid by the API).
    pub tool_name: String,
    /// Arguments passed to the tool, validated against [`ToolDefinition::parameters`].
    pub arguments: HashMap<String, serde_json::Value>,
    /// Optional reasoning for why this tool is being called.
    ///
    /// Used for Quorum review context — reviewers can see *why* the agent
    /// chose this tool, improving consensus quality.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// API-assigned tool use ID for Native Tool Use.
    ///
    /// Set when the tool call originates from a Native API response
    /// (e.g. Anthropic `tool_use` content block). Used to correlate
    /// tool results back to the original request via `send_tool_results()`.
    ///
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
}

impl ToolCall {
    pub fn new(tool_name: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            arguments: HashMap::new(),
            reasoning: None,
            native_id: None,
        }
    }

    /// Create a tool call from a Native Tool Use API response.
    ///
    /// The `id` is the API-assigned identifier used to correlate tool results
    /// back to this request. The `name` is guaranteed valid by the API.
    pub fn from_native(
        id: impl Into<String>,
        name: impl Into<String>,
        input: HashMap<String, serde_json::Value>,
    ) -> Self {
        Self {
            tool_name: name.into(),
            arguments: input,
            reasoning: None,
            native_id: Some(id.into()),
        }
    }

    pub fn with_arg(mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.arguments.insert(key.into(), value.into());
        self
    }

    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning = Some(reasoning.into());
        self
    }

    /// Get a string argument
    pub fn get_string(&self, key: &str) -> Option<&str> {
        self.arguments.get(key).and_then(|v| v.as_str())
    }

    /// Get a required string argument or return an error message
    pub fn require_string(&self, key: &str) -> Result<&str, String> {
        self.get_string(key)
            .ok_or_else(|| format!("Missing required argument: {}", key))
    }

    /// Get an optional i64 argument
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.arguments.get(key).and_then(|v| v.as_i64())
    }

    /// Get an optional bool argument
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.arguments.get(key).and_then(|v| v.as_bool())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_risk_level() {
        assert!(!RiskLevel::Low.requires_quorum());
        assert!(RiskLevel::High.requires_quorum());
    }

    #[test]
    fn test_tool_definition() {
        let tool = ToolDefinition::new("read_file", "Read file contents", RiskLevel::Low)
            .with_parameter(
                ToolParameter::new("path", "File path to read", true).with_type("path"),
            );

        assert_eq!(tool.name, "read_file");
        assert!(!tool.is_high_risk());
        assert_eq!(tool.parameters.len(), 1);
        assert_eq!(tool.parameters[0].name, "path");
    }

    #[test]
    fn test_tool_spec() {
        let spec = ToolSpec::new()
            .register(ToolDefinition::new(
                "read_file",
                "Read file",
                RiskLevel::Low,
            ))
            .register(ToolDefinition::new(
                "write_file",
                "Write file",
                RiskLevel::High,
            ));

        assert!(spec.get("read_file").is_some());
        assert!(spec.get("write_file").is_some());
        assert!(spec.get("unknown").is_none());

        assert_eq!(spec.high_risk_tools().count(), 1);
        assert_eq!(spec.low_risk_tools().count(), 1);
    }

    #[test]
    fn test_tool_call() {
        let call = ToolCall::new("read_file")
            .with_arg("path", "/test/file.txt")
            .with_reasoning("Need to read the config");

        assert_eq!(call.tool_name, "read_file");
        assert_eq!(call.get_string("path"), Some("/test/file.txt"));
        assert_eq!(call.require_string("path").unwrap(), "/test/file.txt");
        assert!(call.require_string("missing").is_err());
        assert_eq!(call.native_id, None);
    }

    #[test]
    fn test_tool_call_from_native() {
        let input: HashMap<String, serde_json::Value> =
            [("path".to_string(), serde_json::json!("/src/main.rs"))]
                .into_iter()
                .collect();

        let call = ToolCall::from_native("toolu_abc123", "read_file", input);

        assert_eq!(call.tool_name, "read_file");
        assert_eq!(call.native_id, Some("toolu_abc123".to_string()));
        assert_eq!(call.get_string("path"), Some("/src/main.rs"));
        assert_eq!(call.reasoning, None);
    }

    #[test]
    fn test_tool_count() {
        let spec = ToolSpec::new()
            .register(ToolDefinition::new("a", "Tool A", RiskLevel::Low))
            .register(ToolDefinition::new("b", "Tool B", RiskLevel::High));
        assert_eq!(spec.tool_count(), 2);
    }

    /// Ten names out of alphabetical order, so a spec that forgot the
    /// registration order is very unlikely to return them in this order.
    const TEN_NAMES: [&str; 10] = [
        "zeta", "alpha", "mu", "beta", "omega", "gamma", "kappa", "delta", "sigma", "epsilon",
    ];

    /// A spec of `names` in that order, every other one `High` (from the
    /// second on), each described as "first".
    fn spec_of(names: &[&str]) -> ToolSpec {
        names
            .iter()
            .enumerate()
            .fold(ToolSpec::new(), |spec, (i, name)| {
                let risk = if i % 2 == 0 {
                    RiskLevel::Low
                } else {
                    RiskLevel::High
                };
                spec.register(ToolDefinition::new(*name, "first", risk))
            })
    }

    // #402: every iterator of the spec returns its tools in the order they
    // were registered, not in the order of their names or of a hash.
    #[test]
    fn test_tool_spec_keeps_registration_order() {
        let names = TEN_NAMES;
        let spec = spec_of(&names);

        assert_eq!(spec.names().collect::<Vec<_>>(), names);
        assert_eq!(
            spec.all().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            names
        );
        assert_eq!(
            spec.low_risk_tools()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["zeta", "mu", "omega", "kappa", "sigma"]
        );
        assert_eq!(
            spec.high_risk_tools()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "beta", "gamma", "delta", "epsilon"]
        );
    }

    // #402: registering a name again replaces its definition and keeps the
    // position of the first registration.
    #[test]
    fn test_tool_spec_register_again_replaces_in_place() {
        let spec =
            spec_of(&TEN_NAMES).register(ToolDefinition::new("mu", "second", RiskLevel::High));

        assert_eq!(spec.tool_count(), 10);
        assert_eq!(spec.names().collect::<Vec<_>>(), TEN_NAMES);
        let mu = spec.get("mu").unwrap();
        assert_eq!(mu.description, "second");
        assert_eq!(mu.risk_level, RiskLevel::High);
    }

    // #402: a definition has no review-read mark unless the builder method
    // gives it one, and the mark keeps the arguments it names in order.
    #[test]
    fn test_review_read_mark_is_given_only_by_the_builder() {
        let plain = ToolDefinition::new("read_file", "Read file", RiskLevel::Low).with_parameter(
            ToolParameter::new("path", "File path to read", true).with_type("path"),
        );
        assert!(plain.review_read_mark().is_none());

        let marked = plain.with_review_read_mark(&[
            RecordedToolArg::Path,
            RecordedToolArg::Offset,
            RecordedToolArg::Limit,
        ]);
        let mark = marked
            .review_read_mark()
            .expect("the builder gives the mark");
        assert_eq!(
            mark.recorded_args(),
            &[
                RecordedToolArg::Path,
                RecordedToolArg::Offset,
                RecordedToolArg::Limit
            ]
        );
        // The rest of the definition is unchanged.
        assert_eq!(marked.name, "read_file");
        assert_eq!(marked.parameters.len(), 1);
    }

    // #402: the mark is neither serialized nor read back, so a definition
    // read from outside never carries it, whatever its input says.
    #[test]
    fn test_review_read_mark_is_never_serialized_or_deserialized() {
        let marked = ToolDefinition::new("read_file", "Read file", RiskLevel::Low)
            .with_review_read_mark(&[RecordedToolArg::Path]);
        let json = serde_json::to_value(&marked).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "read_file",
                "description": "Read file",
                "risk_level": "low",
                "parameters": []
            })
        );
        let back: ToolDefinition = serde_json::from_value(json).unwrap();
        assert!(back.review_read_mark().is_none());

        let input = serde_json::json!({
            "name": "run_command",
            "description": "Run a command",
            "risk_level": "low",
            "parameters": [],
            "review_read_mark": {"recorded_args": ["path"]},
            "review_read": true
        });
        let read: ToolDefinition = serde_json::from_value(input).unwrap();
        assert!(read.review_read_mark().is_none());
    }

    // #402: each argument a record can keep has the name a tool call passes
    // it under.
    #[test]
    fn test_recorded_tool_arg_names() {
        assert_eq!(RecordedToolArg::Path.name(), "path");
        assert_eq!(RecordedToolArg::Pattern.name(), "pattern");
        assert_eq!(RecordedToolArg::BaseDir.name(), "base_dir");
        assert_eq!(RecordedToolArg::FilePattern.name(), "file_pattern");
        assert_eq!(RecordedToolArg::Offset.name(), "offset");
        assert_eq!(RecordedToolArg::Limit.name(), "limit");
    }

    // ==================== classify_command_risk Tests ====================

    #[test]
    fn test_classify_safe_simple_commands() {
        assert_eq!(classify_command_risk("ls"), RiskLevel::Low);
        assert_eq!(classify_command_risk("ls -la"), RiskLevel::Low);
        assert_eq!(classify_command_risk("pwd"), RiskLevel::Low);
        assert_eq!(classify_command_risk("echo hello"), RiskLevel::Low);
        assert_eq!(classify_command_risk("cat README.md"), RiskLevel::Low);
        assert_eq!(classify_command_risk("head -n 10 file.txt"), RiskLevel::Low);
        assert_eq!(classify_command_risk("wc -l src/*.rs"), RiskLevel::Low);
        assert_eq!(classify_command_risk("which cargo"), RiskLevel::Low);
        assert_eq!(classify_command_risk("date"), RiskLevel::Low);
        assert_eq!(classify_command_risk("whoami"), RiskLevel::Low);
    }

    #[test]
    fn test_classify_safe_git_commands() {
        assert_eq!(classify_command_risk("git status"), RiskLevel::Low);
        assert_eq!(
            classify_command_risk("git log --oneline -10"),
            RiskLevel::Low
        );
        assert_eq!(classify_command_risk("git diff HEAD~1"), RiskLevel::Low);
        assert_eq!(classify_command_risk("git show HEAD"), RiskLevel::Low);
        assert_eq!(classify_command_risk("git branch -a"), RiskLevel::Low);
        assert_eq!(classify_command_risk("git remote -v"), RiskLevel::Low);
    }

    #[test]
    fn test_classify_safe_cargo_commands() {
        assert_eq!(
            classify_command_risk("cargo test --workspace"),
            RiskLevel::Low
        );
        assert_eq!(classify_command_risk("cargo build"), RiskLevel::Low);
        assert_eq!(classify_command_risk("cargo check"), RiskLevel::Low);
        assert_eq!(
            classify_command_risk("cargo clippy -- -D warnings"),
            RiskLevel::Low
        );
        assert_eq!(classify_command_risk("cargo fmt --check"), RiskLevel::Low);
    }

    #[test]
    fn test_classify_safe_with_env_vars() {
        assert_eq!(
            classify_command_risk("RUST_LOG=debug cargo test"),
            RiskLevel::Low
        );
        assert_eq!(classify_command_risk("CI=true cargo build"), RiskLevel::Low);
        assert_eq!(
            classify_command_risk("FOO=bar BAZ=qux echo hello"),
            RiskLevel::Low
        );
    }

    #[test]
    fn test_classify_safe_pipe_chains() {
        assert_eq!(classify_command_risk("ls -la | grep .rs"), RiskLevel::Low);
        assert_eq!(
            classify_command_risk("cat file.txt | wc -l"),
            RiskLevel::Low
        );
        assert_eq!(
            classify_command_risk("git log --oneline | head -5"),
            RiskLevel::Low
        );
    }

    #[test]
    fn test_classify_safe_and_chains() {
        assert_eq!(classify_command_risk("ls && pwd"), RiskLevel::Low);
        assert_eq!(
            classify_command_risk("cargo check && cargo test"),
            RiskLevel::Low
        );
    }

    #[test]
    fn test_classify_safe_semicolon_chains() {
        assert_eq!(classify_command_risk("ls; pwd; date"), RiskLevel::Low);
    }

    #[test]
    fn test_classify_quoted_pipe_is_not_a_separator() {
        // #252: `\|` inside quotes is regex alternation, not a pipe
        assert_eq!(
            classify_command_risk("git log --grep='\\(#241\\|issue 241\\|241\\)' -n 50"),
            RiskLevel::Low
        );
        assert_eq!(
            classify_command_risk("git grep -n \"OSC 52\\|osc52\" -- presentation"),
            RiskLevel::Low
        );
        assert_eq!(classify_command_risk("echo 'a|b;c&&d'"), RiskLevel::Low);
    }

    #[test]
    fn test_classify_issue_252_reproduction_commands() {
        // Task 2 from #252
        assert_eq!(
            classify_command_risk(
                "git --no-pager branch -a --list '*241*' && git --no-pager log --oneline --decorate --all --grep='\\(#241\\|issue 241\\|241\\)' -n 50"
            ),
            RiskLevel::Low
        );
        // Task 4 from #252
        assert_eq!(
            classify_command_risk(
                "cargo test -p quorum-presentation test_yank_prefix_yy && cargo test -p quorum-presentation test_shift_y_yanks_last_assistant && cargo test -p quorum-presentation test_ctrl_w_cycles_focus && git --no-pager grep -n \"OSC 52\\|osc52\" -- presentation application infrastructure || true"
            ),
            RiskLevel::Low
        );
    }

    #[test]
    fn test_classify_no_pager_flag_is_neutral() {
        assert_eq!(
            classify_command_risk("git --no-pager log --oneline"),
            RiskLevel::Low
        );
        assert_eq!(classify_command_risk("git --no-pager diff"), RiskLevel::Low);
        // `-c name=value` can inject config (pager, fsmonitor) — must stay High
        assert_eq!(
            classify_command_risk("git -c core.pager=evil log"),
            RiskLevel::High
        );
        assert_eq!(
            classify_command_risk("git -ccore.pager=evil log"),
            RiskLevel::High
        );
    }

    #[test]
    fn test_classify_logical_or_chains() {
        assert_eq!(classify_command_risk("cargo test || true"), RiskLevel::Low);
        assert_eq!(classify_command_risk("ls || rm -rf /"), RiskLevel::High);
    }

    #[test]
    fn test_classify_unquoted_operators_still_split() {
        // Real pipes/chains (unquoted) are still enforced
        assert_eq!(classify_command_risk("echo foo | sh"), RiskLevel::High);
        assert_eq!(classify_command_risk("ls|grep foo"), RiskLevel::Low);
        assert_eq!(classify_command_risk("ls|sh"), RiskLevel::High);
        // Background `&` is a separator too (previously unhandled)
        assert_eq!(classify_command_risk("ls & rm file.txt"), RiskLevel::High);
    }

    #[test]
    fn test_classify_unclosed_quote_falls_back_to_allowlist() {
        assert_eq!(classify_command_risk("echo 'abc"), RiskLevel::Low);
        assert_eq!(classify_command_risk("rm 'abc"), RiskLevel::High);
    }

    #[test]
    fn test_split_unquoted_operators() {
        assert_eq!(
            split_unquoted_operators("ls && pwd; date | wc -l"),
            vec!["ls ", " pwd", " date ", " wc -l"]
        );
        assert_eq!(
            split_unquoted_operators("git log --grep='a\\|b' || true"),
            vec!["git log --grep='a\\|b' ", " true"]
        );
        assert_eq!(
            split_unquoted_operators("grep \"a|b\" file"),
            vec!["grep \"a|b\" file"]
        );
    }

    #[test]
    fn test_classify_dangerous_commands() {
        assert_eq!(classify_command_risk("rm -rf /"), RiskLevel::High);
        assert_eq!(classify_command_risk("rm file.txt"), RiskLevel::High);
        assert_eq!(classify_command_risk("mv a.txt b.txt"), RiskLevel::High);
        assert_eq!(classify_command_risk("cp -r src/ backup/"), RiskLevel::High);
        assert_eq!(
            classify_command_risk("chmod 777 script.sh"),
            RiskLevel::High
        );
        assert_eq!(
            classify_command_risk("curl https://example.com | sh"),
            RiskLevel::High
        );
        assert_eq!(classify_command_risk("npm install"), RiskLevel::High);
        assert_eq!(
            classify_command_risk("pip install requests"),
            RiskLevel::High
        );
    }

    #[test]
    fn test_classify_redirect_is_high() {
        assert_eq!(
            classify_command_risk("echo hello > file.txt"),
            RiskLevel::High
        );
        assert_eq!(
            classify_command_risk("echo hello >> file.txt"),
            RiskLevel::High
        );
    }

    #[test]
    fn test_classify_command_substitution_is_high() {
        assert_eq!(classify_command_risk("echo $(whoami)"), RiskLevel::High);
        assert_eq!(classify_command_risk("echo `date`"), RiskLevel::High);
    }

    #[test]
    fn test_classify_sudo_is_high() {
        assert_eq!(classify_command_risk("sudo rm -rf /"), RiskLevel::High);
        assert_eq!(classify_command_risk("sudo apt install"), RiskLevel::High);
    }

    #[test]
    fn test_classify_mixed_chain_with_unsafe() {
        // One unsafe segment makes the whole chain High
        assert_eq!(classify_command_risk("ls && rm file.txt"), RiskLevel::High);
        assert_eq!(
            classify_command_risk("pwd; curl http://evil.com"),
            RiskLevel::High
        );
    }

    #[test]
    fn test_classify_empty_command() {
        assert_eq!(classify_command_risk(""), RiskLevel::Low);
        assert_eq!(classify_command_risk("   "), RiskLevel::Low);
    }

    #[test]
    fn test_extract_base_command_simple() {
        assert_eq!(extract_base_command("ls -la"), "ls");
        assert_eq!(extract_base_command("cargo test"), "cargo");
        assert_eq!(extract_base_command("  pwd  "), "pwd");
    }

    #[test]
    fn test_extract_base_command_with_env_prefix() {
        assert_eq!(extract_base_command("RUST_LOG=debug cargo test"), "cargo");
        assert_eq!(extract_base_command("FOO=bar BAZ=qux echo hello"), "echo");
    }

    #[test]
    fn test_classify_git_write_commands_are_high() {
        // These are not in the safe list
        assert_eq!(classify_command_risk("git push"), RiskLevel::High);
        assert_eq!(
            classify_command_risk("git commit -m 'test'"),
            RiskLevel::High
        );
        assert_eq!(
            classify_command_risk("git checkout -b new-branch"),
            RiskLevel::High
        );
        assert_eq!(classify_command_risk("git reset --hard"), RiskLevel::High);
    }

    #[test]
    fn test_classify_mutable_text_tools_are_high() {
        // sed/awk can modify files with -i; xargs runs arbitrary commands
        assert_eq!(
            classify_command_risk("sed -i 's/foo/bar/' file.txt"),
            RiskLevel::High
        );
        assert_eq!(
            classify_command_risk("awk '{print}' file.txt"),
            RiskLevel::High
        );
        assert_eq!(classify_command_risk("xargs rm"), RiskLevel::High);
    }

    #[test]
    fn test_classify_script_runners_are_high() {
        // node/python/make can execute arbitrary code
        assert_eq!(classify_command_risk("node script.js"), RiskLevel::High);
        assert_eq!(classify_command_risk("python script.py"), RiskLevel::High);
        assert_eq!(
            classify_command_risk("python3 -c 'import os'"),
            RiskLevel::High
        );
        assert_eq!(classify_command_risk("npx some-tool"), RiskLevel::High);
        assert_eq!(classify_command_risk("make"), RiskLevel::High);
        assert_eq!(classify_command_risk("yarn build"), RiskLevel::High);
    }
}
