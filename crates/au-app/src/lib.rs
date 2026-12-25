//! Application shell for au-terminal: winit event loop, windows and tabs.
//!
//! The pty is spawned on `resumed`, its output is drained through a bounded
//! channel into the [`au_core::Terminal`], keystrokes are forwarded back, and
//! closing the window kills the whole process tree. The window is drawn by
//! [`au_render::Renderer`].

mod input;

use std::sync::Arc;
use std::time::{Duration, Instant};

use au_core::{DEFAULT_SCROLLBACK, Terminal};
use au_input::{KeyModes, MouseAction, MouseButton, MouseEvent};
use au_pty::{DEFAULT_CAPACITY, PtySize, Session, default_shell, spawn_reader_notifying};
use au_render::Renderer;
use crossbeam_channel::Receiver;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

/// Time the cursor stays in each blink phase (xterm's default is 530 ms).
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// Events sent from the pty reader thread into the winit event loop.
#[derive(Debug, Clone, Copy)]
enum UserEvent {
    /// New pty output is queued; drain the channel.
    PtyOutput,
}

/// Runtime options passed to [`run`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Emit per-frame timing lines through `tracing` (`--trace`).
    pub trace: bool,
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

struct App {
    window: Option<Arc<Window>>,
    session: Option<Session>,
    output: Option<Receiver<Vec<u8>>>,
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
    modifiers: ModifiersState,
    proxy: EventLoopProxy<UserEvent>,
    fatal: Option<RunError>,
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>, options: Options) -> Self {
        Self {
            window: None,
            session: None,
            output: None,
            terminal: None,
            renderer: None,
            grid_size: None,
            blink_on: true,
            blink_deadline: Instant::now() + CURSOR_BLINK_INTERVAL,
            trace: options.trace,
            frames_presented: 0,
            last_present: None,
            pointer: (0.0, 0.0),
            mouse_pressed: [false; 3],
            modifiers: ModifiersState::empty(),
            proxy,
            fatal: None,
        }
    }

    /// Starts the shell and its reader thread, sized to `size`.
    fn start_shell(&mut self, size: PtySize) -> Result<(), RunError> {
        let mut session = Session::spawn(size, &default_shell())?;
        let reader = session.take_reader().expect("fresh session has a reader");
        let proxy = self.proxy.clone();
        let (output, _thread) = spawn_reader_notifying(reader, DEFAULT_CAPACITY, move || {
            // Wakes the event loop; a full proxy queue just delays the wake.
            let _ = proxy.send_event(UserEvent::PtyOutput);
        });
        self.output = Some(output);
        self.session = Some(session);
        Ok(())
    }

    /// Feeds everything queued in the pty channel into the terminal, and
    /// answers queries (cursor position, device attributes) that the
    /// terminal queued responses for.
    fn drain_output(&mut self) {
        let mut changed = false;
        if let Some(output) = &self.output {
            while let Ok(chunk) = output.try_recv() {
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
        }
        if changed {
            self.reset_blink();
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    /// Forwards a key press to the shell.
    fn send_key(&mut self, event: &winit::event::KeyEvent) {
        let Some(terminal) = &self.terminal else {
            return;
        };
        let modes = KeyModes::from_modes(terminal.screen().modes());
        let mut bytes = Vec::new();
        if input::encode_key(event, self.modifiers, modes, &mut bytes) {
            self.write_input(&bytes);
        }
    }

    /// Writes input bytes to the shell and restarts the blink cycle.
    fn write_input(&mut self, bytes: &[u8]) {
        if let Some(session) = &mut self.session {
            let _ = session.write_all(bytes);
            self.reset_blink();
        }
    }

    /// Converts the last pointer position to a 0-based cell in the grid.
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
    /// enabled.
    fn send_mouse_event(&mut self, button: MouseButton, action: MouseAction) {
        let Some((col, row)) = self.pointer_cell() else {
            return;
        };
        let Some(terminal) = &self.terminal else {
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
        self.terminal.as_ref().is_some_and(|terminal| {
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
        let Some(renderer) = &self.renderer else {
            return;
        };
        let (cols, rows) = renderer.grid_size();
        if self.grid_size == Some((cols, rows)) {
            return;
        }
        self.grid_size = Some((cols, rows));
        let size = PtySize::new(rows, cols);
        if let Some(terminal) = &mut self.terminal {
            terminal.resize(size.cols, size.rows);
        }
        if let Some(session) = &mut self.session {
            let _ = session.resize(size);
        }
    }

    /// Reaps the shell once it exits.
    fn poll_shell_exit(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        if let Ok(Some(status)) = session.child().try_wait() {
            self.session = None;
            self.output = None;
            if let Some(window) = &self.window {
                window.set_title(&format!("au — shell exited ({status:?})"));
            }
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

        let size = window.inner_size();
        let renderer = match Renderer::new(
            Arc::clone(&window),
            size.width,
            size.height,
            window.scale_factor(),
        ) {
            Ok(renderer) => renderer,
            Err(err) => {
                self.fatal = Some(err.into());
                event_loop.exit();
                return;
            }
        };
        let (cols, rows) = renderer.grid_size();
        self.terminal = Some(Terminal::new(cols, rows, DEFAULT_SCROLLBACK));
        self.renderer = Some(renderer);
        self.grid_size = Some((cols, rows));
        if let Err(err) = self.start_shell(PtySize::new(rows, cols)) {
            self.fatal = Some(err);
            event_loop.exit();
            return;
        }

        self.window = Some(window);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = &mut self.renderer {
                    renderer.resize(size.width, size.height);
                }
                self.sync_grid_size();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(renderer) = &mut self.renderer {
                    renderer.set_scale_factor(scale_factor);
                }
                self.sync_grid_size();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => self.send_key(&event),
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = (position.x, position.y);
                let button = self.held_button();
                self.send_mouse_event(button, MouseAction::Motion);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(input_button) = input::mouse_button(button) else {
                    return;
                };
                let pressed = state == winit::event::ElementState::Pressed;
                let slot = match input_button {
                    MouseButton::Left => Some(0),
                    MouseButton::Middle => Some(1),
                    MouseButton::Right => Some(2),
                    _ => None,
                };
                if let Some(slot) = slot {
                    self.mouse_pressed[slot] = pressed;
                }
                let action = if pressed {
                    MouseAction::Press
                } else {
                    MouseAction::Release
                };
                self.send_mouse_event(input_button, action);
            }
            WindowEvent::MouseWheel { delta, .. } => {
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
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.mouse_pressed = [false; 3];
                }
                if let Some(terminal) = &self.terminal {
                    let mut bytes = Vec::new();
                    if au_input::encode_focus(focused, terminal.screen().modes(), &mut bytes) {
                        self.write_input(&bytes);
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                let started = Instant::now();
                let presented = if let (Some(renderer), Some(terminal)) =
                    (&mut self.renderer, &mut self.terminal)
                {
                    let modes = *terminal.screen().modes();
                    let cursor_visible =
                        modes.cursor_visible && (!modes.cursor_blink || self.blink_on);
                    let presented = renderer.draw(terminal.screen(), cursor_visible);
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
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::PtyOutput => self.drain_output(),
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
