//! A physical row of the grid.

use crate::cell::Cell;

/// One physical row: its cells plus whether the next row continues it
/// (a soft wrap at the right margin rather than an explicit line break).
#[derive(Clone, Debug, Default)]
pub struct Row {
    /// The cells of the row, exactly one per column while on screen.
    pub cells: Vec<Cell>,
    /// True if the next row is a continuation of this one.
    pub wrapped: bool,
}

impl Row {
    /// Builds a row from cells and a continuation flag.
    pub fn new(cells: Vec<Cell>, wrapped: bool) -> Self {
        Self { cells, wrapped }
    }

    /// Whether every cell is blank.
    pub fn is_blank(&self) -> bool {
        self.cells.iter().all(Cell::is_blank)
    }
}
