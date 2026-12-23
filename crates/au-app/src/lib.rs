//! Application shell for au-terminal: winit event loop, windows and tabs.
//!
//! M1 wires a real shell to the window: the pty is spawned on `resumed`,
//! output is drained through a bounded channel into the [`view::View`],
//! keystrokes are forwarded, and closing the window kills the whole process
//! tree.
//!
//! The view is a deliberate stopgap: `au-render` (M3) replaces it with the
//! GPU renderer fed by `au-core` snapshots.

mod input;
mod view;

use std::sync::Arc;

use au_core::{DEFAULT_SCROLLBACK, Terminal};
use au_pty::{DEFAULT_CAPACITY, PtySize, Session, default_shell, spawn_reader_notifying};
use crossbeam_channel::Receiver;
use view::{CELL_HEIGHT, CELL_WIDTH, View};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

/// Events sent from the pty reader thread into the winit event loop.
#[derive(Debug, Clone, Copy)]
enum UserEvent {
    /// New pty output is queued; drain the channel.
    PtyOutput,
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
    /// The shell could not be started.
    #[error("failed to start shell: {0}")]
    Shell(#[from] std::io::Error),
}

struct App {
    window: Option<Arc<Window>>,
    session: Option<Session>,
    output: Option<Receiver<Vec<u8>>>,
    terminal: Option<Terminal>,
    view: Option<View>,
    modifiers: ModifiersState,
    proxy: EventLoopProxy<UserEvent>,
    fatal: Option<RunError>,
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        Self {
            window: None,
            session: None,
            output: None,
            terminal: None,
            view: None,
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

    /// Moves everything queued in the pty channel into the terminal, and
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
        if changed && let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Forwards a key press to the shell.
    fn send_key(&mut self, event: &winit::event::KeyEvent) {
        let Some(bytes) = input::encode_key(event, self.modifiers) else {
            return;
        };
        if let Some(session) = &mut self.session {
            let _ = session.write_all(&bytes);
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

        let view = View::new(&window);
        let size = match &view {
            Some(view) => PtySize::new(view.rows().max(1), view.cols().max(1)),
            None => pty_size(window.inner_size()),
        };
        self.terminal = Some(Terminal::new(size.cols, size.rows, DEFAULT_SCROLLBACK));
        if let Err(err) = self.start_shell(size) {
            self.fatal = Some(err);
            event_loop.exit();
            return;
        }

        self.view = view;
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
                if let Some(view) = &mut self.view {
                    view.resize(size.width, size.height);
                    let pty = PtySize::new(view.rows().max(1), view.cols().max(1));
                    if let Some(terminal) = &mut self.terminal {
                        terminal.resize(pty.cols, pty.rows);
                    }
                    if let Some(session) = &mut self.session {
                        let _ = session.resize(pty);
                    }
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => self.send_key(&event),
            WindowEvent::RedrawRequested => {
                if let (Some(view), Some(terminal)) = (&mut self.view, &self.terminal) {
                    view.draw(terminal.screen());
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

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        self.poll_shell_exit();
    }
}

/// Converts a window size into a terminal size using the view's cell metrics.
fn pty_size(pixels: PhysicalSize<u32>) -> PtySize {
    PtySize::new(
        cells(pixels.height / CELL_HEIGHT),
        cells(pixels.width / CELL_WIDTH),
    )
}

/// Clamps a cell count to at least one and to `u16`.
fn cells(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX).max(1)
}

/// Runs the terminal application until the last window closes.
///
/// # Errors
/// Returns [`RunError`] if the event loop cannot start, the window cannot
/// be created, or the shell cannot be spawned.
pub fn run() -> Result<(), RunError> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy);
    event_loop.run_app(&mut app)?;
    match app.fatal.take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{cells, pty_size};
    use au_pty::PtySize;
    use winit::dpi::PhysicalSize;

    #[test]
    fn window_pixels_map_to_cells() {
        // 960x640 with 16x16 cells is 60 columns and 40 rows.
        assert_eq!(pty_size(PhysicalSize::new(960, 640)), PtySize::new(40, 60));
    }

    #[test]
    fn tiny_windows_keep_one_cell() {
        assert_eq!(pty_size(PhysicalSize::new(1, 1)), PtySize::new(1, 1));
        assert_eq!(cells(0), 1);
        assert_eq!(cells(u32::MAX), u16::MAX);
    }
}
