//! SIGINT/SIGTERM receivers shared by the TUI entry points (#335).
//!
//! `TuiApp::run`, `run_headless` and `run_headless_until` call
//! [`ShutdownSignals::install`] *before* they open the `--listen` socket, so
//! a SIGINT or SIGTERM that arrives as soon as the socket is visible is never
//! handled by the default action (which would kill the process and leave the
//! socket file behind). The receivers are created once, outside the event
//! loop, so a signal delivered while the loop is busy is not lost.
//!
//! The receivers live in the entry point's stack frame: no background task
//! is spawned, and nothing keeps watching for signals after the entry point
//! returns.
//!
//! Known limit: a signal is only acted on when the event loop gets to it. If
//! the loop is blocked (the external editor is open), or the tokio runtime
//! cannot finish shutting down because a worker is blocked in a synchronous
//! wait (the `run_command` tool), the process exits after that work ends.

use std::io;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// Persistent SIGINT/SIGTERM receivers for one entry point.
pub(super) struct ShutdownSignals {
    sigterm: Signal,
    sigint: Signal,
}

impl ShutdownSignals {
    /// Register the signal handlers now. Call before opening the socket.
    pub(super) fn install() -> io::Result<Self> {
        Ok(Self {
            sigterm: signal(SignalKind::terminate())?,
            sigint: signal(SignalKind::interrupt())?,
        })
    }

    /// Resolves when SIGINT or SIGTERM has been received.
    pub(super) async fn recv(&mut self) -> Option<()> {
        tokio::select! {
            Some(()) = self.sigterm.recv() => Some(()),
            Some(()) = self.sigint.recv() => Some(()),
            else => None,
        }
    }
}
