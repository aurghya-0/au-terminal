//! Pure terminal state for au-terminal: grid, screens, scrollback, modes and
//! selection.
//!
//! This crate has no IO, threads or platform dependencies; it is fully
//! testable headlessly. Feed bytes in with [`Terminal::advance`], read the
//! resulting state through [`Terminal::screen`], and forward
//! [`Terminal::responses`] back to the application.

mod cell;
mod clipboard;
mod row;
mod screen;
mod scrollback;
mod selection;
mod terminal;
mod view;

pub use cell::{Attrs, Cell, Color, Hyperlink, Link, MAX_EXTRA_BYTES, Pen, Underline};
pub use clipboard::{ClipboardRequest, ClipboardTarget, MAX_CLIPBOARD_BYTES};
pub use row::Row;
pub use screen::{Cursor, Damage, Modes, MouseMode, Screen};
pub use scrollback::Scrollback;
pub use selection::{Position, Selection, SelectionKind};
pub use terminal::{DEFAULT_SCROLLBACK, MAX_OSC_BYTES, Terminal};
pub use view::Viewport;
