//! Application shell for au-terminal: winit event loop, windows and tabs.
//!
//! Each window owns a renderer, tab bar and one or more tabs. Each tab owns a
//! [`au_core::Terminal`] and its own shell session on a bounded pty output
//! channel; pty output events carry the session id so background tabs keep
//! draining while another tab is visible. Closing the last window exits the
//! event loop.

mod clipboard;
mod icon;
mod input;
mod open;
mod window;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use au_config::{Config, ConfigWatcher, OptionAsMeta, Osc52Policy};
use au_core::Terminal;
use au_pty::{
    DEFAULT_CAPACITY, ExitStatus, PtySize, Session, ShellCommand, default_shell,
    spawn_reader_notifying,
};
use au_render::Renderer;
use clipboard::{Clipboard, ClipboardSelection, PRIMARY_SELECTION, selection_for_target};
use crossbeam_channel::{Receiver, Sender, bounded};
use window::{
    SessionId, Tab, WindowState, active_after_close, cycle_tab_index, spawn_input_writer,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Icon, ImePurpose, Window, WindowId};

/// Events sent from pty reader threads and the config watcher into winit.
#[derive(Debug, Clone, Copy)]
enum UserEvent {
    /// New output is queued for the tab with this session id.
    PtyOutput(SessionId),
    /// A watched config or theme file changed; reload configuration.
    ConfigChanged,
}

/// Command-line overrides applied on top of the config file, including after
/// hot reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    /// Shell executable override (`--shell`).
    pub shell: Option<String>,
    /// Working directory override (`--workdir`).
    pub working_directory: Option<PathBuf>,
    /// Force the OSC 52 policy to `allow` (`--allow-osc52`).
    pub allow_osc52: bool,
}

impl Overrides {
    fn apply(&self, config: &mut Config) {
        if let Some(shell) = &self.shell {
            config.general.shell = Some(shell.clone());
        }
        if let Some(directory) = &self.working_directory {
            config.general.working_directory = Some(directory.clone());
        }
        if self.allow_osc52 {
            config.clipboard.osc52 = Osc52Policy::Allow;
        }
    }
}

/// Runtime options passed to [`run`].
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Emit per-frame timing lines through `tracing` (`--trace`).
    pub trace: bool,
    /// Initial configuration loaded from [`Self::config_path`].
    pub config: Config,
    /// Explicit config file path; `None` watches the platform default.
    pub config_path: Option<PathBuf>,
    /// Command-line overrides reapplied after hot reload.
    pub overrides: Overrides,
}

