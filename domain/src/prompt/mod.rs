//! Prompt domain
//!
//! Templates and utilities for generating prompts at each stage of the Quorum flow.

pub mod agent;
mod debate;
mod response_style;
mod review;
mod template;

pub use agent::AgentPromptTemplate;
pub use debate::DebatePromptTemplate;
pub use response_style::{
    RESPONSE_STYLE_MAX_CHARS, ResponseStylePromptTemplate, normalize_response_style,
};
pub use review::ReviewPromptTemplate;
pub use template::PromptTemplate;
