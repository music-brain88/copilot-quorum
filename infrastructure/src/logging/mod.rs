//! Logging infrastructure — structured conversation logging.
//!
//! Provides [`JsonlConversationLogger`], a JSONL file writer that implements
//! the [`ConversationLogger`](quorum_application::ConversationLogger) port,
//! and the owner-only permission helpers for log directories and files
//! ([`prepare_log_dir`], [`create_private_log_file`] — #373).

mod jsonl_logger;
pub mod permissions;

pub use jsonl_logger::JsonlConversationLogger;
pub use permissions::{LogDirKind, LogDirOutcome, create_private_log_file, prepare_log_dir};
