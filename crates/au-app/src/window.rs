//! Per-window and per-tab state: tabs own their terminal and shell session,
//! while a window owns the renderer, pointer/IME state and tab bar.
//!
//! All methods here are platform-neutral but use winit types for window and
//! input events; the event loop in `lib.rs` routes events by window id. A
//! tab's input queue and output receiver are declared before its session so
//! dropping the tab stops the writer and unblocks the reader before the
//! pseudoconsole closes.

use std::cmp::Ordering;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use au_core::{ClipboardRequest, MouseMode, Terminal};
use au_input::{Key, KeyModes, Modifiers, MouseAction, MouseButton, MouseEvent, NamedKey};
use au_pty::{ExitStatus, PtyInput, PtySize, Session};
use au_render::{Preedit, Renderer};
use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError, bounded};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta};
use winit::keyboard::ModifiersState;
use winit::window::{CursorIcon, Window};

use crate::input;
use crate::open;

/// Time the cursor stays in each blink phase (xterm's default is 530 ms).
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// Maximum delay between two clicks on the same cell for a double/triple click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum queued pty chunks fed into a terminal per UI event batch.
const MAX_DRAIN_CHUNKS: usize = 16;

/// Converts wheel input into an up/down direction and whole lines to move.
// Coordinates are pixel counts below the window size and line counts from
// the OS, so truncation to whole lines is intentional.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn wheel_step(
    delta: MouseScrollDelta,
    cell_height: u32,
    scroll_accum: &mut f64,
    wheel_lines: usize,
) -> Option<(bool, usize)> {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => {
            if y == 0.0 {
                return None;
            }
            let notches = (y.abs().ceil().max(1.0) as usize).max(1);
            Some((y > 0.0, notches.saturating_mul(wheel_lines)))
        }
        MouseScrollDelta::PixelDelta(position) => {
            let cell_height = f64::from(cell_height.max(1));
            *scroll_accum += position.y / cell_height;
            let whole = scroll_accum.trunc();
            if whole == 0.0 {
                return None;
            }
            *scroll_accum -= whole;
            Some((whole > 0.0, (whole.abs() as usize).max(1)))
        }
    }
}

/// Encodes cursor keys for alternate-screen wheel scrolling.
fn alternate_scroll_keys(up: bool, lines: usize, modes: KeyModes) -> Vec<u8> {
    let key = Key::Named(if up {
        NamedKey::ArrowUp
    } else {
        NamedKey::ArrowDown
    });
    let mut bytes = Vec::new();
    for _ in 0..lines {
        au_input::encode_key(key, Modifiers::default(), modes, &mut bytes);
    }
    bytes
}

/// Bounded queue of input chunks waiting for the background pty writer.
const INPUT_QUEUE_CAPACITY: usize = 64;

/// Starts a background writer thread owning `input`; the UI only enqueues.
pub(crate) fn spawn_input_writer(mut input: PtyInput) -> std::io::Result<Sender<Vec<u8>>> {
    let (tx, rx) = bounded::<Vec<u8>>(INPUT_QUEUE_CAPACITY);
    std::thread::Builder::new()
        .name("au-pty-writer".into())
        .spawn(move || {
            while let Ok(chunk) = rx.recv() {
                if let Err(err) = input.write_all(&chunk) {
                    tracing::debug!(%err, "pty write failed");
                    break;
                }
            }
        })?;
    Ok(tx)
}

fn enqueue_input(input: &Sender<Vec<u8>>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    match input.try_send(bytes.to_vec()) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            tracing::debug!(len = bytes.len(), "pty input queue full; dropping input");
        }
        Err(TrySendError::Disconnected(_)) => {
            tracing::debug!(
                len = bytes.len(),
                "pty input writer stopped; dropping input"
            );
        }
    }
}

/// Applies a mouse press/release transition to `held`. Returns false for a
/// release that has no matching press, which must not reach the application.
fn update_mouse_button(held: &mut bool, pressed: bool) -> bool {
    if pressed {
        *held = true;
        true
    } else if *held {
        *held = false;
        true
    } else {
        false
    }
}

/// Window title shown while the `ask` clipboard policy waits for an answer.
pub(crate) const CLIPBOARD_PROMPT_TITLE: &str =
    "au — allow clipboard access? (y = allow, n = deny)";

/// Unique identifier for one shell session (one tab) in this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionId(pub(crate) u64);

/// Last click used to detect double and triple clicks.
#[derive(Clone, Copy, Debug)]
struct ClickState {
    time: Instant,
    row: u16,
    col: u16,
    count: u8,
}

