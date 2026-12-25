//! Application shell for au-terminal: winit event loop, windows and tabs.
//!
//! The pty is spawned on `resumed`, its output is drained through a bounded
//! channel into the [`au_core::Terminal`], keystrokes are forwarded back, and
//! closing the window kills the whole process tree. The window is drawn by
//! [`au_render::Renderer`].

mod clipboard;
mod input;
mod open;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use au_config::{Config, ConfigWatcher, OptionAsMeta, Osc52Policy};
use au_core::{ClipboardRequest, MouseMode, Terminal};
use au_input::{KeyModes, MouseAction, MouseButton, MouseEvent};
use au_pty::{
    DEFAULT_CAPACITY, ExitStatus, PtySize, Session, ShellCommand, default_shell,
    spawn_reader_notifying,
};
use au_render::{Preedit, Renderer};
use clipboard::Clipboard;
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{CursorIcon, ImePurpose, Window, WindowId};

/// Time the cursor stays in each blink phase (xterm's default is 530 ms).
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// Maximum delay between two clicks on the same cell for a double/triple click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Events sent from the pty reader thread into the winit event loop.
#[derive(Debug, Clone, Copy)]
enum UserEvent {
    /// New pty output is queued; drain the channel.
    PtyOutput,
    /// A watched config or theme file changed; reload configuration.
    ConfigChanged,
}

/// Command-line overrides applied on top of the config file, including after
/// hot reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    /// Shell executable override (`--shell`).
    pub shell: Option<String>,
    /// Working directory override (`--working-dir`).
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