/// Errors that can occur while starting or running the application.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The platform event loop could not be created or run.
    #[error("event loop error: {0}")]
    EventLoop(#[from] winit::error::EventLoopError),
    /// The window could not be created.
    #[error("failed to create window: {0}")]
    Window(#[from] winit::error::OsError),
    /// The renderer could not be initialized.
    #[error("renderer error: {0}")]
    Renderer(#[from] au_render::RenderError),
    /// The shell could not be started.
    #[error("failed to start shell: {0}")]
    Shell(#[from] std::io::Error),
}

/// Application-wide state shared by all windows: config, clipboard, and
/// event routing; per-window state lives in [`WindowState`].
struct App {
    windows: HashMap<WindowId, WindowState>,
    next_session_id: u64,
    /// Embedded titlebar/taskbar icon shared by all windows.
    icon: Option<Icon>,
    /// Lazy system clipboard handle for copy/paste and allowed OSC 52.
    clipboard: Clipboard,
    /// Resolved configuration (shell, scrollback, font, colors, clipboard).
    config: Config,
    /// Explicit config file path from the command line, if any.
    config_path: Option<PathBuf>,
    /// Command-line overrides reapplied on top of reloaded config files.
    overrides: Overrides,
    /// Single-slot signal channel fed by the config watcher thread.
    config_events: Receiver<()>,
    /// Sender cloned into the config watcher callback.
    config_tx: Sender<()>,
    /// Active filesystem watcher for config hot reload, if available.
    config_watcher: Option<ConfigWatcher>,
    /// Whether per-frame timings are logged.
    trace: bool,
    /// Frames presented so far (trace mode frame counter).
    frames_presented: u64,
    /// When the last frame was presented (trace mode interval source).
    last_present: Option<Instant>,
    proxy: EventLoopProxy<UserEvent>,
    fatal: Option<RunError>,
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>, options: Options) -> Self {
        let Options {
            trace,
            mut config,
            config_path,
            overrides,
        } = options;
        overrides.apply(&mut config);
        let (config_tx, config_events) = bounded(1);
        let mut app = Self {
            windows: HashMap::new(),
            next_session_id: 0,
            icon: icon::window_icon(),
            clipboard: Clipboard::new(),
            config,
            config_path,
            overrides,
            config_events,
            config_tx,
            config_watcher: None,
            trace,
            frames_presented: 0,
            last_present: None,
            proxy,
            fatal: None,
        };
        app.start_config_watcher();
        app
    }

    /// Config file path being loaded and watched (the platform default when
    /// no `--config` override was given).
    fn config_file_path(&self) -> PathBuf {
        self.config_path
            .clone()
            .unwrap_or_else(au_config::default_config_path)
    }

    /// (Re)starts filesystem watches for the config file and the current
    /// theme file.
    fn start_config_watcher(&mut self) {
        let config_path = self.config_file_path();
        let theme_path = self.config.theme_path.clone();
        let tx = self.config_tx.clone();
        let proxy = self.proxy.clone();
        let callback = move || {
            if tx.try_send(()).is_ok() {
                let _ = proxy.send_event(UserEvent::ConfigChanged);
            }
        };
        match au_config::watch(&config_path, theme_path.as_deref(), callback) {
            Ok(watcher) => self.config_watcher = Some(watcher),
            Err(err) => {
                self.config_watcher = None;
                tracing::warn!(%err, "config hot reload unavailable");
            }
        }
    }

    /// Reloads configuration after a watched file changed. Theme, font,
    /// clipboard policy, cursor blink, wheel scrolling and Option-as-Meta
    /// apply live to every window; shell, working directory and scrollback
    /// capacity take effect on next launch (or new tabs).
    fn reload_config(&mut self) {
        while self.config_events.try_recv().is_ok() {}
        let loaded = match &self.config_path {
            Some(path) => Config::load_file(path),
            None => au_config::load(None),
        };
        let mut new_config = match loaded {
            Ok(config) => config,
            Err(err) => {
                tracing::warn!(%err, "config reload failed; keeping current configuration");
                // The watch may have been on an ancestor directory waiting
                // for this path to appear; re-arm against the current state.
                self.start_config_watcher();
                return;
            }
        };
        self.overrides.apply(&mut new_config);
        let previous = std::mem::replace(&mut self.config, new_config);
        let settings = renderer_config(&self.config);
        let option_as_meta = self.config.general.option_as_meta;
        let cursor_blink = self.config.general.cursor_blink;
        let was_cursor_blink = previous.general.cursor_blink;
        for ws in self.windows.values_mut() {
            ws.renderer.set_palette(settings.palette);
            ws.renderer
                .set_font(settings.font_size, settings.font_family.as_deref());
            apply_option_as_meta(&ws.window, option_as_meta);
            ws.update_blink_config(cursor_blink, was_cursor_blink);
            ws.on_config_reload();
        }
        if self.config.clipboard.osc52 != Osc52Policy::Ask {
            let allow = self.config.clipboard.osc52 == Osc52Policy::Allow;
            let prompts: Vec<(WindowId, usize)> = self
                .windows
                .iter()
                .flat_map(|(window_id, ws)| {
                    ws.tabs
                        .iter()
                        .enumerate()
                        .filter(|(_, tab)| tab.pending_osc52.is_some())
                        .map(move |(index, _)| (*window_id, index))
                })
                .collect();
            for (window_id, index) in prompts {
                self.resolve_clipboard_prompt(window_id, index, allow);
            }
        }
        // Re-arm watches so a newly created config directory or a changed
        // theme path is watched at its new location.
        self.start_config_watcher();
        tracing::info!("configuration reloaded");
    }

    /// Spawns a shell session and its reader thread for one new tab.
    fn spawn_tab(&mut self, cols: u16, rows: u16) -> std::io::Result<Tab> {
        let id = SessionId(self.next_session_id);
        self.next_session_id = self.next_session_id.wrapping_add(1);
        let size = PtySize::new(rows, cols);
        let mut session = Session::spawn(size, &shell_command(&self.config))?;
        let reader = session.take_reader().expect("fresh session has a reader");
        let input = spawn_input_writer(session.clone_input()?)?;
        let proxy = self.proxy.clone();
        let (output, _thread) = spawn_reader_notifying(reader, DEFAULT_CAPACITY, move || {
            // Wakes the event loop; a full proxy queue just delays the wake.
            let _ = proxy.send_event(UserEvent::PtyOutput(id));
        });
        let terminal = Terminal::new(cols, rows, self.config.general.scrollback);
        Ok(Tab::new(id, terminal, output, input, session))
    }

    /// Creates one window with its first tab and inserts it into the app.
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<WindowId, RunError> {
        let attributes = icon::apply_to_window(
            Window::default_attributes()
                .with_title("au")
                .with_inner_size(LogicalSize::new(960.0, 640.0)),
            self.icon.as_ref(),
        );
        let window = Arc::new(event_loop.create_window(attributes)?);
        window.set_ime_allowed(true);
        window.set_ime_purpose(ImePurpose::Terminal);
        apply_option_as_meta(&window, self.config.general.option_as_meta);

        let size = window.inner_size();
        let renderer = Renderer::new(
            Arc::clone(&window),
            size.width,
            size.height,
            window.scale_factor(),
            renderer_config(&self.config),
        )?;
        let (cols, rows) = renderer.grid_size();
        let tab = self.spawn_tab(cols, rows).map_err(RunError::Shell)?;
        let window_id = window.id();
        let state = WindowState::new(window, renderer, tab, cols, rows);
        self.windows.insert(window_id, state);
        Ok(window_id)
    }

    /// Finds the window and tab index owning a session id.
    fn find_session(&self, id: SessionId) -> Option<(WindowId, usize)> {
        self.windows.iter().find_map(|(window_id, ws)| {
            ws.tabs
                .iter()
                .position(|tab| tab.id == id)
                .map(|index| (*window_id, index))
        })
    }

    /// Feeds queued output for one tab into its terminal and answers queries.
    fn drain_output(&mut self, id: SessionId) {
        let Some((window_id, tab_index)) = self.find_session(id) else {
            return;
        };
        let (changed, disconnected, has_more) = self
            .windows
            .get_mut(&window_id)
            .and_then(|ws| ws.tabs.get_mut(tab_index))
            .map_or((false, false, false), Tab::drain_pending);
        if changed {
            self.handle_clipboard_requests(window_id, tab_index);
            if let Some(ws) = self.windows.get_mut(&window_id) {
                ws.sync_chrome();
                if ws.active == tab_index {
                    ws.update_hover();
                    ws.update_ime_cursor_area();
                    ws.reset_blink();
                    ws.request_redraw();
                }
            }
        }
        if disconnected {
            let mut exited = false;
            if let Some(tab) = self
                .windows
                .get_mut(&window_id)
                .and_then(|ws| ws.tabs.get_mut(tab_index))
            {
                tab.output = None;
                tab.input = None;
                if let Some(status) = tab.pending_exit.take() {
                    tab.exit_title = Some(shell_exit_title(status));
                    exited = true;
                }
            }
            if exited && let Some(ws) = self.windows.get_mut(&window_id) {
                ws.sync_chrome();
                if ws.active == tab_index {
                    ws.request_redraw();
                }
            }
        }
        if has_more {
            let _ = self.proxy.send_event(UserEvent::PtyOutput(id));
        }
    }

    /// Applies pending OSC 52 requests for one tab according to policy.
    fn handle_clipboard_requests(&mut self, window_id: WindowId, tab_index: usize) {
        let requests = {
            let Some(tab) = self
                .windows
                .get_mut(&window_id)
                .and_then(|ws| ws.tabs.get_mut(tab_index))
            else {
                return;
            };
            if tab.terminal.clipboard_requests().is_empty() {
                return;
            }
            let requests = tab.terminal.clipboard_requests().to_vec();
            tab.terminal.clear_clipboard_requests();
            requests
        };
        match self.config.clipboard.osc52 {
            Osc52Policy::Deny => {
                tracing::debug!("denied OSC 52 clipboard request (policy: deny)");
            }
            Osc52Policy::Allow => self.apply_clipboard_requests(window_id, tab_index, requests),
            Osc52Policy::Ask => {
                {
                    let Some(tab) = self
                        .windows
                        .get_mut(&window_id)
                        .and_then(|ws| ws.tabs.get_mut(tab_index))
                    else {
                        return;
                    };
                    if tab.pending_osc52.is_some() {
                        tracing::warn!(
                            "denied OSC 52 clipboard request while an earlier prompt is open"
                        );
                        return;
                    }
                    tab.pending_osc52 = Some(requests);
                }
                tracing::info!(
                    "OSC 52 clipboard request waiting for confirmation (y = allow, n = deny)"
                );
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    if ws.active == tab_index {
                        ws.apply_preedit(None);
                    }
                    ws.sync_chrome();
                    ws.request_redraw();
                }
            }
        }
    }

    /// Applies one batch of approved OSC 52 requests to the clipboard or
    /// answers queries from the active clipboard contents.
    fn apply_clipboard_requests(
        &mut self,
        window_id: WindowId,
        tab_index: usize,
        requests: Vec<au_core::ClipboardRequest>,
    ) {
        for request in requests {
            match request {
                au_core::ClipboardRequest::Set { target, data } => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    let selection = selection_for_target(target);
                    self.clipboard.set_selection_text(selection, &text);
                }
                au_core::ClipboardRequest::Query { target } => {
                    let selection = selection_for_target(target);
                    let text = self
                        .clipboard
                        .get_selection_text(selection)
                        .unwrap_or_default();
                    if let Some(tab) = self
                        .windows
                        .get_mut(&window_id)
                        .and_then(|ws| ws.tabs.get_mut(tab_index))
                    {
                        tab.terminal.clipboard_response(target, text.as_bytes());
                        tab.flush_responses();
                    }
                }
            }
        }
    }

    /// Resolves a pending OSC 52 confirmation prompt (`ask` policy).
    fn resolve_clipboard_prompt(&mut self, window_id: WindowId, tab_index: usize, allow: bool) {
        let requests = self
            .windows
            .get_mut(&window_id)
            .and_then(|ws| ws.tabs.get_mut(tab_index))
            .and_then(|tab| tab.pending_osc52.take());
        let Some(requests) = requests else {
            return;
        };
        if allow {
            self.apply_clipboard_requests(window_id, tab_index, requests);
        } else {
            tracing::info!("denied OSC 52 clipboard request");
        }
        if let Some(ws) = self.windows.get_mut(&window_id)
            && tab_index < ws.tabs.len()
        {
            ws.sync_chrome();
            ws.request_redraw();
        }
    }

    /// Copies the active selection of a window's active tab to the clipboard.
    fn copy_selection(&mut self, window_id: WindowId) {
        let Some(text) = self
            .windows
            .get(&window_id)
            .and_then(|ws| ws.tabs.get(ws.active))
            .and_then(|tab| tab.terminal.selection_text())
        else {
            return;
        };
        if !text.is_empty() {
            self.clipboard.set_text(&text);
        }
    }

    /// Sends clipboard text to the active tab's shell, wrapped in bracketed
    /// paste markers when the application enabled mode 2004.
    fn paste_clipboard(&mut self, window_id: WindowId) {
        self.paste_selection(window_id, ClipboardSelection::Clipboard);
    }

    /// Sends text from `selection` to the active tab's shell.
    fn paste_selection(&mut self, window_id: WindowId, selection: ClipboardSelection) {
        let Some(text) = self.clipboard.get_selection_text(selection) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let bracketed = self.windows.get(&window_id).is_some_and(|ws| {
            ws.tabs
                .get(ws.active)
                .is_some_and(|tab| tab.terminal.screen().modes().bracketed_paste)
        });
        let mut bytes = Vec::new();
        au_input::encode_paste(&text, bracketed, &mut bytes);
        if let Some(ws) = self.windows.get_mut(&window_id) {
            ws.write_input(&bytes);
        }
    }

    /// Mirrors the active selection into the X11 `PRIMARY` selection so
    /// middle-click paste in other X11 apps (and in au) sees it.
    fn update_primary_selection(&mut self, window_id: WindowId) {
        if !PRIMARY_SELECTION {
            return;
        }
        let Some(text) = self
            .windows
            .get(&window_id)
            .and_then(|ws| ws.tabs.get(ws.active))
            .and_then(|tab| tab.terminal.selection_text())
        else {
            return;
        };
        if !text.is_empty() {
            self.clipboard
                .set_selection_text(ClipboardSelection::Primary, &text);
        }
    }

    /// Handles a key press for one window: clipboard prompts, shortcuts,
    /// scrollback scrolling, then normal terminal encoding.
    fn handle_key(&mut self, window_id: WindowId, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        let Some(ws) = self.windows.get(&window_id) else {
            return;
        };
        let prompt = ws.active_tab().pending_osc52.as_ref().map(|_| {
            (
                ws.active,
                input::clipboard_prompt_answer(&event.logical_key),
            )
        });
        let modifiers = ws.modifiers();
        if let Some((tab_index, answer)) = prompt {
            if let Some(allow) = answer {
                self.resolve_clipboard_prompt(window_id, tab_index, allow);
            }
            return;
        }
        if let Some(shortcut) = input::shortcut(&event.logical_key, modifiers) {
            match shortcut {
                input::Shortcut::Copy => self.copy_selection(window_id),
                input::Shortcut::Paste => self.paste_clipboard(window_id),
                input::Shortcut::NewTab => self.new_tab(window_id),
                input::Shortcut::CloseTab => self.close_active_tab(window_id, event_loop),
                input::Shortcut::NewWindow => {
                    if let Err(err) = self.create_window(event_loop) {
                        tracing::error!(%err, "failed to open window");
                    }
                }
                input::Shortcut::NextTab => self.cycle_tab(window_id, true),
                input::Shortcut::PreviousTab => self.cycle_tab(window_id, false),
            }
            return;
        }
        if let Some(scroll) = input::scroll_shortcut(&event.logical_key, modifiers)
            && self
                .windows
                .get(&window_id)
                .is_some_and(WindowState::scroll_view_active)
        {
            if let Some(ws) = self.windows.get_mut(&window_id) {
                ws.scroll_view(scroll);
            }
            return;
        }
        if let Some(ws) = self.windows.get_mut(&window_id) {
            ws.send_key_to_terminal(event);
        }
    }

    /// Routes a mouse button event, switching tabs on left clicks in the tab
    /// bar and ignoring other clicks there.
    fn handle_mouse_input(
        &mut self,
        window_id: WindowId,
        state: ElementState,
        button: MouseButton,
    ) {
        let Some(ws) = self.windows.get(&window_id) else {
            return;
        };
        let tab_hit = ws.tab_under_pointer();
        let selecting = ws.is_selecting();
        let mouse_reporting = ws.mouse_reporting();
        if state == ElementState::Pressed && button == MouseButton::Left {
            if let Some(index) = tab_hit {
                self.switch_tab(window_id, index);
                return;
            }
        } else if tab_hit.is_some() && !selecting {
            return;
        }
        if should_paste_primary_on_middle_click(
            PRIMARY_SELECTION,
            mouse_reporting,
            selecting,
            button,
            state,
        ) {
            self.paste_selection(window_id, ClipboardSelection::Primary);
            return;
        }
        if let Some(ws) = self.windows.get_mut(&window_id) {
            ws.handle_mouse_input(state, button);
        }
        if should_update_primary_on_left_release(PRIMARY_SELECTION, mouse_reporting, button, state)
        {
            self.update_primary_selection(window_id);
        }
    }

    /// Opens a new tab in `window_id` and switches to it.
    fn new_tab(&mut self, window_id: WindowId) {
        let Some((cols, rows)) = self
            .windows
            .get(&window_id)
            .map(|ws| ws.renderer.grid_size())
        else {
            return;
        };
        let tab = match self.spawn_tab(cols, rows) {
            Ok(tab) => tab,
            Err(err) => {
                tracing::error!(%err, "failed to open tab");
                return;
            }
        };
        let Some(ws) = self.windows.get_mut(&window_id) else {
            return;
        };
        ws.apply_preedit(None);
        ws.tabs.push(tab);
        ws.active = ws.tabs.len() - 1;
        ws.on_tabs_changed();
    }

    /// Switches a window to the next or previous tab, wrapping around.
    fn cycle_tab(&mut self, window_id: WindowId, forward: bool) {
        let Some(ws) = self.windows.get_mut(&window_id) else {
            return;
        };
        let next = cycle_tab_index(ws.active, ws.tabs.len(), forward);
        ws.select_tab(next);
    }

    /// Switches a window's active tab to `index`.
    fn switch_tab(&mut self, window_id: WindowId, index: usize) {
        if let Some(ws) = self.windows.get_mut(&window_id) {
            ws.select_tab(index);
        }
    }

    /// Closes the active tab of a window.
    fn close_active_tab(&mut self, window_id: WindowId, event_loop: &ActiveEventLoop) {
        let Some(index) = self.windows.get(&window_id).map(|ws| ws.active) else {
            return;
        };
        self.close_tab(window_id, index, event_loop);
    }

    /// Closes one tab; closing the last tab closes the window, and closing
    /// the last window exits the event loop.
    fn close_tab(&mut self, window_id: WindowId, index: usize, event_loop: &ActiveEventLoop) {
        let window_closed = {
            let Some(ws) = self.windows.get_mut(&window_id) else {
                return;
            };
            if index >= ws.tabs.len() {
                return;
            }
            ws.apply_preedit(None);
            let removed = ws.tabs.remove(index);
            drop(removed);
            if ws.tabs.is_empty() {
                true
            } else {
                ws.active = active_after_close(ws.active, index, ws.tabs.len());
                ws.on_tabs_changed();
                false
            }
        };
        if window_closed {
            self.close_window(window_id, event_loop);
        }
    }

    /// Removes one window and exits the event loop when none remain.
    fn close_window(&mut self, window_id: WindowId, event_loop: &ActiveEventLoop) {
        self.windows.remove(&window_id);
        if self.windows.is_empty() {
            event_loop.exit();
        }
    }

    /// Reaps exited shells in every tab of every window.
    ///
    /// Dropping the session closes the pseudoconsole, which makes the
    /// console host flush queued output and close the output pipe. The
    /// receiver stays alive so [`Self::drain_output`] drains final output to
    /// EOF before the exit title appears.
    fn poll_shell_exit(&mut self) {
        for ws in self.windows.values_mut() {
            let mut changed = false;
            for tab in &mut ws.tabs {
                let status = tab
                    .session
                    .as_mut()
                    .and_then(|session| session.child().try_wait().ok().flatten());
                if let Some(status) = status {
                    tab.session = None;
                    tab.input = None;
                    changed = true;
                    if tab.output.is_none() {
                        tab.exit_title = Some(shell_exit_title(status));
                    } else {
                        tab.pending_exit = Some(status);
                    }
                }
            }
            if changed {
                ws.sync_chrome();
                ws.request_redraw();
            }
        }
    }

    /// Logs how long the frame took to submit and how long it has been since
    /// the previous presented frame, when `--trace` is on.
    fn record_frame(&mut self, started: Instant) {
        if !self.trace {
            return;
        }
        let now = Instant::now();
        let draw_us = u64::try_from(now.duration_since(started).as_micros()).unwrap_or(u64::MAX);
        self.frames_presented += 1;
        let frame = self.frames_presented;
        match self.last_present.replace(now) {
            Some(previous) => {
                let interval_us =
                    u64::try_from(now.duration_since(previous).as_micros()).unwrap_or(u64::MAX);
                tracing::info!(frame, draw_us, interval_us, "frame presented");
            }
            None => {
                tracing::info!(frame, draw_us, "first frame presented");
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.windows.is_empty() {
            return;
        }
        if let Err(err) = self.create_window(event_loop) {
            self.fatal = Some(err);
            event_loop.exit();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if matches!(event, WindowEvent::CloseRequested) {
            self.close_window(window_id, event_loop);
            return;
        }
        match event {
            WindowEvent::Resized(size) => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_resize(size);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_scale_factor(scale_factor);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.set_modifiers(modifiers.state());
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_key(window_id, event_loop, &event);
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_pointer_moved(position);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_cursor_left();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input(window_id, state, button);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let wheel_lines = self.config.general.wheel_scroll_lines;
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_mouse_wheel(delta, wheel_lines);
                }
            }
            WindowEvent::Focused(focused) => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_focus(focused);
                }
            }
            WindowEvent::Ime(ime) => {
                if let Some(ws) = self.windows.get_mut(&window_id) {
                    ws.handle_ime(ime);
                }
            }
            WindowEvent::RedrawRequested => {
                let started = Instant::now();
                let config_blink = self.config.general.cursor_blink;
                let presented = self
                    .windows
                    .get_mut(&window_id)
                    .is_some_and(|ws| ws.handle_redraw(config_blink));
                if presented {
                    self.record_frame(started);
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::PtyOutput(id) => self.drain_output(id),
            UserEvent::ConfigChanged => self.reload_config(),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_shell_exit();
        let now = Instant::now();
        let config_blink = self.config.general.cursor_blink;
        let mut next_deadline: Option<Instant> = None;
        for ws in self.windows.values_mut() {
            ws.advance_blink(now, config_blink);
            if let Some(deadline) = ws.blink_deadline(config_blink) {
                next_deadline =
                    Some(next_deadline.map_or(deadline, |earliest| earliest.min(deadline)));
            }
        }
        match next_deadline {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

/// Applies the macOS Option-as-Meta mode to a window.
#[cfg(target_os = "macos")]
fn apply_option_as_meta(window: &Window, mode: OptionAsMeta) {
    use winit::platform::macos::{OptionAsAlt, WindowExtMacOS};
    window.set_option_as_alt(match mode {
        OptionAsMeta::None => OptionAsAlt::None,
        OptionAsMeta::Left => OptionAsAlt::OnlyLeft,
        OptionAsMeta::Right => OptionAsAlt::OnlyRight,
        OptionAsMeta::Both => OptionAsAlt::Both,
    });
}

/// Option-as-Meta only affects macOS; other platforms accept the setting.
#[cfg(not(target_os = "macos"))]
fn apply_option_as_meta(_window: &Window, _mode: OptionAsMeta) {}

/// Whether a middle-button press should paste the X11 `PRIMARY` selection
/// instead of reaching the terminal application.
fn should_paste_primary_on_middle_click(
    primary_supported: bool,
    mouse_reporting: bool,
    selecting: bool,
    button: MouseButton,
    state: ElementState,
) -> bool {
    primary_supported
        && !mouse_reporting
        && !selecting
        && button == MouseButton::Middle
        && state == ElementState::Pressed
}

/// Whether a left-button release should publish the terminal selection to
/// the X11 `PRIMARY` selection.
fn should_update_primary_on_left_release(
    primary_supported: bool,
    mouse_reporting: bool,
    button: MouseButton,
    state: ElementState,
) -> bool {
    primary_supported
        && !mouse_reporting
        && button == MouseButton::Left
        && state == ElementState::Released
}

/// Window title shown after the shell exits and its output drained.
fn shell_exit_title(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("au — shell exited (code {code})"),
        None => "au — shell exited (terminated)".to_owned(),
    }
}

/// Builds the shell command from configuration: explicit shell and args, or
/// the auto-detected platform shell; an optional working directory is
/// applied and a leading `~` expanded.
fn shell_command(config: &Config) -> ShellCommand {
    let mut command = match &config.general.shell {
        Some(shell) => {
            let mut command = ShellCommand::new(shell);
            command.args.clone_from(&config.general.shell_args);
            command
        }
        None => default_shell(),
    };
    if let Some(dir) = &config.general.working_directory {
        let expanded = au_config::expand_tilde(&dir.to_string_lossy());
        command = command.cwd(expanded);
    }
    command
}

/// Converts the resolved config into renderer-owned appearance settings.
fn renderer_config(config: &Config) -> au_render::RendererConfig {
    let theme = &config.colors;
    let palette = au_render::Palette {
        foreground: theme.foreground.to_f32(),
        background: theme.background.to_f32(),
        cursor: theme.cursor.to_f32(),
        selection: theme.selection.to_f32(),
        palette: std::array::from_fn(|index| theme.palette[index].to_f32()),
    };
    au_render::RendererConfig {
        font_size: config.font.size,
        font_family: config.font.family.clone(),
        palette,
    }
}

/// Runs the terminal application until the last window closes.
///
/// # Errors
/// Returns [`RunError`] if the event loop cannot start, the window cannot
/// be created, the renderer cannot initialize, or the shell cannot be
/// spawned.
pub fn run(options: Options) -> Result<(), RunError> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy, options);
    event_loop.run_app(&mut app)?;
    match app.fatal.take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use au_config::{Color, Config, Osc52Policy};
    use au_core::Terminal;
    use winit::keyboard::ModifiersState;

    use winit::event::{ElementState, MouseButton};

    use crate::window::{focus_report_bytes, live_screen_cell};

    use super::{
        ExitStatus, Overrides, default_shell, renderer_config, shell_command, shell_exit_title,
        should_paste_primary_on_middle_click, should_update_primary_on_left_release,
    };

    #[test]
    fn primary_selection_gestures_respect_platform_and_mouse_reporting() {
        assert!(should_paste_primary_on_middle_click(
            true,
            false,
            false,
            MouseButton::Middle,
            ElementState::Pressed
        ));
        assert!(!should_paste_primary_on_middle_click(
            false,
            false,
            false,
            MouseButton::Middle,
            ElementState::Pressed
        ));
        assert!(!should_paste_primary_on_middle_click(
            true,
            true,
            false,
            MouseButton::Middle,
            ElementState::Pressed
        ));
        assert!(!should_paste_primary_on_middle_click(
            true,
            false,
            true,
            MouseButton::Middle,
            ElementState::Pressed
        ));
        assert!(!should_paste_primary_on_middle_click(
            true,
            false,
            false,
            MouseButton::Left,
            ElementState::Pressed
        ));
        assert!(!should_paste_primary_on_middle_click(
            true,
            false,
            false,
            MouseButton::Middle,
            ElementState::Released
        ));

        assert!(should_update_primary_on_left_release(
            true,
            false,
            MouseButton::Left,
            ElementState::Released
        ));
        assert!(!should_update_primary_on_left_release(
            false,
            false,
            MouseButton::Left,
            ElementState::Released
        ));
        assert!(!should_update_primary_on_left_release(
            true,
            true,
            MouseButton::Left,
            ElementState::Released
        ));
        assert!(!should_update_primary_on_left_release(
            true,
            false,
            MouseButton::Middle,
            ElementState::Released
        ));
        assert!(!should_update_primary_on_left_release(
            true,
            false,
            MouseButton::Left,
            ElementState::Pressed
        ));
    }

    #[test]
    fn shell_command_uses_configured_shell_args_and_directory() {
        let mut config = Config::default();
        config.general.shell = Some("myshell".to_owned());
        config.general.shell_args = vec!["-l".to_owned()];
        config.general.working_directory = Some(PathBuf::from("/tmp/project"));
        let command = shell_command(&config);
        assert_eq!(command.program, PathBuf::from("myshell"));
        assert_eq!(command.args, ["-l"]);
        assert_eq!(command.cwd, Some(PathBuf::from("/tmp/project")));
    }

    #[test]
    fn shell_command_auto_detects_when_shell_is_unset() {
        let config = Config::default();
        let command = shell_command(&config);
        assert_eq!(command.program, default_shell().program);
        assert!(command.cwd.is_none());
    }

    #[test]
    fn overrides_win_over_config_values() {
        let mut config = Config::default();
        config.general.shell = Some("from-file".to_owned());
        config.clipboard.osc52 = Osc52Policy::Deny;
        let overrides = Overrides {
            shell: Some("from-cli".to_owned()),
            working_directory: Some(PathBuf::from("/tmp/override")),
            allow_osc52: true,
        };
        overrides.apply(&mut config);
        assert_eq!(config.general.shell.as_deref(), Some("from-cli"));
        assert_eq!(
            config.general.working_directory,
            Some(PathBuf::from("/tmp/override"))
        );
        assert_eq!(config.clipboard.osc52, Osc52Policy::Allow);
    }

    #[test]
    fn focus_loss_releases_held_buttons_before_focus_out() {
        let mut terminal = Terminal::new(10, 3, 10);
        terminal.advance(b"\x1b[?1000h\x1b[?1006h\x1b[?1004h");
        let held = [true, true, false];
        let bytes = focus_report_bytes(&terminal, false, held, Some((1, 2)), ModifiersState::SHIFT);
        assert_eq!(bytes.as_slice(), b"\x1b[<4;2;3m\x1b[<5;2;3m\x1b[O");
        let bytes = focus_report_bytes(&terminal, true, held, Some((1, 2)), ModifiersState::SHIFT);
        assert_eq!(bytes.as_slice(), b"\x1b[I");
    }

    #[test]
    fn focus_loss_respects_focus_and_mouse_modes() {
        let mut terminal = Terminal::new(10, 2, 10);
        let bytes = focus_report_bytes(
            &terminal,
            false,
            [true; 3],
            Some((0, 0)),
            ModifiersState::empty(),
        );
        assert_eq!(bytes, b"");
        terminal.advance(b"\x1b[?1000h\x1b[?1004h");
        let bytes = focus_report_bytes(
            &terminal,
            false,
            [true, false, false],
            Some((0, 0)),
            ModifiersState::empty(),
        );
        assert_eq!(bytes.as_slice(), b"\x1b[M#!!\x1b[O");
        terminal.advance(b"\x1b[?1006h");
        let bytes = focus_report_bytes(
            &terminal,
            false,
            [false, true, false],
            Some((2, 1)),
            ModifiersState::empty(),
        );
        assert_eq!(bytes.as_slice(), b"\x1b[<1;3;2m\x1b[O");
        terminal.advance(b"\x1b[?1004l");
        let bytes = focus_report_bytes(
            &terminal,
            false,
            [false, false, true],
            Some((2, 1)),
            ModifiersState::empty(),
        );
        assert_eq!(bytes.as_slice(), b"\x1b[<2;3;2m");
    }

    #[test]
    fn focus_loss_does_not_report_scrollback_rows() {
        let mut terminal = Terminal::new(10, 2, 10);
        terminal.advance(b"a\r\nb\r\nc\r\nd");
        terminal.advance(b"\x1b[?1000h\x1b[?1006h\x1b[?1004h");
        assert!(terminal.scroll_view_up(1));
        assert_eq!(live_screen_cell(&terminal, 0, 0), None);
        assert_eq!(live_screen_cell(&terminal, 0, 1), Some((0, 0)));
        let bytes = focus_report_bytes(
            &terminal,
            false,
            [true, false, false],
            Some((0, 0)),
            ModifiersState::empty(),
        );
        assert_eq!(bytes.as_slice(), b"\x1b[O");
        let bytes = focus_report_bytes(
            &terminal,
            false,
            [true, false, false],
            Some((0, 1)),
            ModifiersState::empty(),
        );
        assert_eq!(bytes.as_slice(), b"\x1b[<0;1;1m\x1b[O");
    }

    #[test]
    fn shell_exit_title_names_the_exit_code() {
        assert_eq!(
            shell_exit_title(ExitStatus::new(Some(7))),
            "au — shell exited (code 7)"
        );
        assert_eq!(
            shell_exit_title(ExitStatus::new(Some(-1))),
            "au — shell exited (code -1)"
        );
        assert_eq!(
            shell_exit_title(ExitStatus::new(None)),
            "au — shell exited (terminated)"
        );
    }

    #[test]
    fn renderer_config_maps_font_and_theme() {
        let mut config = Config::default();
        config.font.family = Some("Test Mono".to_owned());
        config.font.size = 20.0;
        config.colors.foreground = Color::rgb(1, 2, 3);
        config.colors.palette[4] = Color::rgb(4, 5, 6);
        let settings = renderer_config(&config);
        assert_eq!(settings.font_family.as_deref(), Some("Test Mono"));
        assert_eq!(settings.font_size, 20.0);
        assert_eq!(settings.palette.foreground, Color::rgb(1, 2, 3).to_f32());
        assert_eq!(settings.palette.palette[4], Color::rgb(4, 5, 6).to_f32());
    }
}