/// One terminal tab: its session, output channel and terminal state.
pub(crate) struct Tab {
    /// Session identifier used to route pty output events.
    pub(crate) id: SessionId,
    /// Bounded queue feeding the background pty writer.
    pub(crate) input: Option<Sender<Vec<u8>>>,
    /// Shell output channel. Declared before `session` so it drops first
    /// when the tab closes, unblocking a reader parked on a full channel.
    pub(crate) output: Option<Receiver<Vec<u8>>>,
    pub(crate) session: Option<Session>,
    /// Exit status of a shell whose final output is still being drained.
    pub(crate) pending_exit: Option<ExitStatus>,
    /// Title override after the shell exited and its output drained.
    pub(crate) exit_title: Option<String>,
    pub(crate) terminal: Terminal,
    /// OSC 52 requests waiting for a `y`/`n` answer under the `ask` policy.
    pub(crate) pending_osc52: Option<Vec<ClipboardRequest>>,
}

impl Tab {
    /// Creates a tab for a freshly spawned session.
    pub(crate) fn new(
        id: SessionId,
        terminal: Terminal,
        output: Receiver<Vec<u8>>,
        input: Sender<Vec<u8>>,
        session: Session,
    ) -> Self {
        Self {
            id,
            input: Some(input),
            output: Some(output),
            session: Some(session),
            pending_exit: None,
            exit_title: None,
            terminal,
            pending_osc52: None,
        }
    }