/// Last click used to detect double and triple clicks.
#[derive(Clone, Copy, Debug)]
struct ClickState {
    time: Instant,
    row: u16,
    col: u16,
    count: u8,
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
    Render(#[from] au_render::RenderError),
    /// The shell could not be started.
    #[error("failed to start shell: {0}")]
    Shell(#[from] std::io::Error),
}

/// Maps a viewport cell to a cell on the live screen, rejecting rows that
/// are only visible in scrollback.
fn live_screen_cell(terminal: &Terminal, col: u16, view_row: u16) -> Option<(u16, u16)> {
    let offset = u16::try_from(terminal.scroll_offset()).unwrap_or(u16::MAX);
    let row = view_row.checked_sub(offset)?;
    let screen = terminal.screen();
    (row < screen.rows() && col < screen.cols()).then_some((col, row))
}

/// Encodes focus changes plus synthetic mouse releases for buttons still held
/// when focus is lost, before the focus-out report.
fn focus_report_bytes(
    terminal: &Terminal,
    focused: bool,
    pressed: [bool; 3],
    pointer: Option<(u16, u16)>,
    modifiers_state: ModifiersState,
) -> Vec<u8> {
    let modes = terminal.screen().modes();
    let mut bytes = Vec::new();
    if !focused
        && let Some((col, view_row)) = pointer
        && let Some((col, row)) = live_screen_cell(terminal, col, view_row)
    {
        let modifiers = input::modifiers(modifiers_state);
        let buttons = [MouseButton::Left, MouseButton::Middle, MouseButton::Right];
        for (held, button) in pressed.into_iter().zip(buttons) {
            if held {
                let event = MouseEvent {
                    button,
                    action: MouseAction::Release,
                    col,
                    row,
                    modifiers,
                };
                au_input::encode_mouse(event, modes, &mut bytes);
            }
        }
    }
    au_input::encode_focus(focused, modes, &mut bytes);
    bytes
}

// The app tracks several independent UI flags (blink phase, drag state,
// trace logging, clipboard policy); separate enums would not be clearer.
#[allow(clippy::struct_excessive_bools)]
struct App {
    window: Option<Arc<Window>>,
    /// Shell output channel. Declared before `session` so it drops first on
    /// window close: dropping the receiver unblocks a reader thread waiting
    /// on a full bounded channel before the pseudoconsole closes.
    output: Option<Receiver<Vec<u8>>>,
    session: Option<Session>,
    /// Exit status of a shell whose final output is still being drained.
    pending_exit: Option<ExitStatus>,
    terminal: Option<Terminal>,
    renderer: Option<Renderer>,
    /// Grid size last applied to the terminal and pty, to skip redundant
    /// reflows when a resize or scale change leaves the grid dimensions alone.
    grid_size: Option<(u16, u16)>,
    /// Blink phase of the cursor: true while the cursor is in its visible
    /// phase. Reset to true on any input or pty output.
    blink_on: bool,
    /// When the next cursor blink toggle is due.
    blink_deadline: Instant,
    /// Whether per-frame timings are logged.
    trace: bool,
    /// Frames presented so far (trace mode frame counter).
    frames_presented: u64,
    /// When the last frame was presented (trace mode interval source).
    last_present: Option<Instant>,
    /// Latest pointer position in physical window pixels.
    pointer: (f64, f64),
    /// Pressed mouse buttons (left, middle, right) for drag reporting.
    mouse_pressed: [bool; 3],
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
    /// OSC 52 requests waiting for a `y`/`n` answer under the `ask` policy.
    pending_osc52: Option<Vec<ClipboardRequest>>,
    /// Inline IME composition overlay, if a composition is in progress.
    preedit: Option<Preedit>,
    /// Last cursor rectangle passed to the IME, to skip redundant updates.
    ime_cursor_area: Option<(i32, i32, u32, u32)>,
    /// Title currently applied to the window, to avoid redundant updates.
    applied_title: String,
    /// URI of the hyperlink under the pointer, if any,
    hover_link: Option<String>,
    /// True while a left-button drag is extending a selection.
    selecting: bool,
    /// True once the current drag moved the selection head.
    selection_dragged: bool,
    /// Last click for double/triple click detection.
    last_click: Option<ClickState>,
    /// Fractional scroll lines accumulated from pixel-precise wheel input.
    scroll_accum: f64,
    modifiers: ModifiersState,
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
            window: None,
            output: None,
            session: None,
            pending_exit: None,
            terminal: None,
            renderer: None,
            grid_size: None,
            blink_on: true,
            blink_deadline: Instant::now() + CURSOR_BLINK_INTERVAL,
            trace,
            frames_presented: 0,
            last_present: None,
            pointer: (0.0, 0.0),
            mouse_pressed: [false; 3],
            clipboard: Clipboard::new(),
            config,
            config_path,
            overrides,
            config_events,
            config_tx,
            config_watcher: None,
            pending_osc52: None,
            preedit: None,
            ime_cursor_area: None,
            applied_title: "au".to_owned(),
            hover_link: None,
            selecting: false,
            selection_dragged: false,
            last_click: None,
            scroll_accum: 0.0,
            modifiers: ModifiersState::empty(),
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
    /// clipboard policy, cursor blink and wheel scrolling apply live; shell,
    /// working directory and scrollback capacity take effect on next launch.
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

        if let Some(renderer) = &mut self.renderer {
            let palette = renderer_config(&self.config).palette;
            renderer.set_palette(palette);
            renderer.set_font(self.config.font.size, self.config.font.family.as_deref());
        }
        if let Some(window) = &self.window {
            apply_option_as_meta(window, self.config.general.option_as_meta);
        }
        if !self.config.general.cursor_blink {
            self.blink_on = true;
        } else if !previous.general.cursor_blink {
            self.reset_blink();
        }
        if self.pending_osc52.is_some() && self.config.clipboard.osc52 != Osc52Policy::Ask {
            let allow = self.config.clipboard.osc52 == Osc52Policy::Allow;
            self.resolve_clipboard_prompt(allow);
        }
        self.sync_grid_size();
        self.reset_pointer_state();
        self.sync_window_title();
        self.update_hover();
        // Re-arm watches so a newly created config directory or a changed
        // theme path is watched at its new location.
        self.start_config_watcher();
        tracing::info!("configuration reloaded");
        self.request_redraw();
    }

    /// Starts the shell and its reader thread, sized to `size`.
    fn start_shell(&mut self, size: PtySize) -> Result<(), RunError> {
        let mut session = Session::spawn(size, &shell_command(&self.config))?;
        let reader = session.take_reader().expect("fresh session has a reader");
        let proxy = self.proxy.clone();
        let (output, _thread) = spawn_reader_notifying(reader, DEFAULT_CAPACITY, move || {
            // Wakes the event loop; a full proxy queue just delays the wake.
            let _ = proxy.send_event(UserEvent::PtyOutput);
        });
        self.output = Some(output);
        self.session = Some(session);
        self.pending_exit = None;
        Ok(())
    }

    /// Feeds everything queued in the pty channel into the terminal, and
    /// answers queries (cursor position, device attributes, allowed OSC 52)
    /// that the terminal queued responses for.
    fn drain_output(&mut self) {
        let mut changed = false;
        let mut disconnected = false;
        if let Some(output) = &self.output {
            loop {
                match output.try_recv() {
                    Ok(chunk) => {
                        changed = true;
                        let Some(terminal) = &mut self.terminal else {
                            continue;
                        };
                        terminal.advance(&chunk);
                        if !terminal.responses().is_empty() {
                            if let Some(session) = &mut self.session {
                                let _ = session.write_all(terminal.responses());
                            }
                            terminal.clear_responses();
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if changed {
            self.handle_clipboard_requests();
            self.sync_window_title();
            self.update_hover();
            self.reset_blink();
            self.update_ime_cursor_area();
            self.request_redraw();
        }
        if disconnected {
            self.output = None;
            if let Some(status) = self.pending_exit.take() {
                self.show_shell_exit(status);
            }
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn flush_responses(&mut self) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        if terminal.responses().is_empty() {
            return;
        }
        if let Some(session) = &mut self.session {
            let _ = session.write_all(terminal.responses());
        }
        terminal.clear_responses();
    }

    /// Applies pending OSC 52 requests according to the configured policy.
    fn handle_clipboard_requests(&mut self) {
        let requests = {
            let Some(terminal) = &mut self.terminal else {
                return;
            };
            if terminal.clipboard_requests().is_empty() {
                return;
            }
            let requests = terminal.clipboard_requests().to_vec();
            terminal.clear_clipboard_requests();
            requests
        };
        match self.config.clipboard.osc52 {
            Osc52Policy::Deny => {
                tracing::debug!("denied OSC 52 clipboard request (policy: deny)");
            }
            Osc52Policy::Allow => self.apply_clipboard_requests(requests),
            Osc52Policy::Ask => {
                if self.pending_osc52.is_some() {
                    tracing::warn!(
                        "denied OSC 52 clipboard request while an earlier prompt is open"
                    );
                    return;
                }
                tracing::info!(
                    "OSC 52 clipboard request waiting for confirmation (y = allow, n = deny)"
                );
                self.apply_preedit(None);
                self.pending_osc52 = Some(requests);
                self.set_window_title(CLIPBOARD_PROMPT_TITLE);
            }
        }
    }

    /// Applies one batch of OSC 52 requests (already approved).
    fn apply_clipboard_requests(&mut self, requests: Vec<ClipboardRequest>) {
        for request in requests {
            match request {
                ClipboardRequest::Set { data, .. } => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    self.clipboard.set_text(&text);
                }
                ClipboardRequest::Query { target } => {
                    let text = self.clipboard.get_text().unwrap_or_default();
                    if let Some(terminal) = &mut self.terminal {
                        terminal.clipboard_response(target, text.as_bytes());
                    }
                }
            }
        }
        self.flush_responses();
    }

    /// Resolves a pending OSC 52 confirmation prompt (`ask` policy).
    fn resolve_clipboard_prompt(&mut self, allow: bool) {
        let Some(requests) = self.pending_osc52.take() else {
            return;
        };
        if allow {
            self.apply_clipboard_requests(requests);
        } else {
            tracing::info!("denied OSC 52 clipboard request");
        }
        self.sync_window_title();
    }

    /// Applies `title` to the window unless it is already shown.
    fn set_window_title(&mut self, title: &str) {
        if self.applied_title == title {
            return;
        }
        title.clone_into(&mut self.applied_title);
        if let Some(window) = &self.window {
            window.set_title(title);
        }
    }

    /// Mirrors the terminal's OSC 0/2 title, leaving the clipboard prompt in
    /// place while one is pending.
    fn sync_window_title(&mut self) {
        if self.pending_osc52.is_some() {
            return;
        }
        let title = self
            .terminal
            .as_ref()
            .map(Terminal::title)
            .filter(|title| !title.is_empty())
            .unwrap_or("au")
            .to_owned();
        self.set_window_title(&title);
    }

    /// Handles an IME event: composition text is shown inline at the cursor;
    /// committed text is sent to the shell as typed input.
    fn handle_ime(&mut self, ime: Ime) {
        match ime {
            Ime::Enabled => self.update_ime_cursor_area(),
            Ime::Preedit(text, cursor) => {
                if self.pending_osc52.is_some() {
                    self.apply_preedit(None);
                    return;
                }
                if text.is_empty() {
                    self.apply_preedit(None);
                    return;
                }
                let moved = self
                    .terminal
                    .as_mut()
                    .is_some_and(Terminal::scroll_to_bottom);
                self.apply_preedit(Some(Preedit { text, cursor }));
                self.update_ime_cursor_area();
                if moved {
                    self.request_redraw();
                }
            }
            Ime::Commit(text) => {
                self.apply_preedit(None);
                if self.pending_osc52.is_some() || text.is_empty() {
                    return;
                }
                self.write_input(text.as_bytes());
            }
            Ime::Disabled => self.apply_preedit(None),
        }
    }

    /// Replaces the inline composition overlay shown over the cursor.
    fn apply_preedit(&mut self, preedit: Option<Preedit>) {
        if self.preedit == preedit {
            return;
        }
        self.preedit = preedit;
        if let Some(renderer) = &mut self.renderer {
            renderer.set_preedit(self.preedit.clone());
        }
        self.request_redraw();
    }

    /// Positions the IME candidate window at the terminal cursor cell.
    fn update_ime_cursor_area(&mut self) {
        let (Some(window), Some(renderer), Some(terminal)) =
            (&self.window, &self.renderer, &self.terminal)
        else {
            return;
        };
        let (cell_width, cell_height) = renderer.cell_size();
        let (grid_cols, grid_rows) = renderer.grid_size();
        let cursor = terminal.screen().cursor();
        let col = cursor.col.min(grid_cols.saturating_sub(1));
        let row = cursor.row.min(grid_rows.saturating_sub(1));
        let x = u32::from(col).saturating_mul(cell_width);
        let y = u32::from(row).saturating_mul(cell_height);
        let area = (
            i32::try_from(x).unwrap_or(i32::MAX),
            i32::try_from(y).unwrap_or(i32::MAX),
            cell_width,
            cell_height,
        );
        if self.ime_cursor_area == Some(area) {
            return;
        }
        self.ime_cursor_area = Some(area);
        window.set_ime_cursor_area(
            PhysicalPosition::new(area.0, area.1),
            PhysicalSize::new(area.2, area.3),
        );
    }

    /// Forwards a key press to the shell, or handles terminal shortcuts.
    fn send_key(&mut self, event: &KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        if self.pending_osc52.is_some() {
            if let Some(allow) = input::clipboard_prompt_answer(&event.logical_key) {
                self.resolve_clipboard_prompt(allow);
            }
            return;
        }
        if let Some(shortcut) = input::shortcut(&event.logical_key, self.modifiers) {
            match shortcut {
                input::Shortcut::Copy => self.copy_selection(),
                input::Shortcut::Paste => self.paste_clipboard(),
            }
            return;
        }
        if let Some(scroll) = input::scroll_shortcut(&event.logical_key, self.modifiers) {
            let view_scrolls = self.terminal.as_ref().is_some_and(|terminal| {
                terminal.screen().modes().mouse == MouseMode::Off && !terminal.is_alternate_screen()
            });
            if view_scrolls {
                self.scroll_view(scroll);
                return;
            }
        }
        let Some(terminal) = &self.terminal else {
            return;
        };
        let modes = KeyModes::from_modes(terminal.screen().modes());
        let mut bytes = Vec::new();
        if input::encode_key(event, self.modifiers, modes, &mut bytes) {
            self.write_input(&bytes);
        }
    }

    /// Writes user input to the shell: snaps the view to the live bottom,
    /// then writes the bytes and restarts the blink cycle.
    fn write_input(&mut self, bytes: &[u8]) {
        if let Some(terminal) = &mut self.terminal
            && terminal.scroll_to_bottom()
        {
            self.request_redraw();
        }
        self.write_raw_input(bytes);
    }

    /// Writes bytes to the shell and restarts the blink cycle without
    /// touching the scrollback view (used for focus and query replies).
    fn write_raw_input(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(session) = &mut self.session {
            let _ = session.write_all(bytes);
            self.reset_blink();
        }
    }

    /// Copies the active selection to the system clipboard.
    fn copy_selection(&mut self) {
        let Some(text) = self.terminal.as_ref().and_then(Terminal::selection_text) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.clipboard.set_text(&text);
    }

    /// Sends clipboard text to the shell, wrapped in bracketed paste markers
    /// when the application enabled mode 2004.
    fn paste_clipboard(&mut self) {
        let Some(text) = self.clipboard.get_text() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let bracketed = self
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.screen().modes().bracketed_paste);
        let mut bytes = Vec::new();
        au_input::encode_paste(&text, bracketed, &mut bytes);
        self.write_input(&bytes);
    }

    /// Applies a keyboard scroll action to the scrollback view.
    fn scroll_view(&mut self, action: input::ViewScroll) {
        let Some(terminal) = &self.terminal else {
            return;
        };
        let page = usize::from(terminal.screen().rows().saturating_sub(1)).max(1);
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let changed = match action {
            input::ViewScroll::LineUp => terminal.scroll_view_up(1),
            input::ViewScroll::LineDown => terminal.scroll_view_down(1),
            input::ViewScroll::PageUp => terminal.scroll_view_up(page),
            input::ViewScroll::PageDown => terminal.scroll_view_down(page),
            input::ViewScroll::Top => terminal.scroll_to_top(),
            input::ViewScroll::Bottom => terminal.scroll_to_bottom(),
        };
        if changed {
            self.request_redraw();
            self.update_hover();
        }
    }

    /// Scrolls the viewport by `lines` in the given direction.
    fn scroll_lines(&mut self, up: bool, lines: usize) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let changed = if up {
            terminal.scroll_view_up(lines)
        } else {
            terminal.scroll_view_down(lines)
        };
        if changed {
            self.request_redraw();
            self.update_hover();
        }
    }

    /// Maps a wheel event to scrollback scrolling when mouse reporting is off.
    // Coordinates are pixel counts below the window size and line counts from
    // the OS, so truncation to whole lines is intentional.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn scroll_wheel(&mut self, delta: MouseScrollDelta) {
        let (up, lines) = match delta {
            MouseScrollDelta::LineDelta(_, y) => {
                if y == 0.0 {
                    return;
                }
                let notches = (y.abs().ceil().max(1.0) as usize).max(1);
                (
                    y > 0.0,
                    notches.saturating_mul(self.config.general.wheel_scroll_lines),
                )
            }
            MouseScrollDelta::PixelDelta(position) => {
                let cell_height = self
                    .renderer
                    .as_ref()
                    .map_or(1.0, |renderer| f64::from(renderer.cell_size().1.max(1)));
                self.scroll_accum += position.y / cell_height;
                let whole = self.scroll_accum.trunc();
                if whole == 0.0 {
                    return;
                }
                self.scroll_accum -= whole;
                (whole > 0.0, (whole.abs() as usize).max(1))
            }
        };
        self.scroll_lines(up, lines);
    }

    /// Converts the last pointer position to a 0-based visible cell in the
    /// grid.
    // Coordinates here are non-negative pixel counts below the window size,
    // so truncation to an integer cell index is intentional.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn pointer_cell(&self) -> Option<(u16, u16)> {
        let renderer = self.renderer.as_ref()?;
        let terminal = self.terminal.as_ref()?;
        let (cell_width, cell_height) = renderer.cell_size();
        let (x, y) = self.pointer;
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let col = (x / f64::from(cell_width.max(1))).floor() as u32;
        let row = (y / f64::from(cell_height.max(1))).floor() as u32;
        let screen = terminal.screen();
        if col >= u32::from(screen.cols()) || row >= u32::from(screen.rows()) {
            return None;
        }
        Some((u16::try_from(col).ok()?, u16::try_from(row).ok()?))
    }

    /// Like [`Self::pointer_cell`] but clamps positions outside the grid to
    /// the nearest cell (used while dragging a selection out of the window).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn pointer_cell_clamped(&self) -> Option<(u16, u16)> {
        let renderer = self.renderer.as_ref()?;
        let terminal = self.terminal.as_ref()?;
        let (cell_width, cell_height) = renderer.cell_size();
        let (x, y) = self.pointer;
        let col = (x.max(0.0) / f64::from(cell_width.max(1))).floor() as u32;
        let row = (y.max(0.0) / f64::from(cell_height.max(1))).floor() as u32;
        let screen = terminal.screen();
        let col = col.min(u32::from(screen.cols().saturating_sub(1)));
        let row = row.min(u32::from(screen.rows().saturating_sub(1)));
        Some((u16::try_from(col).ok()?, u16::try_from(row).ok()?))
    }

    /// Handles a left press while mouse reporting is off: starts or expands
    /// a selection, or opens a hyperlink when Ctrl/Cmd is held.
    fn begin_selection_click(&mut self) {
        let Some((col, row)) = self.pointer_cell() else {
            return;
        };
        if self.modifiers.control_key() || self.modifiers.super_key() {
            let uri = self.terminal.as_ref().and_then(|terminal| {
                terminal
                    .viewport()
                    .hyperlink(row, col)
                    .map(|link| link.uri().to_string())
            });
            if let Some(uri) = uri {
                open::open_uri(&uri);
                self.selecting = false;
                return;
            }
        }
        if self.modifiers.shift_key()
            && self
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.selection().is_some())
        {
            let changed = self
                .terminal
                .as_mut()
                .is_some_and(|terminal| terminal.selection_extend(row, col));
            if changed {
                self.request_redraw();
            }
            self.selecting = false;
            return;
        }
        let now = Instant::now();
        let count = match self.last_click {
            Some(last)
                if last.row == row
                    && last.col == col
                    && now.duration_since(last.time) <= MULTI_CLICK_INTERVAL =>
            {
                (last.count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some(ClickState {
            time: now,
            row,
            col,
            count,
        });
        let changed = self.terminal.as_mut().is_some_and(|terminal| match count {
            1 => terminal.selection_start(row, col),
            2 => terminal.selection_word(row, col),
            _ => terminal.selection_line(row, col),
        });
        self.selecting = true;
        self.selection_dragged = false;
        if changed {
            self.request_redraw();
        }
    }

    /// Handles the left release: a plain single click without a drag clears
    /// the selection; word/line click selections remain.
    fn finish_selection_click(&mut self) {
        if !self.selecting {
            return;
        }
        self.selecting = false;
        let plain_click =
            !self.selection_dragged && self.last_click.is_some_and(|click| click.count == 1);
        if plain_click {
            let changed = self
                .terminal
                .as_mut()
                .is_some_and(Terminal::clear_selection);
            if changed {
                self.request_redraw();
            }
        }
        self.selection_dragged = false;
    }

    /// Extends the active selection to the clamped pointer cell while dragging.
    fn drag_selection(&mut self) {
        let Some((col, row)) = self.pointer_cell_clamped() else {
            return;
        };
        let changed = self
            .terminal
            .as_mut()
            .is_some_and(|terminal| terminal.selection_extend(row, col));
        if changed {
            self.selection_dragged = true;
            self.request_redraw();
        }
    }

    /// Updates the pointer cursor while hovering over an OSC 8 hyperlink.
    fn update_hover(&mut self) {
        let link = self.pointer_cell().and_then(|(col, row)| {
            self.terminal.as_ref().and_then(|terminal| {
                terminal
                    .viewport()
                    .hyperlink(row, col)
                    .map(|link| link.uri().to_string())
            })
        });
        if link == self.hover_link {
            return;
        }
        self.hover_link = link;
        if let Some(window) = &self.window {
            let icon = if self.hover_link.is_some() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            };
            window.set_cursor(icon);
        }
    }

    /// The button currently held for drag motion events.
    fn held_button(&self) -> MouseButton {
        if self.mouse_pressed[0] {
            MouseButton::Left
        } else if self.mouse_pressed[1] {
            MouseButton::Middle
        } else if self.mouse_pressed[2] {
            MouseButton::Right
        } else {
            MouseButton::None
        }
    }

    /// Reports a mouse event to the terminal application when reporting is
    /// enabled. Coordinates refer to the live screen (scrollback rows and a
    /// scrolled-back viewport are not reported).
    fn send_mouse_event(&mut self, button: MouseButton, action: MouseAction) {
        let Some((col, view_row)) = self.pointer_cell() else {
            return;
        };
        let Some(terminal) = &self.terminal else {
            return;
        };
        let Some((col, row)) = live_screen_cell(terminal, col, view_row) else {
            return;
        };
        let event = MouseEvent {
            button,
            action,
            col,
            row,
            modifiers: input::modifiers(self.modifiers),
        };
        let mut bytes = Vec::new();
        if au_input::encode_mouse(event, terminal.screen().modes(), &mut bytes) {
            self.write_input(&bytes);
        }
    }

    /// Restarts the cursor blink cycle in its visible phase.
    fn reset_blink(&mut self) {
        self.blink_on = true;
        self.blink_deadline = Instant::now() + CURSOR_BLINK_INTERVAL;
    }

    /// Whether the terminal wants a blinking cursor right now.
    fn cursor_blinking(&self) -> bool {
        self.config.general.cursor_blink
            && self.terminal.as_ref().is_some_and(|terminal| {
                let modes = terminal.screen().modes();
                modes.cursor_visible && modes.cursor_blink
            })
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

    /// Applies the renderer's current grid size to the terminal and the pty.
    fn sync_grid_size(&mut self) {
        if let Some(renderer) = &self.renderer {
            let (cols, rows) = renderer.grid_size();
            if self.grid_size != Some((cols, rows)) {
                self.grid_size = Some((cols, rows));
                let size = PtySize::new(rows, cols);
                if let Some(terminal) = &mut self.terminal {
                    terminal.resize(size.cols, size.rows);
                }
                if let Some(session) = &mut self.session {
                    let _ = session.resize(size);
                }
            }
        }
        self.update_ime_cursor_area();
    }

    /// Reaps the shell once it exits.
    ///
    /// Dropping the session closes the pseudoconsole, which makes the
    /// console host flush whatever output it still has queued and then close
    /// the output pipe. The receiver stays alive and keeps draining to EOF so
    /// the shell's final output is not lost; the exit title is applied once
    /// the channel disconnects.
    fn poll_shell_exit(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Ok(Some(status)) = session.child().try_wait() else {
            return;
        };
        self.session = None;
        if self.output.is_none() {
            self.show_shell_exit(status);
        } else {
            self.pending_exit = Some(status);
        }
    }

    /// Shows the final exit status in the window title.
    fn show_shell_exit(&mut self, status: ExitStatus) {
        self.set_window_title(&shell_exit_title(status));
    }

    fn handle_resize(&mut self, size: PhysicalSize<u32>) {
        if let Some(renderer) = &mut self.renderer {
            renderer.resize(size.width, size.height);
        }
        self.sync_grid_size();
        self.reset_pointer_state();
        self.update_hover();
        self.request_redraw();
    }

    fn handle_scale_factor(&mut self, scale_factor: f64) {
        if let Some(renderer) = &mut self.renderer {
            renderer.set_scale_factor(scale_factor);
        }
        self.sync_grid_size();
        self.reset_pointer_state();
        self.update_hover();
        self.request_redraw();
    }

    /// Drops in-progress drag/click state after the cell grid moved or
    /// changed size.
    fn reset_pointer_state(&mut self) {
        self.selecting = false;
        self.selection_dragged = false;
        self.last_click = None;
    }

    fn handle_pointer_moved(&mut self, position: PhysicalPosition<f64>) {
        self.pointer = (position.x, position.y);
        if self.selecting && self.mouse_pressed[0] {
            self.drag_selection();
        }
        let button = self.held_button();
        self.send_mouse_event(button, MouseAction::Motion);
        self.update_hover();
    }

    fn handle_mouse_input(&mut self, state: ElementState, button: winit::event::MouseButton) {
        let Some(input_button) = input::mouse_button(button) else {
            return;
        };
        let pressed = state == ElementState::Pressed;
        let slot = match input_button {
            MouseButton::Left => Some(0),
            MouseButton::Middle => Some(1),
            MouseButton::Right => Some(2),
            _ => None,
        };
        if let Some(slot) = slot {
            self.mouse_pressed[slot] = pressed;
        }
        let mouse_reporting = self
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.screen().modes().mouse != MouseMode::Off);
        if mouse_reporting {
            let action = if pressed {
                MouseAction::Press
            } else {
                MouseAction::Release
            };
            self.send_mouse_event(input_button, action);
            return;
        }
        if input_button != MouseButton::Left {
            return;
        }
        if pressed {
            self.begin_selection_click();
        } else {
            self.finish_selection_click();
        }
    }

    fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        let mouse_reporting = self
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.screen().modes().mouse != MouseMode::Off);
        if !mouse_reporting {
            self.scroll_wheel(delta);
            return;
        }
        let button = match delta {
            MouseScrollDelta::LineDelta(_, y) => (y > 0.0)
                .then_some(MouseButton::WheelUp)
                .or_else(|| (y < 0.0).then_some(MouseButton::WheelDown)),
            MouseScrollDelta::PixelDelta(position) => (position.y > 0.0)
                .then_some(MouseButton::WheelUp)
                .or_else(|| (position.y < 0.0).then_some(MouseButton::WheelDown)),
        };
        if let Some(button) = button {
            self.send_mouse_event(button, MouseAction::Press);
        }
    }

