//! TUI application — main loop with Actor pattern
//!
//! Architecture:
//! ```text
//! TuiApp (select! loop)                 controller_task (tokio::spawn)
//!   ├─ crossterm EventStream              ├─ cmd_rx.recv()
//!   ├─ ui_rx (UiEvent from controller)    ├─ controller.handle_command()
//!   ├─ tui_rx (TuiEvent from progress)    └─ controller.process_request()
//!   ├─ hil_rx (HilRequest)
//!   └─ tick_interval
//!        └── cmd_tx ──────────────────>──┘
//! ```

use super::content::ContentRegistry;
use super::editor::{self, EditorContext, EditorResult};
use super::event::{HilRequest, RoutedTuiEvent, TuiCommand};
use super::layout::TuiLayoutConfig;
use super::mode::{self, InputMode, KeyAction};
use super::presenter::TuiPresenter;
use super::state::{TuiInputConfig, TuiState};

/// Side-effect that requires main loop intervention (e.g. terminal suspend)
pub(super) enum SideEffect {
    LaunchEditor,
}

/// Outcome of awaiting a specific interaction via [`TuiApp::run_headless_until`].
#[derive(Debug, Clone)]
pub enum InteractionOutcome {
    /// The interaction completed and produced a structured result.
    Completed(InteractionResult),
    /// The interaction failed before producing a result (see the message for
    /// what a `*Error` `UiEvent` reported).
    Failed(String),
    /// The process was interrupted (`:q!`, Ctrl+C, SIGTERM) before completion.
    Interrupted,
}

/// Everything needed to process a terminal event outside `&self TuiApp`.
///
/// Borrowed from `TuiApp` via [`TuiApp::input_deps`] — lets the same key
/// dispatch run from the remote `keys.feed` handler and from unit tests
/// (a full `TuiApp` cannot be constructed in tests: it spawns a controller
/// task and needs a gateway).
pub(super) struct InputDeps<'a> {
    pub cmd_tx: &'a mpsc::UnboundedSender<TuiCommand>,
    pub pending_hil_tx: &'a Arc<Mutex<Option<oneshot::Sender<HumanDecision>>>>,
    pub custom_keymap: &'a mode::CustomKeymap,
    pub scripting_engine: &'a Arc<dyn quorum_application::ScriptingEnginePort>,
    pub clipboard: &'a Arc<dyn ClipboardPort>,
    pub content_registry: &'a std::cell::RefCell<ContentRegistry>,
}

