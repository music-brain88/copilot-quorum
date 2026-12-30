//! Infrastructure layer for copilot-quorum
//!
//! This crate contains adapters that implement the ports defined
//! in the application layer, including configuration file loading.

pub mod clipboard;
pub mod config;
pub mod context;
pub mod copilot;
pub mod logging;
pub mod providers;
pub mod reference;
#[cfg(feature = "scripting")]
pub mod scripting;
pub mod supervisor;
pub mod tools;

// Re-export commonly used types
pub use clipboard::{ArboardClipboard, FallbackClipboard, Osc52Clipboard};
pub use context::LocalContextLoader;
pub use copilot::{
    error::{CopilotError, Result},
    gateway::CopilotLlmGateway,
    router::MessageRouter,
    session::CopilotSession,
};
pub use logging::{
    JsonlConversationLogger, LogDirKind, LogDirOutcome, create_private_log_file, prepare_log_dir,
};
#[cfg(feature = "bedrock")]
pub use providers::bedrock::BedrockProviderAdapter;
pub use providers::{
    ProviderAdapter, ProviderKind, copilot_adapter::CopilotProviderAdapter, routing::RoutingGateway,
};
pub use reference::GitHubReferenceResolver;
#[cfg(feature = "scripting")]
pub use scripting::LuaScriptingEngine;
pub use supervisor::HerdrReporterAdapter;
pub use tools::{
    JsonSchemaToolConverter, LocalToolExecutor, default_tool_spec, read_only_tool_spec,
};
