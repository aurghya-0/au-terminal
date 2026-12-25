//! Pure terminal state for au-terminal: grid, screens, scrollback, modes and
//! selection.
//!
//! This crate has no IO, threads or platform dependencies; it is fully
//! testable headlessly. Feed bytes in with [`Terminal::advance`], read the
//! resulting state through [`Terminal::screen`], and forward
//! [`Terminal::responses`] back to the application.

mod cell;
mod row;
mod screen;
mod scrollback;
mod terminal;

pub use cell::{Attrs, Cell, Color, Pen, Underline};
pub use row::Row;
pub use screen::{Cursor, Damage, Modes, MouseMode, Screen};
pub use scrollback::Scrollback;
pub use terminal::{DEFAULT_SCROLLBACK, Terminal};