/// Handle a terminal (crossterm) event — same code path for keyboard input
/// and remote `keys.feed` injection.
/// Returns a `SideEffect` if the main loop needs to perform a terminal-level action.
pub(super) fn dispatch_terminal_event(
    state: &mut TuiState,
    event: crossterm::event::Event,
    deps: &InputDeps<'_>,
) -> Option<SideEffect> {
    match event {
        crossterm::event::Event::Key(key) => {
            // If HiL modal is showing, handle y/n/Esc
            if state.hil_prompt.is_some() {
                super::app_hil::handle_hil_key(state, deps.pending_hil_tx, key);
                return None;
            }

            // If help is showing, handle close + scroll keys (other keys fall through)
            if state.show_help {
                use crossterm::event::KeyCode;
                let max_scroll = super::app_render::help_max_scroll(state.term_size);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('?') => {
                        state.close_help();
                        return None;
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        state.help_scroll_down(max_scroll);
                        return None;
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        state.help_scroll_up();
                        return None;
                    }
                    KeyCode::Char('g') | KeyCode::Home => {
                        state.help_scroll_to_top();
                        return None;
                    }
                    KeyCode::Char('G') | KeyCode::End => {
                        state.help_scroll_to_bottom(max_scroll);
                        return None;
                    }
                    _ => {}
                }
            }

            // Check custom keymap (from Lua) before built-in bindings
            if let Some(custom_action) = deps.custom_keymap.lookup(state.mode, &key) {
                state.pending_key = None;
                return super::app_action_handler::handle_action(
                    state,
                    custom_action.clone(),
                    deps.cmd_tx,
                    deps.scripting_engine,
                    deps.clipboard,
                    deps.content_registry,
                );
            }

            let action = mode::handle_key_event(state.mode, key, state.pending_key);
            if let KeyAction::PendingKey(c) = action {
                state.pending_key = Some(c);
                return None;
            }
            state.pending_key = None;
            super::app_action_handler::handle_action(
                state,
                action,
                deps.cmd_tx,
                deps.scripting_engine,
                deps.clipboard,
                deps.content_registry,
            )
        }
        crossterm::event::Event::Resize(width, height) => {
            state.term_size = (width, height);
            None
        }
        _ => None,
    }
}
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, EventStream, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::stream::StreamExt;
use quorum_application::QuorumConfig;
use quorum_application::{
    AgentController, ClipboardPort, ContextLoaderPort, ConversationLogger, LlmGateway, NoClipboard,
    NoConversationLogger, ToolExecutorPort, ToolSchemaPort, TuiAccessorPort, UiEvent,
};
use quorum_domain::{
    ConsensusLevel, HumanDecision, InteractionForm, InteractionId, InteractionResult, Model,
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::human_intervention::TuiHumanIntervention;
use super::shutdown::ShutdownSignals;

/// Terminal size assumed for `screen.capture` / `layout.get` when there is
/// no real terminal to query — the historical TTY-lookup-failure fallback
/// (#272) promoted to the explicit headless-mode default (#303, RFC #304 D3).
fn headless_terminal_size() -> ratatui::layout::Size {
    ratatui::layout::Size::new(80, 24)
}

/// Main TUI application
pub struct TuiApp {
    // -- Actor channels --
    cmd_tx: mpsc::UnboundedSender<TuiCommand>,
    ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    tui_event_rx: mpsc::UnboundedReceiver<RoutedTuiEvent>,
    hil_rx: mpsc::UnboundedReceiver<HilRequest>,

    // -- Presenter (applies UiEvents to state) --
    presenter: TuiPresenter,

    // -- Pending HiL response sender --
    pending_hil_tx: Arc<Mutex<Option<oneshot::Sender<HumanDecision>>>>,

    // -- Controller task handle --
    _controller_handle: tokio::task::JoinHandle<()>,

    // -- TUI configuration --
    tui_config: TuiInputConfig,

    // -- Layout configuration --
    layout_config: TuiLayoutConfig,

    // -- Content registry (registry-driven rendering) --
    // RefCell for interior mutability: dynamic model stream renderers are
    // registered during event handling (&self) but consumed during render (&self).
    content_registry: std::cell::RefCell<ContentRegistry>,

    // -- Scripting engine (optional Lua runtime) --
    scripting_engine: Arc<dyn quorum_application::ScriptingEnginePort>,

    // -- Custom keybindings from Lua --
    custom_keymap: mode::CustomKeymap,

    // -- TUI accessor for Lua scripting --
    tui_accessor: Option<Arc<Mutex<dyn TuiAccessorPort>>>,

    // -- Clipboard (for yank/copy operations) --
    clipboard: Arc<dyn ClipboardPort>,

    // -- Remote control socket path (--listen) --
    listen_path: Option<std::path::PathBuf>,

    // -- First request (CLI positional QUESTION under --headless) --
    // Held here, not sent, until the entry point has opened the --listen
    // socket: see `with_initial_request` / `send_initial_request`. (#348)
    initial_request: Option<String>,

    // -- Shared config, for the Remote Control API's config.* methods (#302) --
    // The same `Arc<Mutex<QuorumConfig>>` handed to `AgentController` below —
    // cloned before the move so `dispatch()` can reach `ConfigAccessorPort`
    // without a round-trip through the controller task.
    shared_config: Arc<Mutex<QuorumConfig>>,
}

impl TuiApp {
    /// Create a new TUI application wired to the controller
    pub fn new(
        gateway: Arc<dyn LlmGateway>,
        tool_executor: Arc<dyn ToolExecutorPort>,
        tool_schema: Arc<dyn ToolSchemaPort>,
        context_loader: Arc<dyn ContextLoaderPort>,
        config: Arc<Mutex<QuorumConfig>>,
    ) -> Self {
        Self::new_with_logger(
            gateway,
            tool_executor,
            tool_schema,
            context_loader,
            config,
            Arc::new(NoConversationLogger),
            None,
        )
    }

    /// Create a new TUI application with a conversation logger.
    ///
    /// `supervisor_reporter`, if given, is folded into the controller's
    /// event-publisher composite (Issue #309) — it must be threaded in here,
    /// before the controller is handed off to its background task below, since
    /// nothing else can reach `AgentController` directly afterwards (only via
    /// `TuiCommand`, and there's no command for this yet). Infra-agnostic:
    /// this crate never constructs the concrete adapter itself, only forwards
    /// whatever the DI-assembly layer (`cli/`) already built.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_logger(
        gateway: Arc<dyn LlmGateway>,
        tool_executor: Arc<dyn ToolExecutorPort>,
        tool_schema: Arc<dyn ToolSchemaPort>,
        context_loader: Arc<dyn ContextLoaderPort>,
        config: Arc<Mutex<QuorumConfig>>,
        conversation_logger: Arc<dyn ConversationLogger>,
        supervisor_reporter: Option<Arc<dyn quorum_application::EventPublisher>>,
    ) -> Self {
        // Channels
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<TuiCommand>();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel::<UiEvent>();
        let (tui_event_tx, tui_event_rx) = mpsc::unbounded_channel::<RoutedTuiEvent>();
        let (hil_tx, hil_rx) = mpsc::unbounded_channel::<HilRequest>();

        // Human intervention port (sends to hil_rx)
        let human_intervention = Arc::new(TuiHumanIntervention::new(hil_tx));

        // Progress bridge (sends TuiEvents to tui_event_rx)
        let progress_tx = tui_event_tx.clone();

        // Presenter (applies UiEvents and emits TuiEvents)
        let presenter = TuiPresenter::new(tui_event_tx);

        // Cloned before the move into `AgentController` — the Remote Control
        // API's config.* methods (#302) read/write through this handle
        // instead of round-tripping through the controller task.
        let shared_config = Arc::clone(&config);

        // Controller (runs in background task)
        let mut controller = AgentController::new(
            gateway,
            tool_executor,
            tool_schema,
            context_loader,
            config,
            human_intervention,
            ui_tx,
        )
        .with_conversation_logger(conversation_logger);
        if let Some(reporter) = supervisor_reporter {
            controller = controller.with_event_subscriber(reporter);
        }

        let controller_handle = tokio::spawn(super::app_controller::controller_task(
            controller,
            cmd_rx,
            progress_tx,
        ));

        Self {
            cmd_tx,
            ui_rx,
            tui_event_rx,
            hil_rx,
            presenter,
            pending_hil_tx: Arc::new(Mutex::new(None)),
            _controller_handle: controller_handle,
            tui_config: TuiInputConfig::default(),
            layout_config: TuiLayoutConfig::default(),
            content_registry: std::cell::RefCell::new(super::app_render::build_default_registry()),
            scripting_engine: Arc::new(quorum_application::NoScriptingEngine),
            custom_keymap: mode::CustomKeymap::new(),
            tui_accessor: None,
            clipboard: Arc::new(NoClipboard),
            listen_path: None,
            initial_request: None,
            shared_config,
        }
    }

    /// Set the clipboard adapter used for yank/copy operations.
    ///
    /// Defaults to `NoClipboard`, which returns an error on `write`.
    /// Pass an `ArboardClipboard` (or similar) to enable actual copying.
    pub fn with_clipboard(mut self, clipboard: Arc<dyn ClipboardPort>) -> Self {
        self.clipboard = clipboard;
        self
    }

    /// Expose a JSON-RPC remote control socket at `path` (see `tui::remote`).
    pub fn with_listen(mut self, path: std::path::PathBuf) -> Self {
        self.listen_path = Some(path);
        self
    }

    // -- Builder methods (delegate to controller via commands) --

    pub fn with_verbose(self, verbose: bool) -> Self {
        let _ = self.cmd_tx.send(TuiCommand::SetVerbose(verbose));
        self
    }

    pub fn with_cancellation(self, token: CancellationToken) -> Self {
        let _ = self.cmd_tx.send(TuiCommand::SetCancellation(token));
        self
    }

    pub fn with_consensus_level(self, _level: ConsensusLevel) -> Self {
        self
    }

    pub fn with_moderator(self, _model: Model) -> Self {
        self
    }

    pub fn with_working_dir(self, _dir: impl Into<String>) -> Self {
        self
    }

    pub fn with_final_review(self, _enable: bool) -> Self {
        self
    }

    pub fn with_reference_resolver(
        self,
        resolver: std::sync::Arc<dyn quorum_application::ReferenceResolverPort>,
    ) -> Self {
        let _ = self.cmd_tx.send(TuiCommand::SetReferenceResolver(resolver));
        self
    }

    /// Feed `request` to the root interaction as its first request, as if it
    /// had been typed into the active pane.
    ///
    /// Used to run the CLI's positional `QUESTION` as the first request in
    /// `--headless` mode (`copilot-quorum --headless --listen SOCK "..."`)
    /// instead of silently discarding it — with a real terminal, a `QUESTION`
    /// always takes the single-request path instead of the TUI, so this is
    /// only reachable in practice when `--headless` forced the TUI branch.
    ///
    /// This only *holds* the request. The entry point (`run`, `run_headless`
    /// or `run_headless_until`) sends it to the controller once the
    /// `--listen` socket is open, and before its event loop reads the first
    /// request from that socket — so a startup that fails (socket path too
    /// long, path in use by another instance, …) never lets the agent start
    /// on it, and a request that arrives over the socket can't overtake it.
    /// (#348) If the controller task is already gone by then, the entry
    /// point returns an error instead of dropping the request.
    ///
    /// The welcome message is still displayed first: the controller task
    /// emits it (`controller.send_welcome()`) before it reads its first
    /// command, so it always precedes this request's output.
    pub fn with_initial_request(mut self, request: impl Into<String>) -> Self {
        self.initial_request = Some(request.into());
        self
    }

    /// Send the request held by [`Self::with_initial_request`], if any, to
    /// the controller. Called by each entry point after the `--listen`
    /// socket is open and before its event loop starts. (#348)
    fn send_initial_request(&mut self) -> io::Result<()> {
        let Some(request) = self.initial_request.take() else {
            return Ok(());
        };
        self.cmd_tx
            .send(TuiCommand::ProcessRequest {
                interaction_id: None,
                request,
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "コントローラーのタスクが終了しているため、最初の質問をエージェントへ渡せませんでした。",
                )
            })
    }

    /// Spawn a brand new root-level interaction (no parent) and return its id
    /// once the controller task has created it.
    ///
    /// Used by headless entry points that start a fresh interaction rather
    /// than nesting under whichever interaction happens to be active (e.g.
    /// #300's `review` subcommand). Pair with [`Self::run_headless_until`] to
    /// await its completion.
    pub async fn spawn_root_interaction(
        &self,
        form: InteractionForm,
        label: impl Into<String>,
        material: impl Into<String>,
    ) -> io::Result<InteractionId> {
        let (respond_to, rx) = oneshot::channel();
        self.cmd_tx
            .send(TuiCommand::SpawnRootInteraction {
                form,
                label: label.into(),
                material: material.into(),
                respond_to,
            })
            .map_err(|_| io::Error::other("controller task unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("controller task dropped without responding"))
    }

    pub fn with_tui_config(mut self, config: TuiInputConfig) -> Self {
        self.tui_config = config;
        self
    }

    pub fn with_layout_config(mut self, config: TuiLayoutConfig) -> Self {
        self.layout_config = config;
        self
    }

    /// Set the scripting engine and build custom keymaps from its registrations.
    pub fn with_scripting_engine(
        mut self,
        engine: Arc<dyn quorum_application::ScriptingEnginePort>,
    ) -> Self {
        let keymaps = engine.registered_keymaps();
        self.custom_keymap = mode::CustomKeymap::from_registered(&keymaps);
        // Share scripting engine with the controller for Lua command dispatch
        let _ = self
            .cmd_tx
            .send(TuiCommand::SetScriptingEngine(engine.clone()));
        self.scripting_engine = engine;
        self
    }

    /// Set the TUI accessor for Lua scripting integration.
    pub fn with_tui_accessor(mut self, accessor: Arc<Mutex<dyn TuiAccessorPort>>) -> Self {
        self.tui_accessor = Some(accessor);
        self
    }

    /// Apply pending changes from the TUI accessor (Lua scripting) to TuiState.
    ///
    /// Called each frame before rendering. Drains the accessor's pending changes
    /// and applies route overrides, preset switches, content slot registrations,
    /// and text updates.
    fn apply_tui_changes(&self, state: &mut TuiState) {
        let accessor = match &self.tui_accessor {
            Some(a) => a,
            None => return,
        };

        // Lock briefly, drain all pending changes, then release the lock.
        let changes = {
            let mut acc = accessor.lock().unwrap();
            acc.take_pending_changes()
        };

        super::app_tui_changes::apply_pending_tui_changes(changes, state, &self.content_registry);
    }

    /// Run the TUI main loop
    pub async fn run(&mut self) -> io::Result<()> {
        // Signals first, before the socket exists: a launcher that sends
        // SIGTERM/SIGINT as soon as it sees the socket must reach our handler,
        // not the default action. Raw mode turns the Ctrl+C keystroke into a
        // key event (handled as Quit); these handle signals sent by other
        // processes. (#335)
        let mut signals = ShutdownSignals::install()?;

        // Open the remote-control socket (--listen) up front, before touching
        // the terminal. `spawn_listener` validates the path length (#272) and
        // refuses a path that holds a non-socket file or a socket another
        // instance is serving (#335); failing *after* raw mode is enabled would
        // corrupt the screen, so doing it here surfaces the error on a clean
        // terminal. Requests that arrive before the loop starts just queue up
        // in `remote_rx`. Without a listener the channel simply never yields
        // (all senders dropped → branch disabled).
        //
        // `_socket_guard` removes the socket file when this function returns,
        // whichever way it returns. (#335)
        let (remote_tx, mut remote_rx) = mpsc::unbounded_channel::<super::remote::RemoteRequest>();
        let _socket_guard = match &self.listen_path {
            Some(path) => Some(super::remote::spawn_listener(path.clone(), remote_tx)?),
            None => {
                drop(remote_tx);
                None
            }
        };

        // Only now that the socket is open, hand the held first request to
        // the controller — and before raw mode, so a failure here also
        // surfaces on a clean terminal. Anything that arrived over the socket
        // is still queued in `remote_rx`, so it can't overtake this. (#348)
        self.send_initial_request()?;

        // Setup terminal
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;

        // Enable keyboard enhancement (kitty protocol) for Shift+Enter detection.
        // Silently ignored on terminals that don't support it.
        let keyboard_enhanced = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok();

        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;

        // Install panic hook to restore terminal
        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                PopKeyboardEnhancementFlags,
                LeaveAlternateScreen,
                DisableMouseCapture
            );
            original_hook(info);
        }));

        let mut state = TuiState::new();
        if let Ok(size) = terminal.size() {
            state.term_size = (size.width, size.height);
        }
        state.tui_config = self.tui_config.clone();
        state.layout_config = self.layout_config.clone();
        state.route = super::route::RouteTable::from_preset_and_overrides(
            self.layout_config.preset.clone(),
            &self.layout_config.route_overrides,
        );
        let mut event_stream = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_millis(250));

        // Send welcome
        let _ = self.cmd_tx.send(TuiCommand::HandleCommand {
            interaction_id: None,
            command: "__welcome".into(),
        });

        loop {
            // Apply pending Lua scripting changes before rendering
            self.apply_tui_changes(&mut state);

            // Render
            terminal.draw(|frame| {
                super::app_render::render(frame, &state, &self.content_registry);
            })?;

            if state.should_quit {
                break;
            }

            // select! on all event sources
            // biased: prioritize ui_rx (InteractionSpawned, etc.) over tui_event_rx
            // to ensure tabs exist before progress events target them.
            tokio::select! {
                biased;

                // Graceful shutdown on SIGINT/SIGTERM from other processes (#335)
                Some(_) = signals.recv() => {
                    break;
                }

                // Terminal events (keyboard, mouse, resize)
                Some(Ok(term_event)) = event_stream.next() => {
                    if let Some(side_effect) = self.handle_terminal_event(&mut state, term_event) {
                        match side_effect {
                            SideEffect::LaunchEditor => {
                                Self::run_editor(&mut terminal, &mut state, keyboard_enhanced)?;
                            }
                        }
                    }
                }

                // UiEvents from controller (via AgentController → ui_tx)
                Some(ui_event) = self.ui_rx.recv() => {
                    self.presenter.apply(&mut state, &ui_event);
                }

                // TuiEvents from progress bridge / presenter
                Some(routed) = self.tui_event_rx.recv() => {
                    super::app_event_dispatch::apply_routed_tui_event(
                        &mut state,
                        &self.content_registry,
                        routed,
                    );
                }

                // HiL requests
                Some(hil_request) = self.hil_rx.recv() => {
                    super::app_hil::handle_hil_request(
                        &mut state,
                        &self.pending_hil_tx,
                        hil_request,
                    );
                }

                // Remote control requests (--listen socket)
                Some(remote_request) = remote_rx.recv() => {
                    let terminal_size = terminal
                        .size()
                        .unwrap_or_else(|_| headless_terminal_size());
                    let ctx = super::remote::RemoteContext {
                        deps: self.input_deps(),
                        terminal_size,
                        shared_config: &self.shared_config,
                    };
                    super::remote::handle_request(&mut state, &ctx, remote_request);
                }

                // Tick for flash expiry, spinner animation, etc.
                _ = tick.tick() => {
                    state.expire_flash(Duration::from_secs(5));
                }
            }
        }

        // Restore terminal
        disable_raw_mode()?;
        if keyboard_enhanced {
            let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
        }
        execute!(
            terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture
        )?;
        terminal.show_cursor()?;

        Ok(())
    }

    /// Run the TUI event loop headless: no raw mode, no alternate screen, no
    /// `EventStream`, no `terminal.draw`. Input arrives only through the
    /// `--listen` socket; `screen.capture` still off-screen-renders the same
    /// `TuiState` (`remote_view::capture_screen`), so an external agent sees
    /// exactly what a TTY user would (#303, RFC #304 D3).
    ///
    /// Requires `--listen` — enforced by clap's `requires` on `--headless`,
    /// re-checked here since `TuiApp` can be constructed without going
    /// through CLI parsing. Exits on `:q!` / `:qa` (via `command.exec`) or on
    /// SIGINT/SIGTERM, since there is no keyboard to type a quit command.
    ///
    /// See [`Self::run_headless_until`] for the #300 sibling that awaits one
    /// specific interaction instead of running forever — used by the `review`
    /// subcommand, which doesn't take `--listen` at all.
    pub async fn run_headless(&mut self) -> io::Result<()> {
        let path = self.listen_path.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ヘッドレスモードには --listen が必須です(ソケットなしでは操作できなくなります)。\
                 例: copilot-quorum --headless --listen /tmp/quorum.sock",
            )
        })?;
        super::remote::validate_socket_path(&path)?;

        let mut state = TuiState::new();
        state.tui_config = self.tui_config.clone();
        state.layout_config = self.layout_config.clone();
        state.route = super::route::RouteTable::from_preset_and_overrides(
            self.layout_config.preset.clone(),
            &self.layout_config.route_overrides,
        );

        let mut tick = tokio::time::interval(Duration::from_millis(250));

        // No terminal to catch Ctrl+C as a raw-mode key event, so listen for
        // the process signals directly — registered before the socket exists,
        // and once, outside the loop. (#335)
        let mut signals = ShutdownSignals::install()?;

        // Remote control socket (--listen). Unlike `run()`, this is not
        // optional here — headless with no listener would be unoperable,
        // which is why `--headless` requires `--listen` up front.
        // `_socket_guard` removes the socket file when this function returns
        // (`:qa`, SIGINT, SIGTERM, or an error). (#335)
        let (remote_tx, mut remote_rx) = mpsc::unbounded_channel::<super::remote::RemoteRequest>();
        let _socket_guard = super::remote::spawn_listener(path, remote_tx)?;

        // Send welcome
        let _ = self.cmd_tx.send(TuiCommand::HandleCommand {
            interaction_id: None,
            command: "__welcome".into(),
        });

        // The socket is open: hand the held first request (the CLI's
        // QUESTION) to the controller, before the loop below reads the first
        // request from `remote_rx`. (#348)
        self.send_initial_request()?;

        loop {
            // Apply pending Lua scripting changes (same as `run()`, minus the draw)
            self.apply_tui_changes(&mut state);

            if state.should_quit {
                break;
            }

            tokio::select! {
                biased;

                // Graceful shutdown — no keyboard, so SIGINT/SIGTERM are the
                // only out-of-band ways to stop a headless process.
                Some(_) = signals.recv() => {
                    break;
                }

                // UiEvents from controller (via AgentController → ui_tx)
                Some(ui_event) = self.ui_rx.recv() => {
                    self.presenter.apply(&mut state, &ui_event);
                }

                // TuiEvents from progress bridge / presenter
                Some(routed) = self.tui_event_rx.recv() => {
                    super::app_event_dispatch::apply_routed_tui_event(
                        &mut state,
                        &self.content_registry,
                        routed,
                    );
                }

                // HiL requests
                Some(hil_request) = self.hil_rx.recv() => {
                    super::app_hil::handle_hil_request(
                        &mut state,
                        &self.pending_hil_tx,
                        hil_request,
                    );
                }

                // Remote control requests (--listen socket)
                Some(remote_request) = remote_rx.recv() => {
                    let ctx = super::remote::RemoteContext {
                        deps: self.input_deps(),
                        terminal_size: headless_terminal_size(),
                        shared_config: &self.shared_config,
                    };
                    super::remote::handle_request(&mut state, &ctx, remote_request);
                }

                // Tick for flash expiry
                _ = tick.tick() => {
                    state.expire_flash(Duration::from_secs(5));
                }
            }
        }

        Ok(())
    }

    /// Run the headless event loop until a specific interaction completes (or
    /// fails / the process is interrupted), returning its outcome instead of
    /// looping forever like [`Self::run_headless`].
    ///
    /// Used by #300's `review` subcommand: build a headless `TuiApp`, spawn a
    /// Review interaction via [`Self::spawn_root_interaction`], then await it
    /// here. Unlike `run_headless`, `--listen` is optional — `review` doesn't
    /// take a `--listen` flag at all, but a future caller that also wants the
    /// socket open (e.g. for `screen.capture` while a review runs) can still
    /// set one via [`Self::with_listen`].
    ///
    /// RFC #304 D2/D3 originally sketched this as comparing the awaited
    /// `interaction_id` against each `ui_event`'s id inline. In practice the
    /// success path needs the *structured* [`InteractionResult`], not just
    /// the notification text — so [`InteractionCompletedEvent`] now carries
    /// it, and this loop returns it directly. Failure is signaled by the
    /// relevant `*Error` `UiEvent` instead, since a headless caller only ever
    /// has one interaction in flight, so any error unambiguously belongs to it.
    pub async fn run_headless_until(
        &mut self,
        interaction_id: InteractionId,
    ) -> io::Result<InteractionOutcome> {
        use quorum_application::UiEvent;

        let mut state = TuiState::new();
        state.tui_config = self.tui_config.clone();
        state.layout_config = self.layout_config.clone();
        state.route = super::route::RouteTable::from_preset_and_overrides(
            self.layout_config.preset.clone(),
            &self.layout_config.route_overrides,
        );

        let mut tick = tokio::time::interval(Duration::from_millis(250));

        // Signals before the socket, once, outside the loop. (#335)
        let mut signals = ShutdownSignals::install()?;

        // `_socket_guard` removes the socket file when this function returns,
        // whichever way it returns. (#335)
        let (remote_tx, mut remote_rx) = mpsc::unbounded_channel::<super::remote::RemoteRequest>();
        let _socket_guard = match self.listen_path.clone() {
            Some(path) => Some(super::remote::spawn_listener(path, remote_tx)?),
            None => {
                drop(remote_tx);
                None
            }
        };

        // Same place as the other entry points: after the socket is open,
        // before the loop reads from `remote_rx`. No caller holds a first
        // request here today, but one that does must not have it dropped
        // silently. (#348)
        self.send_initial_request()?;

        loop {
            self.apply_tui_changes(&mut state);

            if state.should_quit {
                return Ok(InteractionOutcome::Interrupted);
            }

            tokio::select! {
                biased;

                Some(_) = signals.recv() => {
                    return Ok(InteractionOutcome::Interrupted);
                }

                Some(ui_event) = self.ui_rx.recv() => {
                    let outcome = match &ui_event {
                        UiEvent::InteractionCompleted(event) if event.id == interaction_id => {
                            event.result.clone().map(InteractionOutcome::Completed)
                        }
                        UiEvent::AskError { error }
                        | UiEvent::QuorumError { error }
                        | UiEvent::ReviewError { error }
                        | UiEvent::InteractionSpawnError { error } => {
                            Some(InteractionOutcome::Failed(error.clone()))
                        }
                        UiEvent::AgentError(e) => Some(InteractionOutcome::Failed(e.error.clone())),
                        _ => None,
                    };
                    self.presenter.apply(&mut state, &ui_event);
                    if let Some(outcome) = outcome {
                        return Ok(outcome);
                    }
                }

                Some(routed) = self.tui_event_rx.recv() => {
                    super::app_event_dispatch::apply_routed_tui_event(
                        &mut state,
                        &self.content_registry,
                        routed,
                    );
                }

                Some(hil_request) = self.hil_rx.recv() => {
                    super::app_hil::handle_hil_request(
                        &mut state,
                        &self.pending_hil_tx,
                        hil_request,
                    );
                }

                Some(remote_request) = remote_rx.recv() => {
                    let ctx = super::remote::RemoteContext {
                        deps: self.input_deps(),
                        terminal_size: headless_terminal_size(),
                        shared_config: &self.shared_config,
                    };
                    super::remote::handle_request(&mut state, &ctx, remote_request);
                }

                _ = tick.tick() => {
                    state.expire_flash(Duration::from_secs(5));
                }
            }
        }
    }

    /// Suspend the TUI, launch $EDITOR, and resume.
    ///
    /// The current INSERT buffer content is passed as initial text.
    /// On save, the content replaces the INSERT buffer and mode switches to Insert.
    /// On cancel, nothing changes and mode stays Normal.
    fn run_editor(
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
        state: &mut TuiState,
        keyboard_enhanced: bool,
    ) -> io::Result<()> {
        let initial_text = state.tabs.active_pane().input.clone();

        let context = EditorContext {
            consensus_level: format!("{}", state.consensus_level),
            phase_scope: format!("{}", state.phase_scope),
            strategy: "Quorum".to_string(),
        };

        // Suspend TUI
        disable_raw_mode()?;
        if keyboard_enhanced {
            let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
        }
        execute!(
            terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture
        )?;
        terminal.show_cursor()?;

        // Launch editor (blocking)
        let result = editor::launch_editor_with_options(
            &initial_text,
            &context,
            state.tui_config.context_header,
        );

        // Resume TUI
        enable_raw_mode()?;
        execute!(
            terminal.backend_mut(),
            EnterAlternateScreen,
            EnableMouseCapture
        )?;
        if keyboard_enhanced {
            let _ = execute!(
                terminal.backend_mut(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        terminal.clear()?;

        // Apply result
        match result {
            EditorResult::Saved(text) => {
                let pane = state.tabs.active_pane_mut();
                pane.input = text;
                pane.cursor_pos = pane.input.len();
                state.mode = InputMode::Insert;
                state.set_flash("Editor: content loaded into input buffer");
            }
            EditorResult::Cancelled => {
                state.set_flash("Editor: cancelled");
            }
        }

        Ok(())
    }

    /// Borrow the dependencies needed for terminal-event dispatch.
    pub(super) fn input_deps(&self) -> InputDeps<'_> {
        InputDeps {
            cmd_tx: &self.cmd_tx,
            pending_hil_tx: &self.pending_hil_tx,
            custom_keymap: &self.custom_keymap,
            scripting_engine: &self.scripting_engine,
            clipboard: &self.clipboard,
            content_registry: &self.content_registry,
        }
    }

    /// Handle a terminal (crossterm) event.
    /// Returns a `SideEffect` if the main loop needs to perform a terminal-level action.
    fn handle_terminal_event(
        &self,
        state: &mut TuiState,
        event: crossterm::event::Event,
    ) -> Option<SideEffect> {
        dispatch_terminal_event(state, event, &self.input_deps())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use quorum_application::ports::llm_gateway::{GatewayError, LlmSession, StreamObserver};
    use quorum_domain::{LoadedContextFile, ToolCall, ToolDefinition, ToolResult, ToolSpec};
    use std::path::Path;
    use tokio::io::AsyncWriteExt;

    /// Gateway that never hands out a session: these tests never talk to an LLM.
    struct NoGateway;

    #[async_trait]
    impl LlmGateway for NoGateway {
        async fn create_session(
            &self,
            _model: &Model,
        ) -> Result<Box<dyn LlmSession>, GatewayError> {
            Err(GatewayError::Other("no LLM in this test".into()))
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

    struct NoTools(ToolSpec);

    #[async_trait]
    impl ToolExecutorPort for NoTools {
        fn tool_spec(&self) -> &ToolSpec {
            &self.0
        }

        async fn execute(&self, call: &ToolCall) -> ToolResult {
            self.execute_sync(call)
        }

        fn execute_sync(&self, call: &ToolCall) -> ToolResult {
            ToolResult::success(&call.tool_name, "")
        }
    }

    struct NoSchema;

    impl ToolSchemaPort for NoSchema {
        fn tool_to_schema(&self, _tool: &ToolDefinition) -> serde_json::Value {
            serde_json::Value::Null
        }

        fn all_tools_schema(&self, _spec: &ToolSpec) -> Vec<serde_json::Value> {
            vec![]
        }

        fn low_risk_tools_schema(&self, _spec: &ToolSpec) -> Vec<serde_json::Value> {
            vec![]
        }
    }

    struct NoContext;

    impl ContextLoaderPort for NoContext {
        fn load_known_files(&self, _project_root: &Path) -> Vec<LoadedContextFile> {
            vec![]
        }

        fn context_file_exists(&self, _project_root: &Path) -> bool {
            false
        }

        fn write_context_file(&self, _project_root: &Path, _content: &str) -> io::Result<()> {
            Ok(())
        }
    }

    fn test_app() -> TuiApp {
        TuiApp::new(
            Arc::new(NoGateway),
            Arc::new(NoTools(ToolSpec::new())),
            Arc::new(NoSchema),
            Arc::new(NoContext),
            Arc::new(Mutex::new(QuorumConfig::default())),
        )
    }

    /// The socket must stay at the path for as long as the event loop runs,
    /// and be gone once `run_headless_until` has returned. Guards against
    /// the guard being dropped early (socket vanishes right after bind) or
    /// never (socket left behind). (#335)
    #[tokio::test]
    async fn run_headless_until_keeps_socket_while_running_and_removes_it_on_return() {
        let dir = tempfile::Builder::new()
            .prefix("q335")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("q.sock");
        let mut app = test_app().with_listen(path.clone());

        // An id nothing will ever complete: the loop runs until `:qa!`.
        let run = app.run_headless_until(InteractionId(usize::MAX));
        let client = async {
            let mut appeared = false;
            for _ in 0..500 {
                if std::fs::symlink_metadata(&path).is_ok() {
                    appeared = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(appeared, "socket never appeared at {}", path.display());

            // Still there a while later: the loop holds on to it.
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                std::fs::symlink_metadata(&path).is_ok(),
                "socket disappeared while the event loop was still running"
            );

            // Ask the loop to quit over the socket itself.
            let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
            let body = serde_json::to_vec(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "command.exec",
                "params": {"command": "qa!"},
            }))
            .unwrap();
            stream
                .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
                .await
                .unwrap();
            stream.write_all(&body).await.unwrap();
            stream.flush().await.unwrap();
            stream
        };

        let (outcome, _stream) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, client) })
                .await
                .expect("run_headless_until did not return after :qa!");

        assert!(matches!(outcome.unwrap(), InteractionOutcome::Interrupted));
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "socket file must not remain after run_headless_until returns"
        );
    }

    // -- First request held until the socket is open (#348) --

    const QUESTION: &str = "q348-initial-question";

    /// A short directory under /tmp: socket paths have a length limit.
    fn short_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("q348")
            .tempdir_in("/tmp")
            .unwrap()
    }

    /// Replace the app's command channel with one the test holds, so the
    /// test sees every `TuiCommand` the app sends to the controller. What the
    /// test observes is what was *sent*, so it does not depend on whether
    /// the controller task has run yet. Call it before `with_initial_request`
    /// so that a request sent from there would be seen too.
    fn tap_commands(mut app: TuiApp) -> (TuiApp, mpsc::UnboundedReceiver<TuiCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        app.cmd_tx = tx;
        (app, rx)
    }

    /// Every command sent so far. Sends on an unbounded channel complete
    /// synchronously, so once the entry point has returned, `try_recv` sees
    /// all of them.
    fn drain(rx: &mut mpsc::UnboundedReceiver<TuiCommand>) -> Vec<TuiCommand> {
        let mut commands = Vec::new();
        while let Ok(command) = rx.try_recv() {
            commands.push(command);
        }
        commands
    }

    fn sent_process_request(commands: &[TuiCommand]) -> bool {
        commands
            .iter()
            .any(|c| matches!(c, TuiCommand::ProcessRequest { .. }))
    }

    /// Keep `path` served by another listener, as a running instance would.
    /// Hold on to both return values for the whole test: the guard keeps the
    /// socket file, the receiver keeps the listener's channel open.
    fn occupy(
        path: &Path,
    ) -> (
        super::super::remote::SocketGuard,
        mpsc::UnboundedReceiver<super::super::remote::RemoteRequest>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let guard = super::super::remote::spawn_listener(path.to_path_buf(), tx)
            .expect("first instance binds");
        (guard, rx)
    }

    #[tokio::test]
    async fn run_headless_does_not_send_initial_request_when_socket_in_use() {
        let dir = short_tempdir();
        let path = dir.path().join("q.sock");
        let _first = occupy(&path);

        let (app, mut rx) = tap_commands(test_app());
        let mut app = app.with_listen(path.clone()).with_initial_request(QUESTION);
        let err = app.run_headless().await.unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
        let commands = drain(&mut rx);
        assert!(
            !sent_process_request(&commands),
            "the question reached the controller although startup failed"
        );
    }

    #[tokio::test]
    async fn run_headless_does_not_send_initial_request_when_path_is_rejected() {
        let path = std::path::PathBuf::from(format!("/tmp/{}", "a".repeat(200)));

        let (app, mut rx) = tap_commands(test_app());
        let mut app = app.with_listen(path).with_initial_request(QUESTION);
        let err = app.run_headless().await.unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert!(!sent_process_request(&drain(&mut rx)));
    }

    #[tokio::test]
    async fn run_does_not_send_initial_request_when_socket_in_use() {
        let dir = short_tempdir();
        let path = dir.path().join("q.sock");
        let _first = occupy(&path);

        let (app, mut rx) = tap_commands(test_app());
        let mut app = app.with_listen(path.clone()).with_initial_request(QUESTION);
        // `run` fails at `spawn_listener`, before it touches the terminal.
        let err = app.run().await.unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
        assert!(!sent_process_request(&drain(&mut rx)));
    }

    #[tokio::test]
    async fn run_headless_until_does_not_send_initial_request_when_socket_in_use() {
        let dir = short_tempdir();
        let path = dir.path().join("q.sock");
        let _first = occupy(&path);

        let (app, mut rx) = tap_commands(test_app());
        let mut app = app.with_listen(path.clone()).with_initial_request(QUESTION);
        let err = app
            .run_headless_until(InteractionId(usize::MAX))
            .await
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
        assert!(!sent_process_request(&drain(&mut rx)));
    }

    /// The controller task is gone, so the held question cannot be handed
    /// over: the entry point must say so instead of dropping it.
    #[tokio::test]
    async fn run_headless_fails_when_initial_request_cannot_be_sent() {
        let dir = short_tempdir();
        let path = dir.path().join("q.sock");

        let (app, rx) = tap_commands(test_app());
        drop(rx);
        let mut app = app.with_listen(path.clone()).with_initial_request(QUESTION);
        let err = tokio::time::timeout(Duration::from_secs(10), app.run_headless())
            .await
            .expect("run_headless did not return")
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "socket file must not remain after run_headless returns"
        );
    }

    async fn write_rpc(stream: &mut tokio::net::UnixStream, msg: serde_json::Value) {
        let body = serde_json::to_vec(&msg).unwrap();
        stream
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();
    }

    /// On a successful startup the question is the first request the
    /// controller gets — ahead of a request that arrived over the socket
    /// right after it was bound.
    #[tokio::test]
    async fn run_headless_sends_initial_request_before_socket_requests() {
        const FROM_SOCKET: &str = "q348-from-socket";
        let dir = short_tempdir();
        let path = dir.path().join("q.sock");

        let (app, mut rx) = tap_commands(test_app());
        let mut app = app.with_listen(path.clone()).with_initial_request(QUESTION);

        let run = app.run_headless();
        let client = async {
            let mut appeared = false;
            for _ in 0..500 {
                if std::fs::symlink_metadata(&path).is_ok() {
                    appeared = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(appeared, "socket never appeared at {}", path.display());

            // One connection is read request by request, so `input.send` is
            // handled before `qa!` ends the loop.
            let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
            write_rpc(
                &mut stream,
                serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "input.send",
                    "params": {"text": FROM_SOCKET},
                }),
            )
            .await;
            write_rpc(
                &mut stream,
                serde_json::json!({
                    "jsonrpc": "2.0", "id": 2, "method": "command.exec",
                    "params": {"command": "qa!"},
                }),
            )
            .await;
            stream
        };

        let (result, _stream) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, client) })
                .await
                .expect("run_headless did not return after :qa!");
        result.unwrap();

        // `input.send` becomes `ProcessRequest` on a pane already bound to an
        // interaction, `SpawnInteraction` on a placeholder pane: which one
        // depends on whether the controller's `InteractionSpawned` got
        // there first, so both count as "the socket's request".
        let commands = drain(&mut rx);
        let requests: Vec<&str> = commands
            .iter()
            .filter_map(|c| match c {
                TuiCommand::ProcessRequest { request, .. } => Some(request.as_str()),
                TuiCommand::SpawnInteraction { query, .. } => Some(query.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(requests, vec![QUESTION, FROM_SOCKET]);
    }
}