    fn handle_focus(&mut self, focused: bool) {
        let pointer = self.pointer_cell().or_else(|| self.pointer_cell_clamped());
        let bytes = self.terminal.as_ref().map_or_else(Vec::new, |terminal| {
            focus_report_bytes(
                terminal,
                focused,
                self.mouse_pressed,
                pointer,
                self.modifiers,
            )
        });
        if !focused {
            self.mouse_pressed = [false; 3];
            self.selecting = false;
            self.selection_dragged = false;
            self.last_click = None;
            self.apply_preedit(None);
        }
        if !bytes.is_empty() {
            self.write_raw_input(&bytes);
        }
    }

    fn handle_redraw(&mut self) {
        let started = Instant::now();
        let config_blink = self.config.general.cursor_blink;
        let blink_on = self.blink_on;
        let preedit_active = self.preedit.is_some();
        let presented =
            if let (Some(renderer), Some(terminal)) = (&mut self.renderer, &mut self.terminal) {
                let modes = *terminal.screen().modes();
                let cursor_visible = modes.cursor_visible
                    && (!modes.cursor_blink || !config_blink || blink_on)
                    && !preedit_active;
                let presented = renderer.draw(terminal, cursor_visible);
                if presented {
                    terminal.clear_damage();
                }
                presented
            } else {
                false
            };
        if presented {
            self.record_frame(started);
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("au")
            .with_inner_size(LogicalSize::new(960.0, 640.0));

        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(err) => {
                self.fatal = Some(err.into());
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(true);
        window.set_ime_purpose(ImePurpose::Terminal);
        apply_option_as_meta(&window, self.config.general.option_as_meta);

        let size = window.inner_size();
        let renderer = match Renderer::new(
            Arc::clone(&window),
            size.width,
            size.height,
            window.scale_factor(),
            renderer_config(&self.config),
        ) {
            Ok(renderer) => renderer,
            Err(err) => {
                self.fatal = Some(err.into());
                event_loop.exit();
                return;
            }
        };
        let (cols, rows) = renderer.grid_size();
        self.terminal = Some(Terminal::new(cols, rows, self.config.general.scrollback));
        self.renderer = Some(renderer);
        self.grid_size = Some((cols, rows));
        if let Err(err) = self.start_shell(PtySize::new(rows, cols)) {
            self.fatal = Some(err);
            event_loop.exit();
            return;
        }

        self.window = Some(window);
        self.sync_window_title();
        self.update_ime_cursor_area();
        self.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => self.handle_resize(size),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.handle_scale_factor(scale_factor);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => self.send_key(&event),
            WindowEvent::CursorMoved { position, .. } => self.handle_pointer_moved(position),
            WindowEvent::CursorLeft { .. } => {
                self.pointer = (-1.0, -1.0);
                self.update_hover();
            }
            WindowEvent::MouseInput { state, button, .. } => self.handle_mouse_input(state, button),
            WindowEvent::MouseWheel { delta, .. } => self.handle_mouse_wheel(delta),
            WindowEvent::Focused(focused) => self.handle_focus(focused),
            WindowEvent::Ime(ime) => self.handle_ime(ime),
            WindowEvent::RedrawRequested => self.handle_redraw(),
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::PtyOutput => self.drain_output(),
            UserEvent::ConfigChanged => self.reload_config(),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_shell_exit();
        if self.cursor_blinking() {
            let now = Instant::now();
            if now >= self.blink_deadline {
                self.blink_on = !self.blink_on;
                self.blink_deadline = now + CURSOR_BLINK_INTERVAL;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.blink_deadline));
        } else {
            self.blink_on = true;
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Window title shown while the `ask` clipboard policy waits for an answer.
const CLIPBOARD_PROMPT_TITLE: &str = "au — allow clipboard access? (y = allow, n = deny)";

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

    use super::{
        ExitStatus, Overrides, default_shell, focus_report_bytes, live_screen_cell,
        renderer_config, shell_command, shell_exit_title,
    };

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
