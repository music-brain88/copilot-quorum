//! Signal-driven shutdown shared by the TUI entry points (#335).
//!
//! `TuiApp::run`, `run_headless` and `run_headless_until` all install
//! [`ShutdownSignals`] *before* they open the `--listen` socket, so a SIGINT
//! or SIGTERM that arrives as soon as the socket is visible is never handled
//! by the default action (which would kill the process and leave the socket
//! file behind). The receivers are created once, outside the event loop, so
//! a signal delivered while the loop is busy is not lost.
//!
//! On the first signal the event loop is told to leave (via
//! [`ShutdownSignals::recv`]) and a watchdog thread starts. Normally the loop
//! returns within milliseconds, the [`ShutdownGuard`] removes the socket, the
//! terminal is restored and the process exits. Two situations keep that from
//! happening:
//!
//! - The event loop itself is blocked, e.g. while the external editor runs
//!   (`run_editor` waits synchronously for it).
//! - The loop has returned, but the tokio runtime cannot finish shutting down
//!   because a worker thread is blocked in a synchronous wait, e.g. the
//!   `run_command` tool waiting for its child process.
//!
//! Before #335 a SIGTERM killed the process immediately in both cases. To not
//! make them worse, the watchdog performs the cleanup itself after
//! [`FORCE_EXIT_AFTER`] — restore the terminal if the TUI still owns it,
//! remove the socket file — and calls `std::process::exit(128 + signal)`.

use super::remote::SocketGuard;
use crossterm::{
    event::{DisableMouseCapture, PopKeyboardEnhancementFlags},
    execute,
    terminal::{LeaveAlternateScreen, disable_raw_mode},
};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

/// How long after the first signal the watchdog stops waiting for the normal
/// shutdown path and exits the process itself.
pub(super) const FORCE_EXIT_AFTER: Duration = Duration::from_millis(1500);

/// POSIX signal numbers (same on Linux and macOS), used for the exit code.
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

/// What the watchdog needs to clean up if the normal path does not finish.
#[derive(Debug, Default)]
pub(super) struct ShutdownState {
    socket: Mutex<Option<SocketGuard>>,
    terminal_active: AtomicBool,
    keyboard_enhanced: AtomicBool,
}

impl ShutdownState {
    /// Hand the `--listen` socket's guard over; it is dropped (removing the
    /// file) by [`Self::remove_socket`], whichever side gets there first.
    pub(super) fn set_socket(&self, guard: SocketGuard) {
        *self.lock_socket() = Some(guard);
    }

    /// Remove the socket file now (idempotent).
    pub(super) fn remove_socket(&self) {
        let guard = self.lock_socket().take();
        drop(guard);
    }

    /// The TUI put the terminal into raw mode / the alternate screen.
    pub(super) fn terminal_entered(&self, keyboard_enhanced: bool) {
        self.keyboard_enhanced
            .store(keyboard_enhanced, Ordering::SeqCst);
        self.terminal_active.store(true, Ordering::SeqCst);
    }

    /// The TUI is about to hand the terminal back (normal exit, or suspend
    /// for the external editor). Returns whether it still owned it, so that
    /// exactly one of the TUI and the watchdog restores it.
    pub(super) fn terminal_left(&self) -> bool {
        self.terminal_active.swap(false, Ordering::SeqCst)
    }

    fn lock_socket(&self) -> std::sync::MutexGuard<'_, Option<SocketGuard>> {
        self.socket.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The watchdog's cleanup: terminal first (so the user gets a usable
    /// shell back), then the socket file.
    fn force_cleanup(&self) {
        if self.terminal_left() {
            let _ = disable_raw_mode();
            let mut out = io::stdout();
            if self.keyboard_enhanced.load(Ordering::SeqCst) {
                let _ = execute!(out, PopKeyboardEnhancementFlags);
            }
            let _ = execute!(
                out,
                LeaveAlternateScreen,
                DisableMouseCapture,
                crossterm::cursor::Show
            );
        }
        self.remove_socket();
    }
}

/// Removes the socket file when the entry point returns, whichever way it
/// returns (`:qa`, a signal, or an error propagated with `?`).
pub(super) struct ShutdownGuard(Arc<ShutdownState>);

impl ShutdownGuard {
    pub(super) fn new(state: Arc<ShutdownState>) -> Self {
        Self(state)
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.0.remove_socket();
    }
}

/// Persistent SIGINT/SIGTERM receivers plus the force-exit watchdog.
pub(super) struct ShutdownSignals {
    rx: mpsc::UnboundedReceiver<i32>,
}

impl ShutdownSignals {
    /// Register the signal handlers now and watch them on a background task.
    ///
    /// Must be called before the socket is opened, and before raw mode.
    pub(super) fn install(state: Arc<ShutdownState>) -> io::Result<Self> {
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;
        let (tx, rx) = mpsc::unbounded_channel();

        tokio::spawn(async move {
            let signo = tokio::select! {
                Some(()) = sigterm.recv() => SIGTERM,
                Some(()) = sigint.recv() => SIGINT,
                else => return,
            };
            let _ = tx.send(signo);
            // A plain OS thread, so it runs even if every tokio worker is
            // stuck in a synchronous wait.
            let _ = std::thread::Builder::new()
                .name("quorum-shutdown-watchdog".into())
                .spawn(move || {
                    std::thread::sleep(FORCE_EXIT_AFTER);
                    state.force_cleanup();
                    std::process::exit(128 + signo);
                });
        });

        Ok(Self { rx })
    }

    /// Resolves when SIGINT or SIGTERM has been received.
    pub(super) async fn recv(&mut self) -> Option<i32> {
        self.rx.recv().await
    }
}