    /// Enqueues bytes for the shell, returning whether a session was present.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> bool {
        if self.session.is_none() {
            return false;
        }
        if let Some(input) = &self.input {
            enqueue_input(input, bytes);
        }
        true
    }

    /// Sends queued terminal responses (cursor position, device attributes,
    /// clipboard replies) back to the shell.
    pub(crate) fn flush_responses(&mut self) {
        if self.terminal.responses().is_empty() {
            return;
        }
        let (terminal, input) = (&mut self.terminal, &self.input);
        if let Some(input) = input {
            enqueue_input(input, terminal.responses());
        }
        terminal.clear_responses();
    }

    /// Drains up to [`MAX_DRAIN_CHUNKS`] queued pty chunks into this tab's
    /// terminal and answers any terminal queries. Returns whether output
    /// arrived, whether the pty channel disconnected, and whether more output
    /// remains queued.
    pub(crate) fn drain_pending(&mut self) -> (bool, bool, bool) {
        let mut changed = false;
        let mut disconnected = false;
        let Self {
            output,
            input,
            terminal,
            ..
        } = self;
        let Some(output) = output else {
            return (false, false, false);
        };
        for _ in 0..MAX_DRAIN_CHUNKS {
            match output.try_recv() {
                Ok(chunk) => {
                    changed = true;
                    terminal.advance(&chunk);
                    if !terminal.responses().is_empty() {
                        if let Some(input) = input.as_ref() {
                            enqueue_input(input, terminal.responses());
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
        let has_more = !disconnected && !output.is_empty();
        (changed, disconnected, has_more)
    }

    /// Short label shown in the tab bar.
    pub(crate) fn tab_label(&self) -> String {
        if self.pending_osc52.is_some() {
            "clipboard?".to_owned()
        } else if let Some(exit) = &self.exit_title {
            exit.clone()
        } else {
            self.terminal_title()
        }
    }

    /// Title shown in the OS window title bar while this tab is active.
    pub(crate) fn window_title(&self) -> String {
        if self.pending_osc52.is_some() {
            CLIPBOARD_PROMPT_TITLE.to_owned()
        } else if let Some(exit) = &self.exit_title {
            exit.clone()
        } else {
            self.terminal_title()
        }
    }

    fn terminal_title(&self) -> String {
        let title = self.terminal.title();
        if title.is_empty() {
            "au".to_owned()
        } else {
            title.to_owned()
        }
    }
}

/// Maps a viewport cell to a cell on the live screen, rejecting rows that
/// are only visible in scrollback.
pub(crate) fn live_screen_cell(terminal: &Terminal, col: u16, view_row: u16) -> Option<(u16, u16)> {
    let offset = u16::try_from(terminal.scroll_offset()).unwrap_or(u16::MAX);
    let row = view_row.checked_sub(offset)?;
    let screen = terminal.screen();
    (row < screen.rows() && col < screen.cols()).then_some((col, row))
}

/// Encodes focus changes plus synthetic mouse releases for buttons still held
/// when focus is lost, before the focus-out report.
pub(crate) fn focus_report_bytes(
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

/// Everything belonging to one OS window: its tabs, renderer and input state.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct WindowState {
    pub(crate) window: Arc<Window>,
    pub(crate) renderer: Renderer,
    pub(crate) tabs: Vec<Tab>,
    pub(crate) active: usize,
    /// Grid size last applied to the tabs' terminals and ptys, to skip
    /// redundant reflows on scale changes that leave the grid unchanged.
    grid_size: Option<(u16, u16)>,
    /// Blink phase of the cursor: true while in the visible phase.
    blink_on: bool,
    /// When the next cursor blink toggle is due.
    blink_deadline: Instant,
    /// Latest pointer position in physical window pixels.
    pointer: (f64, f64),
    /// Pressed mouse buttons (left, middle, right) for drag reporting.
    mouse_pressed: [bool; 3],
    modifiers: ModifiersState,
    /// Inline IME composition overlay, if a composition is in progress.
    preedit: Option<Preedit>,
    /// Last cursor rectangle passed to the IME, to skip redundant updates.
    ime_cursor_area: Option<(i32, i32, u32, u32)>,
    /// Title currently applied to the window, to avoid redundant updates.
    applied_title: String,
    /// URI of the hyperlink under the pointer, or an empty string while the
    /// pointer is over the tab bar (both show the pointer cursor).
    hover_link: Option<String>,
    /// True while a left-button drag is extending a selection.
    selecting: bool,
    /// True once the current drag moved the selection head.
    selection_dragged: bool,
    /// Last click for double/triple click detection.
    last_click: Option<ClickState>,
    /// Fractional scroll lines accumulated from pixel-precise wheel input.
    scroll_accum: f64,
}

impl WindowState {
    /// Creates the first window state around its initial tab.
    pub(crate) fn new(
        window: Arc<Window>,
        renderer: Renderer,
        tab: Tab,
        cols: u16,
        rows: u16,
    ) -> Self {
        let mut state = Self {
            window,
            renderer,
            tabs: vec![tab],
            active: 0,
            grid_size: Some((cols, rows)),
            blink_on: true,
            blink_deadline: Instant::now() + CURSOR_BLINK_INTERVAL,
            pointer: (-1.0, -1.0),
            mouse_pressed: [false; 3],
            modifiers: ModifiersState::empty(),
            preedit: None,
            ime_cursor_area: None,
            applied_title: String::new(),
            hover_link: None,
            selecting: false,
            selection_dragged: false,
            last_click: None,
            scroll_accum: 0.0,
        };
        state.sync_chrome();
        state.update_ime_cursor_area();
        state.request_redraw();
        state
    }

    pub(crate) fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// Requests a frame from the window surface.
    pub(crate) fn request_redraw(&self) {
        self.window.request_redraw();
    }

    /// Updates the modifier state for this window.
    pub(crate) fn set_modifiers(&mut self, modifiers: ModifiersState) {
        self.modifiers = modifiers;
    }

    /// Current modifier state for this window.
    pub(crate) fn modifiers(&self) -> ModifiersState {
        self.modifiers
    }

    /// Applies window title and tab bar changes to the window and renderer.
    pub(crate) fn sync_chrome(&mut self) {
        let titles: Vec<String> = self.tabs.iter().map(Tab::tab_label).collect();
        if self.renderer.set_tabs(&titles, self.active) {
            self.request_redraw();
        }
        self.sync_window_title();
    }

    /// Mirrors the active tab's title, leaving a pending clipboard prompt in
    /// place while it waits for an answer.
    fn sync_window_title(&mut self) {
        let title = self.active_tab().window_title();
        if self.applied_title == title {
            return;
        }
        title.clone_into(&mut self.applied_title);
        self.window.set_title(&self.applied_title);
    }

    /// Restarts the cursor blink cycle in its visible phase.
    pub(crate) fn reset_blink(&mut self) {
        self.blink_on = true;
        self.blink_deadline = Instant::now() + CURSOR_BLINK_INTERVAL;
    }

    /// Applies a cursor-blink config change to this window.
    pub(crate) fn update_blink_config(&mut self, enabled: bool, was_enabled: bool) {
        if !enabled {
            self.blink_on = true;
        } else if !was_enabled {
            self.reset_blink();
        }
    }

    fn cursor_blinking(&self, config_blink: bool) -> bool {
        config_blink && {
            let modes = self.active_tab().terminal.screen().modes();
            modes.cursor_visible && modes.cursor_blink
        }
    }

    /// Deadline of the next blink toggle, if this window's cursor blinks.
    pub(crate) fn blink_deadline(&self, config_blink: bool) -> Option<Instant> {
        self.cursor_blinking(config_blink)
            .then_some(self.blink_deadline)
    }

    /// Toggles the blink phase when due and schedules a redraw.
    pub(crate) fn advance_blink(&mut self, now: Instant, config_blink: bool) {
        if !self.cursor_blinking(config_blink) {
            self.blink_on = true;
            return;
        }
        if now >= self.blink_deadline {
            self.blink_on = !self.blink_on;
            self.blink_deadline = now + CURSOR_BLINK_INTERVAL;
            self.request_redraw();
        }
    }

    /// Replaces the inline composition overlay shown over the active tab.
    pub(crate) fn apply_preedit(&mut self, preedit: Option<Preedit>) {
        if self.preedit == preedit {
            return;
        }
        self.preedit = preedit;
        self.renderer.set_preedit(self.preedit.clone());
        self.request_redraw();
    }

    /// Positions the IME candidate window at the active cursor cell, below
    /// the tab bar.
    pub(crate) fn update_ime_cursor_area(&mut self) {
        let (cell_width, cell_height) = self.renderer.cell_size();
        let (grid_cols, grid_rows) = self.renderer.grid_size();
        let cursor = self.active_tab().terminal.screen().cursor();
        let col = cursor.col.min(grid_cols.saturating_sub(1));
        let row = cursor.row.min(grid_rows.saturating_sub(1));
        let x = u32::from(col).saturating_mul(cell_width);
        let y = u32::from(row)
            .saturating_mul(cell_height)
            .saturating_add(self.renderer.tab_bar_height());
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
        self.window.set_ime_cursor_area(
            PhysicalPosition::new(area.0, area.1),
            PhysicalSize::new(area.2, area.3),
        );
    }

    /// Handles an IME event: composition is shown inline at the active
    /// cursor; committed text is sent to the shell as typed input.
    pub(crate) fn handle_ime(&mut self, ime: Ime) {
        match ime {
            Ime::Enabled => self.update_ime_cursor_area(),
            Ime::Preedit(text, cursor) => {
                if self.active_tab().pending_osc52.is_some() || text.is_empty() {
                    self.apply_preedit(None);
                    return;
                }
                let moved = self.active_tab_mut().terminal.scroll_to_bottom();
                self.apply_preedit(Some(Preedit { text, cursor }));
                self.update_ime_cursor_area();
                if moved {
                    self.request_redraw();
                }
            }
            Ime::Commit(text) => {
                self.apply_preedit(None);
                if self.active_tab().pending_osc52.is_some() || text.is_empty() {
                    return;
                }
                self.write_input(text.as_bytes());
            }
            Ime::Disabled => self.apply_preedit(None),
        }
    }

    /// Forwards a key press to the active shell.
    pub(crate) fn send_key_to_terminal(&mut self, event: &KeyEvent) {
        let modes = KeyModes::from_modes(self.active_tab().terminal.screen().modes());
        let mut bytes = Vec::new();
        if input::encode_key(event, self.modifiers, modes, &mut bytes) {
            self.write_input(&bytes);
        }
    }

    /// Writes user input to the active shell: snaps the view to the live
    /// bottom, writes the bytes and restarts the blink cycle.
    pub(crate) fn write_input(&mut self, bytes: &[u8]) {
        if self.active_tab_mut().terminal.scroll_to_bottom() {
            self.request_redraw();
        }
        self.write_raw_input(bytes);
    }

    /// Writes bytes to the active shell and restarts the blink cycle without
    /// touching the scrollback view (used for focus and query replies).
    fn write_raw_input(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.active_tab_mut().write(bytes) {
            self.reset_blink();
        }
    }

    /// Whether the active application enabled mouse reporting.
    pub(crate) fn mouse_reporting(&self) -> bool {
        self.active_tab().terminal.screen().modes().mouse != MouseMode::Off
    }

    /// Whether a scroll shortcut should scroll this window's viewport rather
    /// than go to the active application.
    pub(crate) fn scroll_view_active(&self) -> bool {
        !self.mouse_reporting() && !self.active_tab().terminal.is_alternate_screen()
    }

    /// Applies a keyboard scroll action to the active tab's scrollback view.
    pub(crate) fn scroll_view(&mut self, action: input::ViewScroll) {
        let page = usize::from(self.active_tab().terminal.screen().rows().saturating_sub(1)).max(1);
        let terminal = &mut self.active_tab_mut().terminal;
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

    /// Scrolls the active viewport by `lines` in the given direction.
    fn scroll_lines(&mut self, up: bool, lines: usize) {
        let terminal = &mut self.active_tab_mut().terminal;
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

    /// Maps wheel input to scrollback scrolling on the primary screen.
    fn scroll_wheel(&mut self, delta: MouseScrollDelta, wheel_lines: usize) {
        let cell_height = self.renderer.cell_size().1;
        if let Some((up, lines)) =
            wheel_step(delta, cell_height, &mut self.scroll_accum, wheel_lines)
        {
            self.scroll_lines(up, lines);
        }
    }

    /// Sends wheel motion to the alternate-screen application as cursor keys.
    fn alternate_scroll(&mut self, delta: MouseScrollDelta, wheel_lines: usize) {
        let cell_height = self.renderer.cell_size().1;
        let Some((up, lines)) = wheel_step(delta, cell_height, &mut self.scroll_accum, wheel_lines)
        else {
            return;
        };
        let modes = KeyModes::from_modes(self.active_tab().terminal.screen().modes());
        let bytes = alternate_scroll_keys(up, lines, modes);
        if !bytes.is_empty() {
            self.write_input(&bytes);
        }
    }

    /// Active tab index under the pointer, when it is over the tab bar.
    pub(crate) fn tab_under_pointer(&self) -> Option<usize> {
        self.renderer.tab_at(self.pointer.0, self.pointer.1)
    }

    /// Whether a left-button drag is extending a selection.
    pub(crate) fn is_selecting(&self) -> bool {
        self.selecting
    }

    /// Converts the last pointer position to a 0-based visible cell in the
    /// grid below the tab bar.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn pointer_cell(&self) -> Option<(u16, u16)> {
        let (cell_width, cell_height) = self.renderer.cell_size();
        let (x, y) = self.pointer;
        let y = y - f64::from(self.renderer.tab_bar_height());
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let col = (x / f64::from(cell_width.max(1))).floor() as u32;
        let row = (y / f64::from(cell_height.max(1))).floor() as u32;
        let screen = self.active_tab().terminal.screen();
        if col >= u32::from(screen.cols()) || row >= u32::from(screen.rows()) {
            return None;
        }
        Some((u16::try_from(col).ok()?, u16::try_from(row).ok()?))
    }

    /// Like [`Self::pointer_cell`] but clamps positions outside the grid to
    /// the nearest cell (used while dragging a selection out of the grid).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn pointer_cell_clamped(&self) -> Option<(u16, u16)> {
        let (cell_width, cell_height) = self.renderer.cell_size();
        let (x, y) = self.pointer;
        let y = y - f64::from(self.renderer.tab_bar_height());
        let col = (x.max(0.0) / f64::from(cell_width.max(1))).floor() as u32;
        let row = (y.max(0.0) / f64::from(cell_height.max(1))).floor() as u32;
        let screen = self.active_tab().terminal.screen();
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
            let uri = self
                .active_tab()
                .terminal
                .viewport()
                .hyperlink(row, col)
                .map(|link| link.uri().to_string());
            if let Some(uri) = uri {
                open::open_uri(&uri);
                self.selecting = false;
                return;
            }
        }
        if self.modifiers.shift_key() && self.active_tab().terminal.selection().is_some() {
            let changed = self.active_tab_mut().terminal.selection_extend(row, col);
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
        let terminal = &mut self.active_tab_mut().terminal;
        let changed = match count {
            1 => terminal.selection_start(row, col),
            2 => terminal.selection_word(row, col),
            _ => terminal.selection_line(row, col),
        };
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
        if plain_click && self.active_tab_mut().terminal.clear_selection() {
            self.request_redraw();
        }
        self.selection_dragged = false;
    }

    /// Extends the active selection to the clamped pointer cell while dragging.
    fn drag_selection(&mut self) {
        let Some((col, row)) = self.pointer_cell_clamped() else {
            return;
        };
        if self.active_tab_mut().terminal.selection_extend(row, col) {
            self.selection_dragged = true;
            self.request_redraw();
        }
    }

    /// Updates the pointer cursor while hovering over a hyperlink or tab.
    pub(crate) fn update_hover(&mut self) {
        let link = if self.tab_under_pointer().is_some() {
            Some(String::new())
        } else {
            self.pointer_cell().and_then(|(col, row)| {
                self.active_tab()
                    .terminal
                    .viewport()
                    .hyperlink(row, col)
                    .map(|link| link.uri().to_string())
            })
        };
        if link == self.hover_link {
            return;
        }
        self.hover_link = link;
        let icon = if self.hover_link.is_some() {
            CursorIcon::Pointer
        } else {
            CursorIcon::Default
        };
        self.window.set_cursor(icon);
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

    /// Reports a mouse event to the active application when reporting is on.
    fn send_mouse_event(&mut self, button: MouseButton, action: MouseAction) {
        let Some((col, view_row)) = self.pointer_cell() else {
            return;
        };
        let Some((col, row)) = live_screen_cell(&self.active_tab().terminal, col, view_row) else {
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
        if au_input::encode_mouse(
            event,
            self.active_tab().terminal.screen().modes(),
            &mut bytes,
        ) {
            self.write_input(&bytes);
        }
    }

    /// Applies the renderer's current grid size to every tab and pty.
    pub(crate) fn sync_grid_size(&mut self) {
        let (cols, rows) = self.renderer.grid_size();
        if self.grid_size != Some((cols, rows)) {
            self.grid_size = Some((cols, rows));
            let size = PtySize::new(rows, cols);
            for tab in &mut self.tabs {
                tab.terminal.resize(cols, rows);
                if let Some(session) = &mut tab.session {
                    let _ = session.resize(size);
                }
            }
        }
        self.update_ime_cursor_area();
    }

    /// Applies a scale factor to the renderer, invalidating the cached IME
    /// cursor rectangle when the effective scale changed (winit converts it
    /// from physical to logical coordinates using the current scale).
    fn apply_scale_factor(&mut self, scale_factor: f64) {
        if self.renderer.set_scale_factor(scale_factor) {
            self.ime_cursor_area = None;
        }
    }

    /// Updates the surface for `size` and reflows every tab. Called from both
    /// resize and scale events since platforms may deliver them in either
    /// order (or only one of them).
    fn apply_surface_size(&mut self, size: PhysicalSize<u32>) {
        self.renderer.resize(size.width, size.height);
        self.sync_grid_size();
        self.reset_pointer_state();
        self.update_hover();
        self.request_redraw();
    }

    /// Handles a window resize by reconciling the current scale factor with
    /// the window, reconfiguring the surface and reflowing every tab.
    pub(crate) fn handle_resize(&mut self, size: PhysicalSize<u32>) {
        let scale_factor = self.window.scale_factor();
        self.apply_scale_factor(scale_factor);
        self.apply_surface_size(size);
    }

    /// Handles a window scale-factor change by re-measuring the font and
    /// syncing the surface using the window's current physical size. Wayland
    /// fractional scaling can deliver the scale event separately from the
    /// physical resize, so syncing immediately avoids a stale intermediate
    /// grid/PTY size.
    pub(crate) fn handle_scale_factor(&mut self, scale_factor: f64) {
        self.apply_scale_factor(scale_factor);
        let size = self.window.inner_size();
        self.apply_surface_size(size);
    }

    /// Drops in-progress drag/click state after the grid moved or changed.
    fn reset_pointer_state(&mut self) {
        self.selecting = false;
        self.selection_dragged = false;
        self.last_click = None;
    }

    /// Updates the pointer position, drag selection and reported motion.
    pub(crate) fn handle_pointer_moved(&mut self, position: PhysicalPosition<f64>) {
        self.pointer = (position.x, position.y);
        if self.selecting && self.mouse_pressed[0] {
            self.drag_selection();
        }
        let button = self.held_button();
        self.send_mouse_event(button, MouseAction::Motion);
        self.update_hover();
    }

    /// Clears hover state when the pointer leaves the window.
    pub(crate) fn handle_cursor_left(&mut self) {
        self.pointer = (-1.0, -1.0);
        self.update_hover();
    }

    /// Handles a terminal mouse button event (tab-bar clicks are routed by
    /// the caller before this runs).
    pub(crate) fn handle_mouse_input(
        &mut self,
        state: ElementState,
        button: winit::event::MouseButton,
    ) {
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
        if let Some(slot) = slot
            && !update_mouse_button(&mut self.mouse_pressed[slot], pressed)
        {
            return;
        }
        if self.mouse_reporting() {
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

    /// Routes wheel input to mouse reporting, alternate-screen scrolling, or
    /// primary scrollback scrolling.
    pub(crate) fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta, wheel_lines: usize) {
        if self.tab_under_pointer().is_some() {
            return;
        }
        if !self.mouse_reporting() {
            if self.active_tab().terminal.is_alternate_screen() {
                self.alternate_scroll(delta, wheel_lines);
            } else {
                self.scroll_wheel(delta, wheel_lines);
            }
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

    /// Reports focus changes and synthetic button releases to the active
    /// application, and clears transient state when focus is lost.
    pub(crate) fn handle_focus(&mut self, focused: bool) {
        let pointer = self.pointer_cell().or_else(|| self.pointer_cell_clamped());
        let bytes = focus_report_bytes(
            &self.active_tab().terminal,
            focused,
            self.mouse_pressed,
            pointer,
            self.modifiers,
        );
        if !focused {
            self.mouse_pressed = [false; 3];
            self.selecting = false;
            self.selection_dragged = false;
            self.last_click = None;
            self.apply_preedit(None);
        }
        if !bytes.is_empty() && self.active_tab_mut().write(&bytes) {
            self.reset_blink();
        }
    }

    /// Draws one frame for the active tab. Returns whether a frame was
    /// presented.
    pub(crate) fn handle_redraw(&mut self, config_blink: bool) -> bool {
        let Self {
            window: _,
            renderer,
            tabs,
            active,
            blink_on,
            preedit,
            ..
        } = self;
        let tab = &mut tabs[*active];
        let modes = *tab.terminal.screen().modes();
        let cursor_visible = modes.cursor_visible
            && (!modes.cursor_blink || !config_blink || *blink_on)
            && preedit.is_none();
        let presented = renderer.draw(&tab.terminal, cursor_visible);
        if presented {
            tab.terminal.clear_damage();
        }
        presented
    }

    /// Switches the active tab, invalidating render caches and input state.
    pub(crate) fn select_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() || index == self.active {
            return false;
        }
        self.apply_preedit(None);
        self.active = index;
        self.on_tabs_changed();
        true
    }

    /// Resets per-window render and input state after tabs were added,
    /// removed or reordered.
    pub(crate) fn on_tabs_changed(&mut self) {
        self.renderer.invalidate();
        self.reset_pointer_state();
        self.mouse_pressed = [false; 3];
        self.sync_chrome();
        self.update_ime_cursor_area();
        self.update_hover();
        self.reset_blink();
        self.request_redraw();
    }

    /// Re-synchronizes the window after appearance or layout config changed.
    pub(crate) fn on_config_reload(&mut self) {
        self.sync_grid_size();
        self.reset_pointer_state();
        self.sync_chrome();
        self.update_hover();
        self.request_redraw();
    }
}

/// Index of the next or previous tab, wrapping around the tab list.
pub(crate) fn cycle_tab_index(active: usize, len: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if forward {
        (active + 1) % len
    } else {
        (active + len - 1) % len
    }
}

/// Active tab index after removing `removed` from a list of `remaining` tabs.
pub(crate) fn active_after_close(active: usize, removed: usize, remaining: usize) -> usize {
    if remaining == 0 {
        return 0;
    }
    match active.cmp(&removed) {
        Ordering::Greater => active - 1,
        Ordering::Equal => active.min(remaining - 1),
        Ordering::Less => active,
    }
}

#[cfg(test)]
mod tests {
    use au_core::Terminal;
    use au_input::KeyModes;
    use winit::dpi::PhysicalPosition;
    use winit::event::MouseScrollDelta;

    use super::{
        CLIPBOARD_PROMPT_TITLE, MAX_DRAIN_CHUNKS, SessionId, Tab, active_after_close,
        alternate_scroll_keys, cycle_tab_index, enqueue_input, update_mouse_button, wheel_step,
    };

    #[test]
    fn wheel_steps_scale_line_and_pixel_deltas() {
        let mut accum = 0.0;
        assert_eq!(
            wheel_step(MouseScrollDelta::LineDelta(0.0, 1.0), 20, &mut accum, 3),
            Some((true, 3))
        );
        assert_eq!(
            wheel_step(MouseScrollDelta::LineDelta(0.0, -1.0), 20, &mut accum, 3),
            Some((false, 3))
        );
        assert_eq!(
            wheel_step(MouseScrollDelta::LineDelta(0.0, 0.0), 20, &mut accum, 3),
            None
        );
        let half = MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 10.0));
        let full = MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 15.0));
        assert_eq!(wheel_step(half, 20, &mut accum, 3), None);
        assert_eq!(wheel_step(full, 20, &mut accum, 3), Some((true, 1)));
        assert!((accum - 0.25).abs() < f64::EPSILON);
        let down = MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -30.0));
        assert_eq!(wheel_step(down, 20, &mut accum, 3), Some((false, 1)));
        assert!((accum + 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn orphan_mouse_release_is_ignored() {
        let mut held = false;
        assert!(!update_mouse_button(&mut held, false));
        assert!(!held);
        assert!(update_mouse_button(&mut held, true));
        assert!(held);
        assert!(update_mouse_button(&mut held, false));
        assert!(!held);
        assert!(!update_mouse_button(&mut held, false));
    }

    #[test]
    fn alternate_scroll_keys_respect_app_cursor_mode_and_direction() {
        let normal = KeyModes { app_cursor: false };
        let app = KeyModes { app_cursor: true };
        assert_eq!(alternate_scroll_keys(true, 2, normal), b"\x1b[A\x1b[A");
        assert_eq!(alternate_scroll_keys(false, 3, app), b"\x1bOB\x1bOB\x1bOB");
        assert_eq!(alternate_scroll_keys(true, 0, normal), b"");
    }

    fn idle_tab(title: &str) -> Tab {
        let mut terminal = Terminal::new(20, 3, 10);
        if !title.is_empty() {
            terminal.advance(format!("\x1b]2;{title}\x07").as_bytes());
        }
        Tab {
            id: SessionId(1),
            input: None,
            output: None,
            session: None,
            pending_exit: None,
            exit_title: None,
            terminal,
            pending_osc52: None,
        }
    }

    #[test]
    fn tab_titles_prefer_prompt_then_exit_then_terminal_title() {
        let tab = idle_tab("");
        assert_eq!(tab.tab_label(), "au");
        assert_eq!(tab.window_title(), "au");

        let mut tab = idle_tab("build");
        assert_eq!(tab.tab_label(), "build");
        assert_eq!(tab.window_title(), "build");

        tab.pending_osc52 = Some(Vec::new());
        assert_eq!(tab.tab_label(), "clipboard?");
        assert_eq!(tab.window_title(), CLIPBOARD_PROMPT_TITLE);

        tab.pending_osc52 = None;
        tab.exit_title = Some("au — shell exited (code 1)".to_owned());
        assert_eq!(tab.tab_label(), "au — shell exited (code 1)");
        assert_eq!(tab.window_title(), "au — shell exited (code 1)");
    }

    #[test]
    fn tab_cycle_and_close_indices_wrap_and_follow_the_active_tab() {
        assert_eq!(cycle_tab_index(0, 1, true), 0);
        assert_eq!(cycle_tab_index(2, 3, true), 0);
        assert_eq!(cycle_tab_index(0, 3, false), 2);
        assert_eq!(cycle_tab_index(0, 0, true), 0);

        assert_eq!(active_after_close(2, 0, 2), 1);
        assert_eq!(active_after_close(0, 2, 2), 0);
        assert_eq!(active_after_close(1, 1, 2), 1);
        assert_eq!(active_after_close(2, 2, 2), 1);
        assert_eq!(active_after_close(0, 0, 0), 0);
    }

    #[test]
    fn tab_drain_feeds_only_its_own_terminal_and_sees_eof() {
        let (tx, rx) = crossbeam_channel::bounded(2);
        let mut tab = Tab {
            id: SessionId(2),
            input: None,
            output: Some(rx),
            session: None,
            pending_exit: None,
            exit_title: None,
            terminal: Terminal::new(10, 2, 10),
            pending_osc52: None,
        };
        let other = idle_tab("");
        tx.send(b"hello".to_vec()).expect("send output");
        assert_eq!(tab.drain_pending(), (true, false, false));
        assert!(tab.terminal.screen().dump().contains("hello"));
        assert!(!other.terminal.screen().dump().contains("hello"));
        drop(tx);
        assert_eq!(tab.drain_pending(), (false, true, false));
    }

    #[test]
    fn tab_drain_bounds_batches_and_reports_more() {
        let (tx, rx) = crossbeam_channel::bounded(MAX_DRAIN_CHUNKS + 2);
        let mut tab = Tab {
            id: SessionId(3),
            input: None,
            output: Some(rx),
            session: None,
            pending_exit: None,
            exit_title: None,
            terminal: Terminal::new(64, 2, 10),
            pending_osc52: None,
        };
        for _ in 0..MAX_DRAIN_CHUNKS + 2 {
            tx.send(b"a".to_vec()).expect("send output");
        }
        assert_eq!(tab.drain_pending(), (true, false, true));
        assert_eq!(
            tab.terminal.screen().cursor().col,
            u16::try_from(MAX_DRAIN_CHUNKS).expect("chunk limit fits")
        );
        assert_eq!(tab.drain_pending(), (true, false, false));
        assert_eq!(
            tab.terminal.screen().cursor().col,
            u16::try_from(MAX_DRAIN_CHUNKS + 2).expect("count fits")
        );
    }

    #[test]
    fn input_queue_drops_excess_without_blocking() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        enqueue_input(&tx, b"a");
        enqueue_input(&tx, b"bb");
        assert_eq!(rx.try_recv(), Ok(b"a".to_vec()));
        assert!(rx.try_recv().is_err());
    }
}
